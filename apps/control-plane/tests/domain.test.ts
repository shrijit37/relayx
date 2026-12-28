/**
 * Domain-boundary tests: use cases run against in-memory ports with no
 * Postgres, no Fastify, and no gateway HTTP client. This is the acceptance
 * check for the persistence/credential dependency inversion.
 */

import { describe, expect, test } from "bun:test";
import { createPublishService } from "../src/domain/publish";
import { createWorkflowService } from "../src/domain/workflow-service";
import type {
  CredentialResolver,
  PublicationStore,
  PublishGateway,
  PublishService,
  WorkflowStore,
} from "../src/domain/ports";
import type {
  BundleWorkflow,
  GatewayResult,
  LaneRecord,
  WorkflowActiveRow,
  WorkflowRow,
  WorkflowVersionRow,
} from "../src/domain/types";

const workflowJson = {
  nodes: [
    {
      id: "llm",
      kind: "llm",
      config: { lane_id: "lane-a", model: "gpt-4" },
      inputs: [],
      outputs: [],
    },
  ],
  edges: [],
};

function lane(id: string): LaneRecord {
  return {
    id,
    project_id: "p1",
    provider_id: null,
    endpoint: "/v1/chat/completions",
    base_url: "http://127.0.0.1:9001",
    egress: "direct",
    policies: [],
    credential_ref: { ref: "TEST_PROVIDER_KEY", provider: "env" },
    created_at: "2026-01-01T00:00:00Z",
    updated_at: "2026-01-01T00:00:00Z",
  };
}

function inMemoryPublicationStore(opts?: {
  active?: BundleWorkflow[];
  lanes?: Map<string, LaneRecord>;
}): PublicationStore & {
  committed: { workflowId: string; version: number; planHash: string; snapshotVersion: number }[];
  compiled: { workflowId: string; version: number; planHash: string }[];
  failures: { workflowId: string; version: number; error: string }[];
  removedPointers: string[];
} {
  const active = opts?.active ?? [];
  const lanes = opts?.lanes ?? new Map([["lane-a", lane("lane-a")]]);
  const committed: {
    workflowId: string;
    version: number;
    planHash: string;
    snapshotVersion: number;
  }[] = [];
  const compiled: { workflowId: string; version: number; planHash: string }[] = [];
  const failures: { workflowId: string; version: number; error: string }[] = [];
  const removedPointers: string[] = [];
  let version = 0;

  return {
    committed,
    compiled,
    failures,
    removedPointers,
    listActiveWorkflows: async (except = []) =>
      active.filter((w) => !except.includes(w.id)),
    getLane: async (id) => lanes.get(id) ?? null,
    nextSnapshotVersion: async () => ++version,
    recordCompiled: async (workflowId, workflowVersion, planHash) => {
      compiled.push({ workflowId, version: workflowVersion, planHash });
    },
    recordPublished: async (workflowId, workflowVersion, planHash, snapshotVersion) => {
      committed.push({ workflowId, version: workflowVersion, planHash, snapshotVersion });
      return "2026-01-01T00:00:00Z";
    },
    recordFailure: async ({ workflowId, version: workflowVersion, error }) => {
      failures.push({ workflowId, version: workflowVersion, error });
    },
    removeActivePointer: async (workflowId) => {
      removedPointers.push(workflowId);
    },
  };
}

const credentials: CredentialResolver = {
  resolve: (ref) => (ref ? `Bearer resolved-${ref.ref}` : null),
};

function inMemoryGateway(): PublishGateway & {
  validated: unknown[];
  published: unknown[];
} {
  const validated: unknown[] = [];
  const published: unknown[] = [];
  return {
    validated,
    published,
    validate: async (payload): Promise<GatewayResult> => {
      validated.push(payload);
      return {
        ok: true,
        snapshot_version: 0,
        workflows: [{ workflow_id: "wf-1", plan_hash: "sha256:plan", version: 1 }],
      };
    },
    publish: async (payload): Promise<GatewayResult> => {
      published.push(payload);
      const snapshot = payload as { snapshot_version: number };
      return {
        ok: true,
        snapshot_version: snapshot.snapshot_version,
        workflows: [{ workflow_id: "wf-1", plan_hash: "sha256:plan", version: 1 }],
      };
    },
  };
}

describe("publish use case (in-memory ports)", () => {
  test("validate → compile → publish → commit runs without Postgres or HTTP", async () => {
    const store = inMemoryPublicationStore();
    const gateway = inMemoryGateway();
    const service = createPublishService({ store, credentials, gateway });

    const result = await service.publish({
      workflowId: "wf-1",
      version: 1,
      workflowJson,
    });

    expect(result).toEqual({
      status: "published",
      snapshot_version: 1,
      plan_hash: "sha256:plan",
      published_at: "2026-01-01T00:00:00Z",
    });
    expect(store.compiled).toEqual([
      { workflowId: "wf-1", version: 1, planHash: "sha256:plan" },
    ]);
    expect(store.committed).toEqual([
      { workflowId: "wf-1", version: 1, planHash: "sha256:plan", snapshotVersion: 1 },
    ]);
    expect(store.failures).toEqual([]);

    // Credential resolution is injected and flows into the wire bundle.
    const wire = gateway.validated[0] as {
      workflows: Array<{ lanes: Record<string, { authorization: string }> }>;
    };
    expect(wire.workflows[0]!.lanes["lane-a"]!.authorization).toBe(
      "Bearer resolved-TEST_PROVIDER_KEY",
    );
  });

  test("unknown lane records a failure and never calls the gateway", async () => {
    const store = inMemoryPublicationStore({ lanes: new Map() });
    const gateway = inMemoryGateway();
    const service = createPublishService({ store, credentials, gateway });

    const result = await service.publish({
      workflowId: "wf-1",
      version: 1,
      workflowJson,
    });

    expect(result.status).toBe("error");
    expect(gateway.validated).toEqual([]);
    expect(store.compiled).toEqual([]);
    expect(store.failures).toHaveLength(1);
  });
});

function inMemoryWorkflowStore(seed: {
  workflows: WorkflowRow[];
  active?: WorkflowActiveRow[];
  versions?: WorkflowVersionRow[];
}): WorkflowStore & { removed: string[]; statuses: Map<string, string> } {
  const workflows = new Map(seed.workflows.map((w) => [w.id, w]));
  const active = new Map((seed.active ?? []).map((a) => [a.workflow_id, a]));
  const versions = seed.versions ?? [];
  const removed: string[] = [];
  const statuses = new Map<string, string>();

  return {
    removed,
    statuses,
    list: async () => [...workflows.values()],
    create: async (projectId, name, id) => {
      const row: WorkflowRow = {
        id: id ?? "generated",
        project_id: projectId,
        name,
        status: "draft",
        created_at: "2026-01-01T00:00:00Z",
        updated_at: "2026-01-01T00:00:00Z",
      };
      workflows.set(row.id, row);
      return row;
    },
    get: async (id) => workflows.get(id) ?? null,
    update: async (id, name) => {
      const row = workflows.get(id);
      if (!row) return null;
      const updated = { ...row, name };
      workflows.set(id, updated);
      return updated;
    },
    setStatus: async (id, status) => {
      statuses.set(id, status);
    },
    listVersions: async (workflowId) =>
      versions.filter((v) => v.workflow_id === workflowId),
    createNextVersion: async (workflowId, json) => {
      const existing = versions.filter((v) => v.workflow_id === workflowId);
      const version = Math.max(0, ...existing.map((v) => v.version)) + 1;
      const row: WorkflowVersionRow = {
        id: `v-${workflowId}-${version}`,
        workflow_id: workflowId,
        version,
        workflow_json: json,
        plan_hash: null,
        status: "draft",
        created_at: "2026-01-01T00:00:00Z",
      };
      versions.push(row);
      return row;
    },
    updateVersionStatus: async (workflowId, version, status) => {
      const row = versions.find(
        (v) => v.workflow_id === workflowId && v.version === version,
      );
      if (row) row.status = status;
    },
    remove: async (id) => {
      removed.push(id);
      workflows.delete(id);
    },
    getActiveVersion: async (workflowId) => active.get(workflowId) ?? null,
  };
}

const stubPublish: PublishService = {
  buildWire: async () => ({ error: "unused" }),
  validate: async () => ({
    ok: true,
    snapshot_version: 1,
    workflows: [{ workflow_id: "wf-1", plan_hash: "sha256:plan", version: 1 }],
  }),
  publish: async () => ({ status: "error", error: "unused" }),
  deactivate: async () => ({ status: "error", error: "unused" }),
};

function workflowRow(id: string): WorkflowRow {
  return {
    id,
    project_id: "p1",
    name: id,
    status: "draft",
    created_at: "2026-01-01T00:00:00Z",
    updated_at: "2026-01-01T00:00:00Z",
  };
}

describe("workflow use cases (in-memory ports)", () => {
  test("delete guard refuses an ACTIVE workflow and deletes an inactive one", async () => {
    const store = inMemoryWorkflowStore({
      workflows: [workflowRow("wf-active"), workflowRow("wf-draft")],
      active: [
        {
          workflow_id: "wf-active",
          workflow_version: 1,
          plan_hash: "sha256:x",
          snapshot_version: 1,
          updated_at: "2026-01-01T00:00:00Z",
        },
      ],
    });
    const service = createWorkflowService({ store, publish: stubPublish });

    const blocked = await service.delete("wf-active");
    expect(blocked).toEqual({ ok: false, reason: "active" });
    expect(store.removed).toEqual([]);

    const deleted = await service.delete("wf-draft");
    expect(deleted).toEqual({ ok: true });
    expect(store.removed).toEqual(["wf-draft"]);
  });

  test("validate resolves the matching stored version without a DB", async () => {
    const store = inMemoryWorkflowStore({
      workflows: [workflowRow("wf-1")],
      versions: [
        {
          id: "v1",
          workflow_id: "wf-1",
          version: 1,
          workflow_json: workflowJson,
          plan_hash: null,
          status: "draft",
          created_at: "2026-01-01T00:00:00Z",
        },
      ],
    });
    const service = createWorkflowService({ store, publish: stubPublish });

    const result = await service.validateWorkflow({
      workflowId: "wf-1",
      workflowJson,
    });
    expect(result.ok).toBe(true);
    if (result.ok) {
      expect(result.plan_hash).toBe("sha256:plan");
    }
    expect(store.statuses.get("wf-1")).toBe("compiled");
  });
});
