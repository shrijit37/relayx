/**
 * Wire types exchanged with the gateway admin API (`/validate`, `/publish`).
 * Mirrors `WireSnapshot`/`WireWorkflow`/`WireLane` in
 * `apps/gateway/src/application/publication.rs`. The gateway is the only
 * compiler — these are the compile+publish contract.
 */

/** Encode a credential reference as the opaque `provider:name` form the
 * gateway's credential provider resolves at the HTTP boundary. */
export function encodeCredentialRef(
  ref: { provider: string; ref: string } | null,
): string | null {
  return ref ? `${ref.provider}:${ref.ref}` : null;
}

export type WireLane = {
  base_url: string;
  /** Opaque credential reference (e.g. `env:OPENAI_API_KEY`), never a secret. */
  credential_ref?: string | null;
};

export type WireWorkflow = {
  id: string;
  workflow: Record<string, unknown>;
  lanes: Record<string, WireLane>;
  /** The ACTIVE version this workflow was compiled from (run identity). */
  version: number;
};

export type WireExtension = {
  kind: string;
  version: number;
};

export type WireSnapshot = {
  snapshot_version: number;
  workflows: WireWorkflow[];
  extensions?: WireExtension[];
};
