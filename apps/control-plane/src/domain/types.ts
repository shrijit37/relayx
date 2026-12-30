/**
 * Control-plane domain types.
 *
 * These types are owned by the inner domain layer. Persistence adapters
 * (`db/`) and credential adapters (`secrets.ts`) import them; the domain
 * never imports adapter types.
 */

export type WorkflowJson = Record<string, unknown>;

export type CredentialRef = {
  ref: string;
  provider: "env" | "vault";
};

export type WorkflowRow = {
  id: string;
  project_id: string;
  name: string;
  status: string;
  created_at: string;
  updated_at: string;
  is_active?: boolean;
};

export type WorkflowVersionRow = {
  id: string;
  workflow_id: string;
  version: number;
  workflow_json: WorkflowJson;
  plan_hash: string | null;
  status: string;
  created_at: string;
};

export type ProviderRow = {
  id: string;
  project_id: string;
  name: string;
  protocol: string;
  base_url: string;
  model: string;
  created_at: string;
  updated_at: string;
};

export type LaneRow = {
  id: string;
  project_id: string;
  provider_id: string | null;
  endpoint: string;
  base_url: string;
  egress: string;
  policies: string[];
  credential_ref: CredentialRef | null;
  created_at: string;
  updated_at: string;
};

export type LaneRecord = LaneRow;

export type PublicationRow = {
  id: string;
  workflow_id: string;
  workflow_version: number;
  plan_hash: string;
  snapshot_version: number;
  status: string;
  error: string | null;
  published_at: string;
};

export type WorkflowActiveRow = {
  workflow_id: string;
  workflow_version: number;
  plan_hash: string;
  snapshot_version: number;
  updated_at: string;
};

export type RunRow = {
  id: string;
  workflow_id: string;
  workflow_version: number;
  snapshot_version: number;
  plan_hash: string | null;
  status: string;
  input_body: unknown;
  output: unknown;
  error: string | null;
  started_at: string;
  completed_at: string | null;
};

export type PlanIdentity = {
  workflow_id: string;
  plan_hash: string;
  version: number;
};

/** Result of a gateway validate/publish call (adapter-neutral). */
export type GatewayResult =
  | { ok: true; snapshot_version: number; workflows: PlanIdentity[] }
  | { ok: false; error: string };

/** A workflow that will be part of the coherent bundle. */
export type BundleWorkflow = {
  id: string;
  version: number;
  workflowJson: Record<string, unknown>;
  revision: "active" | "target";
};

export type PublishResult = {
  status: "published" | "error";
  snapshot_version?: number;
  plan_hash?: string;
  published_at?: string;
  error?: string;
};
