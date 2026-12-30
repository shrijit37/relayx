/**
 * Postgres adapter for the publication use-case ports.
 *
 * All publication SQL lives here: the coherent active-workflow bundle, the
 * global snapshot-version allocator, and the compiled/published/failed
 * lifecycle transactions.
 */

import type { Pool } from "pg";
import type { PublicationStore } from "../domain/ports";
import type { BundleWorkflow } from "../domain/types";

export function createPostgresPublicationStore(pool: Pool): PublicationStore {
  return {
    async listActiveWorkflows(exceptWorkflowIds: string[] = []): Promise<BundleWorkflow[]> {
      const exclusions = exceptWorkflowIds.length > 0 ? "WHERE wa.workflow_id != ANY($1)" : "";
      const params: unknown[] = exceptWorkflowIds.length > 0 ? [exceptWorkflowIds] : [];
      const { rows } = await pool.query<{
        workflow_id: string;
        workflow_version: number;
        workflow_json: Record<string, unknown>;
      }>(
        `SELECT wa.workflow_id, wa.workflow_version, wv.workflow_json
         FROM workflow_active wa
         JOIN workflow_versions wv
           ON wv.workflow_id = wa.workflow_id AND wv.version = wa.workflow_version
         ${exclusions}`,
        params,
      );
      return rows.map((r) => ({
        id: r.workflow_id,
        version: r.workflow_version,
        workflowJson: r.workflow_json,
        revision: "active" as const,
      }));
    },

    async getLane(id: string) {
      const { rows } = await pool.query(
        "SELECT * FROM lanes WHERE id = $1",
        [id],
      );
      return (rows[0] as import("../domain/types").LaneRecord | undefined) ?? null;
    },

    /** Allocate the next global snapshot version (monotonic across restarts).
     *  Postgres BIGINT arrives as a string via node-pg. The value is safe as a
     *  JS Number as long as it stays below 2^53 — at that point the deploy is
     *  already long-lived enough to warrant a BigInt migration; fail loudly
     *  instead of silently wrapping (review D3). */
    async nextSnapshotVersion(): Promise<number> {
      const { rows } = await pool.query<{ snapshot_version: string }>(
        "UPDATE runtime_meta SET snapshot_version = snapshot_version + 1, updated_at = now() WHERE id = 'global' RETURNING snapshot_version",
      );
      const raw = rows[0]?.snapshot_version;
      if (!raw) return 1;
      const v = Number(raw);
      if (!Number.isSafeInteger(v)) {
        throw new Error(
          `runtime_meta snapshot_version ${raw} exceeds Number.MAX_SAFE_INTEGER — time for BigInt migration`,
        );
      }
      return v;
    },

    async recordCompiled(
      workflowId: string,
      version: number,
      planHash: string,
    ): Promise<void> {
      const client = await pool.connect();
      try {
        await client.query("BEGIN");
        await client.query(
          "UPDATE workflow_versions SET status = 'compiled', plan_hash = $3 WHERE workflow_id = $1 AND version = $2",
          [workflowId, version, planHash],
        );
        await client.query(
          "UPDATE workflows SET status = 'compiled', updated_at = now() WHERE id = $1",
          [workflowId],
        );
        await client.query("COMMIT");
      } catch (e) {
        await client.query("ROLLBACK");
        throw e;
      } finally {
        client.release();
      }
    },

    async recordPublished(
      workflowId: string,
      version: number,
      planHash: string,
      snapshotVersion: number,
    ): Promise<string> {
      const client = await pool.connect();
      try {
        await client.query("BEGIN");
        await client.query(
          "UPDATE workflow_versions SET status = 'active' WHERE workflow_id = $1 AND version = $2",
          [workflowId, version],
        );
        await client.query(
          "UPDATE workflows SET status = 'active', updated_at = now() WHERE id = $1",
          [workflowId],
        );
        const pub = await client.query<{ published_at: string }>(
          "INSERT INTO publications (id, workflow_id, workflow_version, plan_hash, snapshot_version, status) VALUES ($1,$2,$3,$4,$5,'succeeded') RETURNING published_at",
          [crypto.randomUUID(), workflowId, version, planHash, snapshotVersion],
        );
        await client.query(
          `INSERT INTO workflow_active (workflow_id, workflow_version, plan_hash, snapshot_version, updated_at)
           VALUES ($1,$2,$3,$4,now())
           ON CONFLICT (workflow_id) DO UPDATE
           SET workflow_version = $2, plan_hash = $3, snapshot_version = $4, updated_at = now()`,
          [workflowId, version, planHash, snapshotVersion],
        );
        await client.query(
          "UPDATE runtime_meta SET snapshot_version = $1, updated_at = now() WHERE id = 'global'",
          [snapshotVersion],
        );
        await client.query("COMMIT");
        return pub.rows[0]?.published_at ?? new Date().toISOString();
      } catch (e) {
        await client.query("ROLLBACK");
        throw e;
      } finally {
        client.release();
      }
    },

    async recordFailure(input): Promise<void> {
      // Never fabricate 0/empty for a failure that DID reach a valid plan:
      // callers pass the real plan_hash + snapshot_version when known so a
      // downstream monotonicity consumer sees the actual counter, not a
      // regression to 0 (review).
      await pool.query(
        "INSERT INTO publications (id, workflow_id, workflow_version, plan_hash, snapshot_version, status, error) VALUES ($1,$2,$3,$4,$5,'failed',$6)",
        [
          crypto.randomUUID(),
          input.workflowId,
          input.version,
          input.planHash ?? "",
          input.snapshotVersion ?? 0,
          input.error,
        ],
      );
      await pool.query(
        "UPDATE workflow_versions SET status = $3 WHERE workflow_id = $1 AND version = $2",
        [input.workflowId, input.version, input.revertTo ?? "draft"],
      );
    },

    async removeActivePointer(workflowId: string): Promise<void> {
      const client = await pool.connect();
      try {
        await client.query("BEGIN");
        await client.query("DELETE FROM workflow_active WHERE workflow_id = $1", [workflowId]);
        await client.query(
          "UPDATE workflows SET status = 'draft', updated_at = now() WHERE id = $1",
          [workflowId],
        );
        await client.query("COMMIT");
      } catch (e) {
        await client.query("ROLLBACK");
        throw e;
      } finally {
        client.release();
      }
    },
  };
}
