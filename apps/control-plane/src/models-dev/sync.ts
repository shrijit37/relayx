/**
 * models.dev catalog sync — scheduled fetch, transform, persist.
 *
 * Rules:
 * - Only the control-plane fetches models.dev (gateway + web never do).
 * - ETag/If-None-Match to avoid redundant transfer.
 * - Retry with exponential backoff on transient errors (3 attempts).
 * - Fail-open: if all retries fail, log the error and continue serving
 *   whatever is in the DB (populated from a previous sync or vendored).
 * - 24h default TTL between syncs.
 * - Sync state is owned by the caller (no module-level singletons).
 *
 * Persistence is a `CatalogSyncStore` port; the Postgres adapter
 * (`db/catalog-store.ts`) owns all catalog SQL.
 */

import type { CatalogSyncStore } from "../domain/ports";
import type { ProviderCatalogEntry, CatalogMeta, ModelCatalog } from "./types";

const MODELS_DEV_API = "https://models.dev/api.json";
const SYNC_TTL_MS = 24 * 60 * 60 * 1000; // 24h
const FETCH_TIMEOUT_MS = 15_000;
const MAX_RETRIES = 3;

// ─── Sync state (owned by startCatalogSync closure, not module-level) ────

interface SyncState {
  lastSyncAt: number;
  lastSyncOk: boolean;
}

// ─── Core sync logic ──────────────────────────────────────────────────────

/**
 * Attempt a catalog sync. Returns metadata on success, null on failure.
 * Intended to be called on an interval; short-circuits if TTL hasn't expired.
 */
export async function syncCatalog(
  store: CatalogSyncStore,
  state: SyncState,
): Promise<CatalogMeta | null> {
  const now = Date.now();
  if (state.lastSyncOk && now - state.lastSyncAt < SYNC_TTL_MS) return null;

  const existingEtag = await store.getStoredEtag();

  for (let attempt = 0; attempt < MAX_RETRIES; attempt++) {
    try {
      const headers: Record<string, string> = {};
      if (existingEtag) headers["If-None-Match"] = existingEtag;

      const resp = await fetch(MODELS_DEV_API, {
        headers,
        signal: AbortSignal.timeout(FETCH_TIMEOUT_MS),
      });

      if (resp.status === 304) {
        console.log("[models-dev] catalog unchanged (304)");
        // Persist the sync timestamp even on 304 so /catalog/status
        // reflects the latest successful check, not the last full sync.
        await store.saveLastSync(String(now)).catch((e) =>
          console.warn("[models-dev] failed to persist 304 sync timestamp:", e),
        );
        state.lastSyncAt = now;
        state.lastSyncOk = true;
        return await getCatalogMeta(store, state);
      }

      if (!resp.ok) {
        throw new Error(`models.dev returned HTTP ${resp.status}`);
      }

      const newEtag = resp.headers.get("etag") ?? null;
      const data = (await resp.json()) as Record<string, ProviderCatalogEntry>;

      const { providers, models, providerCount, modelCount } =
        transformProviders(data);

      await store.replaceCatalog({
        providers,
        models,
        etag: newEtag,
        syncedAt: String(Date.now()),
      });

      const meta: CatalogMeta = {
        version: now,
        last_sync: new Date().toISOString(),
        source: "models.dev",
        model_count: modelCount,
        provider_count: providerCount,
      };

      state.lastSyncAt = now;
      state.lastSyncOk = true;
      console.log(
        `[models-dev] synced ${modelCount} models from ${providerCount} providers`,
      );
      return meta;
    } catch (err) {
      const delay = Math.min(1000 * 2 ** attempt, 10_000);
      console.warn(
        `[models-dev] sync attempt ${attempt + 1}/${MAX_RETRIES} failed: ${err instanceof Error ? err.message : String(err)}, retry in ${delay}ms`,
      );
      if (attempt < MAX_RETRIES - 1) {
        await Bun.sleep(delay);
      }
    }
  }

  console.warn(
    "[models-dev] all sync attempts failed — serving existing catalog",
  );
  state.lastSyncAt = now;
  state.lastSyncOk = false;
  return null;
}

// ─── Transform ────────────────────────────────────────────────────────────

/**
 * Transform the provider-centric api.json into flat provider + model arrays.
 */
function transformProviders(
  raw: Record<string, ProviderCatalogEntry>,
): {
  providers: { id: string; display_name: string }[];
  models: ModelCatalog;
  providerCount: number;
  modelCount: number;
} {
  const providers: { id: string; display_name: string }[] = [];
  const models: ModelCatalog = {};

  for (const [pid, entry] of Object.entries(raw)) {
    providers.push({ id: pid, display_name: entry.name });
    for (const [mid, model] of Object.entries(entry.models)) {
      // Qualify the key with the provider slug so different providers
      // with the same bare model id (e.g. "gpt-4o") don't collide.
      models[`${pid}/${mid}`] = model;
    }
  }

  return {
    providers,
    models,
    providerCount: providers.length,
    modelCount: Object.keys(models).length,
  };
}

// ─── Metadata ─────────────────────────────────────────────────────────────

async function getCatalogMeta(
  store: CatalogSyncStore,
  state: SyncState,
): Promise<CatalogMeta> {
  const counts = await store.getCatalogCounts();
  return {
    version: state.lastSyncAt,
    last_sync: new Date(state.lastSyncAt).toISOString(),
    source: "models.dev",
    model_count: counts.modelCount,
    provider_count: counts.providerCount,
  };
}

// ─── Public API ───────────────────────────────────────────────────────────

/**
 * Start the background sync loop. Called once from the control-plane boot.
 * Returns immediately; sync runs on the event loop.
 *
 * Sync state is closure-owned — no module-level singletons, safe for tests
 * that call startCatalogSync multiple times with independent stores.
 */
export function startCatalogSync(store: CatalogSyncStore): ReturnType<typeof setInterval> {
  const state: SyncState = { lastSyncAt: 0, lastSyncOk: false };

  // Trigger first sync immediately (async, not blocking boot).
  syncCatalog(store, state).catch((e) =>
    console.warn("[models-dev] initial sync failed:", e),
  );

  const handle = setInterval(() => {
    syncCatalog(store, state).catch((e) =>
      console.warn("[models-dev] periodic sync failed:", e),
    );
  }, SYNC_TTL_MS);

  console.log("[models-dev] sync loop started (TTL 24h)");
  return handle;
}
