/**
 * Credential references stored on lanes.
 *
 * A lane stores a `credential_ref` pointing at an environment variable
 * (`provider: "env"`) or a future vault entry (`provider: "vault"`).
 *
 * The control plane never resolves or transmits the secret: the publication
 * wire carries only the opaque `provider:name` reference, and the gateway's
 * injected credential provider resolves it inside its outer HTTP transport
 * adapter. The secret itself is never stored in the DB, workflow JSON, wire
 * snapshots, API responses, or logs.
 */

export type CredentialRef = {
  ref: string;
  provider: "env" | "vault";
};
