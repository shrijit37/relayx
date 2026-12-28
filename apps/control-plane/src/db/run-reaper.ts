/**
 * Postgres adapter for the run-history reaper port.
 */

import type { Pool } from "pg";
import type { RunReaper } from "../domain/ports";

export function createPostgresRunReaper(pool: Pool): RunReaper {
  return {
    async reapStale(staleAfterMs: number): Promise<number> {
      const { rows } = await pool.query<{ count: string }>(
        `UPDATE runs
           SET status = 'failed',
               error = 'terminated by reaper (stale running)',
               completed_at = now()
         WHERE status = 'running'
           AND started_at < now() - ($1::int || ' milliseconds')::interval
         RETURNING id`,
        [staleAfterMs],
      );
      return rows.length;
    },
  };
}
