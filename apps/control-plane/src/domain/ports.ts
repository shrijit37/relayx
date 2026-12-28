/**
 * Inward-facing ports for the control-plane domain.
 *
 * The domain use cases depend on these interfaces only. PostgreSQL
 * repositories (`db/`), the env credential resolver (`secrets.ts`), and the
 * gateway client (`gateway/client.ts`) are adapters that implement them.
 */

import type {
  BundleWorkflow,
  CredentialRef,
  GatewayResult,
  LaneRecord,
  LaneRow,
  ProviderRow,
  PublishResult,
  RunRow,
  WorkflowActiveRow,
  WorkflowJson,
  WorkflowRow,
  WorkflowVersionRow,
} from "./types";

// ── Publication ports ─────────────────────────────────────────────────

export interface PublicationStore {
  listActiveWorkflows(exceptWorkflowIds?: string[]): Promise<BundleWorkflow[]>;
  getLane(id: string): Promise<LaneRecord | null>;
  nextSnapshotVersion(): Promise<number>;
  recordCompiled(workflowId: string, version: number, planHash: string): Promise<void>;
  recordPublished(
    workflowId: string,
    version: number,
    planHash: string,
    snapshotVersion: number,
  ): Promise<string>;
  recordFailure(input: {
    workflowId: string;
    version: number;
    error: string;
    revertTo?: "draft" | "compiled";
    planHash?: string;
    snapshotVersion?: number;
  }): Promise<void>;
  removeActivePointer(workflowId: string): Promise<void>;
}

export interface CredentialResolver {
  resolve(ref: CredentialRef | null): string | null;
}

export interface PublishGateway {
  validate(payload: unknown): Promise<GatewayResult>;
  publish(payload: unknown): Promise<GatewayResult>;
}

export interface PublishService {
  buildWire(opts: {
    workflowId: string;
    workflowJson: Record<string, unknown>;
    version: number;
  }): Promise<import("./wire").WireSnapshot | { error: string }>;

  validate(opts: {
    workflowId: string;
    workflowJson: Record<string, unknown>;
    version: number;
  }): Promise<
    | { ok: true; snapshot_version: number; workflows: import("./types").PlanIdentity[] }
    | { ok: false; error: string }
  >;

  publish(opts: {
    workflowId: string;
    version: number;
    workflowJson: Record<string, unknown>;
  }): Promise<PublishResult>;

  deactivate(opts: {
    workflowId: string;
  }): Promise<{ status: "deactivated" | "error"; error?: string }>;
}

// ── Repository ports ──────────────────────────────────────────────────

export interface WorkflowStore {
  list(): Promise<WorkflowRow[]>;
  create(projectId: string, name: string, id?: string): Promise<WorkflowRow>;
  get(id: string): Promise<WorkflowRow | null>;
  update(id: string, name: string): Promise<WorkflowRow | null>;
  setStatus(id: string, status: string): Promise<void>;
  listVersions(workflowId: string): Promise<WorkflowVersionRow[]>;
  createNextVersion(workflowId: string, workflowJson: WorkflowJson): Promise<WorkflowVersionRow>;
  updateVersionStatus(
    workflowId: string,
    version: number,
    status: string,
    planHash?: string | null,
  ): Promise<void>;
  remove(id: string): Promise<void>;
  getActiveVersion(workflowId: string): Promise<WorkflowActiveRow | null>;
}

export interface ProviderStore {
  list(projectId: string): Promise<ProviderRow[]>;
  get(id: string): Promise<ProviderRow | null>;
  create(data: Omit<ProviderRow, "id" | "created_at" | "updated_at">): Promise<ProviderRow>;
  update(
    id: string,
    data: Partial<Pick<ProviderRow, "name" | "protocol" | "base_url" | "model">>,
  ): Promise<ProviderRow | null>;
  remove(id: string): Promise<void>;
}

export interface LaneStore {
  list(projectId: string): Promise<LaneRow[]>;
  get(id: string): Promise<LaneRow | null>;
  create(
    data: Omit<LaneRow, "id" | "created_at" | "updated_at"> & { id?: string },
  ): Promise<LaneRow>;
  update(
    id: string,
    data: Partial<
      Pick<
        LaneRow,
        "endpoint" | "base_url" | "egress" | "policies" | "provider_id" | "credential_ref"
      >
    >,
  ): Promise<LaneRow | null>;
  remove(id: string): Promise<void>;
}

export interface RunStore {
  create(data: {
    workflow_id: string;
    workflow_version: number;
    snapshot_version: number;
    plan_hash?: string | null;
    input_body?: unknown;
  }): Promise<RunRow>;
  update(
    id: string,
    patch: { status?: string; output?: unknown; error?: string | null; completed_at?: string },
  ): Promise<RunRow | null>;
  get(id: string): Promise<RunRow | null>;
  list(workflowId?: string, projectId?: string): Promise<RunRow[]>;
}

export interface ProjectStore {
  ensureDefault(id: string): Promise<void>;
}

export interface RunReaper {
  reapStale(staleAfterMs: number): Promise<number>;
}

// ── Model catalog ports ───────────────────────────────────────────────

export type CatalogStatusRecord = {
  providerCount: number;
  modelCount: number;
  lastSyncValue: string | null;
  lastSyncUpdatedAt: string | null;
};

export type CatalogModelFilters = {
  provider?: string | null;
  capability?: string | null;
  search?: string | null;
};

export type CatalogProviderRecord = {
  id: string;
  display_name: string;
  logo_path: string | null;
  updated_at: string;
};

export type CatalogProviderInput = {
  id: string;
  display_name: string;
};

export type CatalogModelInput = {
  name: string;
  description?: string;
  family?: string;
  modalities: unknown;
  tool_call: boolean;
  reasoning: boolean;
  structured_output?: boolean;
  attachment: boolean;
  temperature: boolean;
  cost?: unknown;
  limit?: unknown;
  knowledge?: string;
  release_date?: string;
  open_weights: boolean;
};

export type CatalogSyncPayload = {
  providers: CatalogProviderInput[];
  models: Record<string, CatalogModelInput>;
  etag: string | null;
  syncedAt: string;
};

export interface CatalogQueryStore {
  getStatus(): Promise<CatalogStatusRecord>;
  listModels(filters: CatalogModelFilters): Promise<Record<string, unknown>[]>;
  listProviders(): Promise<CatalogProviderRecord[]>;
}

export interface CatalogSyncStore {
  getStoredEtag(): Promise<string | null>;
  saveLastSync(value: string): Promise<void>;
  replaceCatalog(payload: CatalogSyncPayload): Promise<void>;
  getCatalogCounts(): Promise<{ providerCount: number; modelCount: number }>;
}

export type CatalogStore = CatalogQueryStore & CatalogSyncStore;

export interface ControlPlaneStore {
  publications: PublicationStore;
  workflows: WorkflowStore;
  providers: ProviderStore;
  lanes: LaneStore;
  runs: RunStore;
  projects: ProjectStore;
  reaper: RunReaper;
  catalog: CatalogStore;
}
