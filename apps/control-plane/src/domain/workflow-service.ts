/**
 * Workflow lifecycle use cases.
 *
 * Owns the policies that previously lived in Fastify route handlers:
 * - an ACTIVE workflow cannot be deleted
 * - validate/publish/rollback/deactivate lifecycle transitions
 * - matching a submitted graph to a stored version
 *
 * Transport adapters call these methods, map the discriminated results to
 * HTTP status codes, and format responses. Persistence is a `WorkflowStore`
 * port; gateway compilation/publication is a `PublishService` port.
 */

import type { PublishService, WorkflowStore } from "./ports";
import type {
  PlanIdentity,
  WorkflowActiveRow,
  WorkflowRow,
  WorkflowVersionRow,
} from "./types";
import { findMatchingVersion } from "./workflow-version";

export type DeleteWorkflowResult =
  | { ok: true }
  | { ok: false; reason: "not_found" | "active" };

export type ValidateWorkflowResult =
  | {
      ok: true;
      snapshot_version: number;
      plan_hash: string | null;
      workflows: PlanIdentity[];
    }
  | { ok: false; reason: "not_found"; error: string }
  | { ok: false; reason: "no_version"; error: string }
  | { ok: false; reason: "invalid"; error: string };

export type PublishWorkflowResult =
  | {
      ok: true;
      workflow_version: number;
      snapshot_version?: number | undefined;
      plan_hash?: string | undefined;
      published_at?: string | undefined;
    }
  | { ok: false; reason: "not_found"; error: string }
  | { ok: false; reason: "no_version"; error: string }
  | { ok: false; reason: "invalid"; error: string };

export type RollbackWorkflowResult =
  | {
      ok: true;
      to_version: number;
      snapshot_version?: number | undefined;
      plan_hash?: string | undefined;
    }
  | { ok: false; reason: "not_found"; error: string }
  | { ok: false; reason: "no_active"; error: string }
  | { ok: false; reason: "no_previous"; error: string }
  | { ok: false; reason: "error"; error: string };

export type DeactivateWorkflowResult =
  | { ok: true }
  | { ok: false; reason: "not_found"; error: string }
  | { ok: false; reason: "not_active"; error: string }
  | { ok: false; reason: "error"; error: string };

const NO_MATCHING_VERSION =
  "no stored version matches the submitted workflow_json (create a version first)";

export function createWorkflowService(deps: {
  store: WorkflowStore;
  publish: PublishService;
}) {
  const { store, publish } = deps;

  async function resolveVersion(
    workflowId: string,
    workflowJson: Record<string, unknown>,
    explicitVersion?: number,
  ): Promise<{ ok: true; version: number } | { ok: false; error: string }> {
    if (explicitVersion !== undefined) return { ok: true, version: explicitVersion };
    const versions = await store.listVersions(workflowId);
    const version = findMatchingVersion(versions, workflowJson);
    if (version === null) return { ok: false, error: NO_MATCHING_VERSION };
    return { ok: true, version };
  }

  return {
    list(): Promise<WorkflowRow[]> {
      return store.list();
    },

    create(projectId: string, name: string, id?: string): Promise<WorkflowRow> {
      return store.create(projectId, name, id);
    },

    get(id: string): Promise<WorkflowRow | null> {
      return store.get(id);
    },

    update(id: string, name: string): Promise<WorkflowRow | null> {
      return store.update(id, name);
    },

    async delete(id: string): Promise<DeleteWorkflowResult> {
      const wf = await store.get(id);
      if (!wf) return { ok: false, reason: "not_found" };
      // Never delete an ACTIVE (Production) workflow — the gateway is serving
      // its published snapshot. Deleting would leave a live-but-orphaned plan
      // (review: delete guard). The authoritative active-pointer row is
      // workflow_active (workflows.status is a denormalized auxiliary flag that
      // publish doesn't reliably set). Deactivate/roll back first.
      if (await store.getActiveVersion(id)) {
        return { ok: false, reason: "active" };
      }
      await store.remove(id);
      return { ok: true };
    },

    async listVersions(id: string): Promise<WorkflowVersionRow[] | null> {
      if (!(await store.get(id))) return null;
      return store.listVersions(id);
    },

    async createVersion(
      id: string,
      workflowJson: Record<string, unknown>,
    ): Promise<WorkflowVersionRow | null> {
      const wf = await store.get(id);
      if (!wf) return null;
      // Atomic version allocation avoids the concurrent-publish race (D2).
      const v = await store.createNextVersion(id, workflowJson);
      if (wf.status !== "active") await store.setStatus(id, "draft");
      return v;
    },

    async validateWorkflow(opts: {
      workflowId: string;
      workflowJson: Record<string, unknown>;
      version?: number | undefined;
    }): Promise<ValidateWorkflowResult> {
      const wf = await store.get(opts.workflowId);
      if (!wf) return { ok: false, reason: "not_found", error: "workflow not found" };

      const resolved = await resolveVersion(opts.workflowId, opts.workflowJson, opts.version);
      if (!resolved.ok) {
        return { ok: false, reason: "no_version", error: resolved.error };
      }
      const version = resolved.version;

      const validated = await publish.validate({
        workflowId: opts.workflowId,
        workflowJson: opts.workflowJson,
        version,
      });
      if (!validated.ok) {
        return { ok: false, reason: "invalid", error: validated.error };
      }

      const planHash =
        validated.workflows.find((w) => w.workflow_id === opts.workflowId)?.plan_hash ?? null;
      await store.updateVersionStatus(opts.workflowId, version, "compiled", planHash);
      // A validate/compile must NOT degrade an active parent (review #9).
      if (wf.status !== "active") await store.setStatus(opts.workflowId, "compiled");
      return {
        ok: true,
        snapshot_version: validated.snapshot_version,
        plan_hash: planHash,
        workflows: validated.workflows,
      };
    },

    async publishWorkflow(opts: {
      workflowId: string;
      workflowJson: Record<string, unknown>;
      version?: number | undefined;
    }): Promise<PublishWorkflowResult> {
      const wf = await store.get(opts.workflowId);
      if (!wf) return { ok: false, reason: "not_found", error: "workflow not found" };

      const resolved = await resolveVersion(opts.workflowId, opts.workflowJson, opts.version);
      if (!resolved.ok) {
        return { ok: false, reason: "no_version", error: resolved.error };
      }
      const version = resolved.version;

      const result = await publish.publish({
        workflowId: opts.workflowId,
        version,
        workflowJson: opts.workflowJson,
      });
      if (result.status === "error") {
        return { ok: false, reason: "invalid", error: result.error ?? "publish failed" };
      }
      return {
        ok: true,
        workflow_version: version,
        snapshot_version: result.snapshot_version,
        plan_hash: result.plan_hash,
        published_at: result.published_at,
      };
    },

    async rollback(id: string): Promise<RollbackWorkflowResult> {
      const wf = await store.get(id);
      if (!wf) return { ok: false, reason: "not_found", error: "workflow not found" };
      const active = await store.getActiveVersion(id);
      if (!active) {
        return { ok: false, reason: "no_active", error: "no active version to roll back from" };
      }
      // Roll back only to a version that was genuinely validated/compiled
      // (status), never to a raw draft that may carry a stale plan_hash from
      // the COALESCE in updateVersionStatus (review D1).
      const previous = (await store.listVersions(id))
        .filter(
          (v) =>
            v.version < active.workflow_version &&
            (v.status === "compiled" || v.status === "active" || v.status === "published") &&
            Boolean(v.plan_hash),
        )
        .sort((a, b) => b.version - a.version)[0];
      if (!previous) {
        return {
          ok: false,
          reason: "no_previous",
          error: "no prior validated version to republish",
        };
      }

      // Rollback = publish a previous valid version (spec §18), never a mutation.
      const result = await publish.publish({
        workflowId: id,
        version: previous.version,
        workflowJson: previous.workflow_json,
      });
      if (result.status === "error") {
        return { ok: false, reason: "error", error: result.error ?? "publish failed" };
      }
      return {
        ok: true,
        to_version: previous.version,
        snapshot_version: result.snapshot_version,
        plan_hash: result.plan_hash,
      };
    },

    async deactivate(id: string): Promise<DeactivateWorkflowResult> {
      const wf = await store.get(id);
      if (!wf) return { ok: false, reason: "not_found", error: "workflow not found" };
      const active = await store.getActiveVersion(id);
      if (!active) {
        return { ok: false, reason: "not_active", error: "workflow is not active" };
      }
      const result = await publish.deactivate({ workflowId: id });
      if (result.status === "error") {
        return { ok: false, reason: "error", error: result.error ?? "deactivate failed" };
      }
      return { ok: true };
    },

    getActiveVersion(id: string): Promise<WorkflowActiveRow | null> {
      return store.getActiveVersion(id);
    },
  };
}

export type WorkflowService = ReturnType<typeof createWorkflowService>;
