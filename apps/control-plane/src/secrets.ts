/**
 * Environment credential adapter.
 *
 * Implements the domain `CredentialResolver` port. Phase 6 keeps it small: a
 * lane stores a `credential_ref` pointing at an environment variable
 * (`provider: "env"`). Resolution yields the raw secret at publish time; the
 * secret itself is never stored in the DB, workflow JSON, API responses, or
 * logs. `provider: "vault"` is a documented future seam — it resolves to null
 * (auth omitted) rather than failing the publish.
 *
 * The environment is injected by the composition root so the domain never
 * reads global process state.
 */

import type { CredentialResolver } from "./domain/ports";
import type { CredentialRef } from "./domain/types";

export type { CredentialRef };

export function createEnvCredentialResolver(
  env: Record<string, string | undefined> = Bun.env as Record<string, string | undefined>,
): CredentialResolver {
  return {
    /** Resolve a credential reference to an Authorization header value.
     *  For vault references (Phase 7), returns null — traffic will flow
     *  without an Authorization header. If the upstream requires one,
     *  expect a 401. Log a warning so the silent-drop isn't invisible. */
    resolve(ref: CredentialRef | null): string | null {
      if (!ref) return null;
      if (ref.provider === "vault") {
        console.warn(
          `[secrets] vault credential "${ref.ref}" resolved to no Authorization header — upstream 401s are expected until the vault backend is wired`,
        );
        return null;
      }
      const value = env[ref.ref];
      if (!value) {
        console.warn(
          `[secrets] env credential "${ref.ref}" not found in environment — lane will have no Authorization header`,
        );
      }
      return value ? `Bearer ${value}` : null;
    },
  };
}
