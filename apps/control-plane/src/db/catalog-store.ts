/**
 * Postgres adapter for the model-catalog query and sync ports.
 *
 * Owns every SQL statement for the catalog tables; the HTTP routes and the
 * sync loop only speak the domain `CatalogStore` interface.
 */

import type { Pool } from "pg";
import type {
  CatalogModelFilters,
  CatalogProviderRecord,
  CatalogStatusRecord,
  CatalogStore,
  CatalogSyncPayload,
} from "../domain/ports";

export function createPostgresCatalogStore(pool: Pool): CatalogStore {
  return {
    async getStatus(): Promise<CatalogStatusRecord> {
      const counts = await pool.query(
        `SELECT
            (SELECT count(*) FROM catalog_providers) AS providers,
            (SELECT count(*) FROM catalog_models) AS models`,
      );
      const row = counts.rows[0] as { providers: string; models: string };
      const etagRow = await pool.query(
        `SELECT value, updated_at FROM catalog_meta WHERE key = 'last_sync_at'`,
      );
      const meta = etagRow.rows[0] as
        | { value: string; updated_at: string }
        | undefined;
      return {
        providerCount: Number(row.providers),
        modelCount: Number(row.models),
        lastSyncValue: meta?.value ?? null,
        lastSyncUpdatedAt: meta?.updated_at ?? null,
      };
    },

    async listModels(filters: CatalogModelFilters): Promise<Record<string, unknown>[]> {
      let sql = `
          SELECT m.id, m.name, m.description, m.family, m.modalities,
                 m.capabilities, m.cost, m.limits, m.knowledge_cutoff,
                 m.release_date, m.open_weights, m.provider_id,
                 p.display_name AS provider_name
          FROM catalog_models m
          LEFT JOIN catalog_providers p ON p.id = m.provider_id
          WHERE 1=1`;
      const params: string[] = [];
      let i = 1;

      if (filters.provider) {
        // Accept both the models.dev slug ("openai") and the display name
        // ("OpenAI"): the control-plane provider rows use arbitrary display
        // names, and the web picker sends the provider row's `name`. Matching
        // either keeps the catalog visible regardless of which side is used.
        sql += ` AND (m.provider_id = $${i} OR p.display_name = $${i})`;
        params.push(filters.provider);
        i++;
      }
      if (filters.capability) {
        // `capability` is used as a JSONB key name (e.g. `tool_call`), not a
        // boolean value. Sanitize to [a-zA-Z0-9_] — the same safe charset as
        // JSON keys — so an arbitrary string can't break the `::boolean` cast
        // or probe non-key columns.
        const safeCap = filters.capability.replace(/[^a-zA-Z0-9_]/g, "");
        if (safeCap) {
          sql += ` AND (m.capabilities->>$${i++})::boolean = true`;
          params.push(safeCap);
        }
      }
      if (filters.search) {
        sql += ` AND (m.name ILIKE $${i} OR m.id ILIKE $${i} OR m.description ILIKE $${i})`;
        params.push(`%${filters.search}%`);
        i++;
      }

      sql += " ORDER BY p.display_name, m.name";
      // models.dev ships 600+ models; a LIMIT 500 would silently truncate the
      // catalog. 2000 covers the current catalog with headroom — the route is
      // read-only, so a generous bound just caps a single response.
      sql += " LIMIT 2000";

      const result = await pool.query(sql, params);
      return result.rows as Record<string, unknown>[];
    },

    async listProviders(): Promise<CatalogProviderRecord[]> {
      const result = await pool.query(
        `SELECT id, display_name, logo_path, updated_at
         FROM catalog_providers
         ORDER BY display_name`,
      );
      return result.rows as CatalogProviderRecord[];
    },

    async getStoredEtag(): Promise<string | null> {
      const r = await pool.query(
        `SELECT value FROM catalog_meta WHERE key = 'etag'`,
      );
      if (r.rowCount === 0) return null;
      const val = r.rows[0].value as string;
      return val || null;
    },

    async saveLastSync(value: string): Promise<void> {
      await pool.query(
        `INSERT INTO catalog_meta (key, value, updated_at)
         VALUES ('last_sync_at', $1, now())
         ON CONFLICT (key) DO UPDATE SET value = $1, updated_at = now()`,
        [value],
      );
    },

    async replaceCatalog(payload: CatalogSyncPayload): Promise<void> {
      const client = await pool.connect();
      try {
        await client.query("BEGIN");

        // Bulk upsert for providers: one round-trip instead of N. Includes
        // provider rows derived from model ids that weren't in api.json.
        const providerRows = new Map<string, string>();
        for (const p of payload.providers) providerRows.set(p.id, p.display_name);
        for (const mid of Object.keys(payload.models)) {
          const pid = mid.includes("/") ? mid.split("/")[0]! : "unknown";
          if (!providerRows.has(pid)) providerRows.set(pid, pid);
        }
        await client.query(
          `INSERT INTO catalog_providers (id, display_name, updated_at)
           SELECT r.id, r.display_name, now()
           FROM jsonb_to_recordset($1::jsonb) AS r(id text, display_name text)
           ON CONFLICT (id) DO UPDATE SET
              display_name = EXCLUDED.display_name, updated_at = now()`,
          [JSON.stringify([...providerRows].map(([id, display_name]) => ({ id, display_name })))],
        );

        // Bulk upsert for models: one round-trip instead of ~600 sequential
        // INSERTs (models.dev ships 600+ entries; the O(N) loop wasted a
        // round-trip per row inside an already-open transaction).
        const modelRows: unknown[] = [];
        for (const [mid, model] of Object.entries(payload.models)) {
          // Keys are now qualified as "provider/model-id" (e.g. "openai/gpt-4o").
          const providerId = mid.includes("/") ? mid.split("/")[0]! : "unknown";
          modelRows.push({
            id: mid,
            provider_id: providerId,
            name: model.name,
            description: model.description ?? "",
            family: model.family ?? null,
            modalities: model.modalities,
            capabilities: {
              tool_call: model.tool_call,
              reasoning: model.reasoning,
              structured_output: model.structured_output ?? false,
              attachment: model.attachment,
              temperature: model.temperature,
            },
            cost: model.cost ?? null,
            limits: model.limit ?? null,
            knowledge_cutoff: model.knowledge ?? null,
            release_date: model.release_date ?? null,
            open_weights: model.open_weights,
          });
        }
        await client.query(
          `INSERT INTO catalog_models (id, provider_id, name, description, family,
                modalities, capabilities, cost, limits, knowledge_cutoff,
                release_date, open_weights, updated_at)
           SELECT r.id, r.provider_id, r.name, r.description, r.family,
                r.modalities, r.capabilities, r.cost, r.limits,
                r.knowledge_cutoff, r.release_date,
                COALESCE(r.open_weights, false), now()
           FROM jsonb_to_recordset($1::jsonb) AS r(
                id text, provider_id text, name text, description text, family text,
                modalities jsonb, capabilities jsonb, cost jsonb, limits jsonb,
                knowledge_cutoff text, release_date text, open_weights boolean)
           ON CONFLICT (id) DO UPDATE SET
                provider_id = EXCLUDED.provider_id,
                name = EXCLUDED.name,
                description = EXCLUDED.description,
                family = EXCLUDED.family,
                modalities = EXCLUDED.modalities,
                capabilities = EXCLUDED.capabilities,
                cost = EXCLUDED.cost,
                limits = EXCLUDED.limits,
                knowledge_cutoff = EXCLUDED.knowledge_cutoff,
                release_date = EXCLUDED.release_date,
                open_weights = EXCLUDED.open_weights,
                updated_at = now()`,
          [JSON.stringify(modelRows)],
        );

        // Remove models that no longer appear in the catalog.
        const modelIds = Object.keys(payload.models);
        if (modelIds.length > 0) {
          await client.query(
            `DELETE FROM catalog_models WHERE id != ALL($1)`,
            [modelIds],
          );
        }

        // Remove providers whose models have all been deleted (stale provider
        // cleanup). Must run AFTER model deletion so orphaned providers are
        // identified correctly.
        await client.query(
          `DELETE FROM catalog_providers WHERE id NOT IN (SELECT DISTINCT provider_id FROM catalog_models)`,
        );

        // Store ETag in catalog_meta (proper key-value, not a sentinel row).
        await client.query(
          `INSERT INTO catalog_meta (key, value, updated_at)
           VALUES ('etag', $1, now())
           ON CONFLICT (key) DO UPDATE SET value = $1, updated_at = now()`,
          [payload.etag ?? ""],
        );

        // Store sync timestamp.
        await client.query(
          `INSERT INTO catalog_meta (key, value, updated_at)
           VALUES ('last_sync_at', $1, now())
           ON CONFLICT (key) DO UPDATE SET value = $1, updated_at = now()`,
          [payload.syncedAt],
        );

        await client.query("COMMIT");
      } catch (err) {
        await client.query("ROLLBACK");
        throw err;
      } finally {
        client.release();
      }
    },

    async getCatalogCounts(): Promise<{ providerCount: number; modelCount: number }> {
      const counts = await pool.query(
        `SELECT
            (SELECT count(*) FROM catalog_providers) AS providers,
            (SELECT count(*) FROM catalog_models) AS models`,
      );
      const row = counts.rows[0] as { providers: string; models: string };
      return {
        providerCount: Number(row.providers),
        modelCount: Number(row.models),
      };
    },
  };
}
