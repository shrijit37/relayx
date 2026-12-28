/**
 * Publication service — the operational heart of Phase 6.
 *
 * ```text
 * load workflow version
 *   → gather ALL active workflows + the one being published
 *   → resolve every referenced lane record (credential_ref → authorization)
 *   → build ONE coherent WireSnapshot (global monotonic snapshot_version)
 *   → gateway /validate (compile-only, deterministic plan hash)
 *   → persist COMPILED + plan_hash
 *   → gateway /publish (atomic — replaces the whole runtime bundle)
 *   → persist PUBLISHED + publication record + ACTIVE pointer (one txn)
 * ```
 *
 * The wire bundle always carries EVERY active workflow, not just the one being
 * published: the gateway swap is all-or-nothing for the whole runtime, so a
 * single-workflow publish would silently drop every other workflow from the
 * data plane (review finding #2). Publishing B therefore preserves A.
 *
 * Any failure leaves the previously active runtime untouched — the gateway
 * swaps snapshot + lane pools only on a successful compile of the whole
 * bundle.
 *
 * Persistence, credential resolution, and gateway transport are ports:
 * this use case never imports `pg`, the environment, or an HTTP client.
 */

import type { CredentialResolver, PublicationStore, PublishGateway, PublishService } from "./ports";
import type { BundleWorkflow, LaneRecord, PublishResult } from "./types";
import type { WireSnapshot, WireWorkflow, WireLane } from "./wire";

/**
 * Lane ids a workflow references: llm.lane_id, fallback providers, retry
 * target. The compiler rejects lane-less LLM nodes, so an unresolved
 * referenced lane is a hard failure, never a silent "default".
 */
export function collectReferencedLanes(workflowJson: Record<string, unknown>): Set<string> {
  const ids = new Set<string>();
  const nodes = Array.isArray(workflowJson.nodes) ? workflowJson.nodes : [];
  for (const node of nodes as Array<Record<string, unknown>>) {
    const config = (node?.config ?? {}) as Record<string, unknown>;
    if (typeof config.lane_id === "string") ids.add(config.lane_id as string);
    if (Array.isArray(config.providers)) {
      for (const p of config.providers as Array<Record<string, unknown>>) {
        if (typeof p.lane_id === "string") ids.add(p.lane_id as string);
      }
    }
    const target = config.target as Record<string, unknown> | undefined;
    if (target && typeof target.lane_id === "string") ids.add(target.lane_id as string);
  }
  return ids;
}

/**
 * Distinct custom extension kinds referenced by a workflow's Custom nodes.
 *
 * Walks `workflowJson.nodes` looking for `config.kind === "custom"` and
 * reading `config.ext_kind` (the extension kind identifier after the
 * serde `ext_kind` rename). Returns the set of distinct kinds so the
 * wire snapshot can carry extension metadata for observability.
 */
export function collectCustomExtensionKinds(workflowJson: Record<string, unknown>): Set<string> {
  const kinds = new Set<string>();
  const nodes = Array.isArray(workflowJson.nodes) ? workflowJson.nodes : [];
  for (const node of nodes as Array<Record<string, unknown>>) {
    const config = (node?.config ?? {}) as Record<string, unknown>;
    if (config.kind === "custom" && typeof config.ext_kind === "string" && config.ext_kind) {
      kinds.add(config.ext_kind as string);
    }
  }
  return kinds;
}

/** Resolve a lane row to the wire lane config, credentials out-of-band. */
function toWireLane(lane: LaneRecord, credentials: CredentialResolver): WireLane {
  return {
    base_url: lane.base_url,
    authorization: credentials.resolve(lane.credential_ref),
  };
}

/**
 * Build the wire bundle WITHOUT allocating a snapshot version.
 * The snapshot version is a placeholder (0) that must be patched via
 * `allocateSnapshotVersion` before sending to the gateway. This avoids
 * burning a version number when validation or lane resolution fails.
 *
 * `getExtVersions` is an optional callback that maps a set of extension
 * kind strings to a `{ kind → version }` record for snapshot metadata.
 * When omitted, all collected kinds get version 0 (the placeholder).
 */
export async function buildCoherentWireNoVersion(
  flows: BundleWorkflow[],
  getLane: (id: string) => Promise<LaneRecord | null>,
  credentials: CredentialResolver,
  getExtVersions?: (kinds: Set<string>) => Record<string, number>,
): Promise<WireSnapshot | { error: string }> {
  const workflows: WireWorkflow[] = [];
  const allKinds = new Set<string>();

  for (const flow of flows) {
    const referenced = collectReferencedLanes(flow.workflowJson);
    const flowLanes: Record<string, WireLane> = {};
    for (const id of referenced) {
      const lane = await getLane(id);
      if (!lane) return { error: `workflow '${flow.id}' references unknown lane '${id}'` };
      flowLanes[id] = toWireLane(lane, credentials);
    }

    // Collect custom extension kinds from this workflow's Custom nodes.
    for (const kind of collectCustomExtensionKinds(flow.workflowJson)) {
      allKinds.add(kind);
    }

    workflows.push({
      id: flow.id,
      workflow: flow.workflowJson,
      lanes: flowLanes,
      version: flow.version,
    });
  }

  // Build extension metadata: kind + version for each distinct extension
  // referenced by any workflow in the bundle. The actual validator/executor
  // trait objects live in the runtime registry, not here.
  const versionMap = getExtVersions ? getExtVersions(allKinds) : {};
  const extensions = [...allKinds].map((kind) => ({
    kind,
    version: versionMap[kind] ?? 0,
  }));

  // Placeholder — patched by allocateSnapshotVersion before gateway publish.
  return { snapshot_version: 0, workflows, extensions };
}

/**
 * Allocate a real snapshot version and patch it into a wire bundle.
 * Call this ONLY when the wire has been validated and is about to be
 * published — this is the only point where a snapshot version is allocated.
 */
export async function allocateSnapshotVersion(
  wire: WireSnapshot,
  nextSnapshotVersion: () => Promise<number>,
): Promise<WireSnapshot> {
  const snapshot_version = await nextSnapshotVersion();
  return { ...wire, snapshot_version };
}

export function createPublishService(deps: {
  store: PublicationStore;
  credentials: CredentialResolver;
  gateway: PublishGateway;
}): PublishService {
  const { store, credentials, gateway } = deps;

  /** Build the coherent wire bundle WITHOUT allocating a snapshot version.
   * The version is a placeholder (0) that must be patched via
   * `allocateSnapshotVersion` before sending to the gateway for publish.
   * Validation does not need a real version — the plan hash is deterministic
   * from the workflow definition.
   */
  async function buildWire(opts: {
    workflowId: string;
    workflowJson: Record<string, unknown>;
    version: number;
  }): Promise<WireSnapshot | { error: string }> {
    const others = await store.listActiveWorkflows([opts.workflowId]);
    return buildCoherentWireNoVersion(
      [
        {
          id: opts.workflowId,
          version: opts.version,
          workflowJson: opts.workflowJson,
          revision: "target" as const,
        },
        ...others,
      ],
      (id) => store.getLane(id),
      credentials,
    );
  }

  return {
    /** Build the coherent wire bundle (validate/compile proxy uses this). */
    buildWire,

    /**
     * Compile-only dry-run: build the coherent wire bundle and send it to the
     * gateway's `/validate` endpoint without mutating the active runtime.
     */
    async validate(opts: {
      workflowId: string;
      workflowJson: Record<string, unknown>;
      version: number;
    }) {
      const wire = await buildWire(opts);
      if ("error" in wire) return { ok: false as const, error: wire.error };
      const result = await gateway.validate(wire);
      if (!result.ok) return { ok: false as const, error: result.error };
      return {
        ok: true as const,
        snapshot_version: result.snapshot_version,
        workflows: result.workflows,
      };
    },

    /**
     * Full publish pipeline for one workflow version.
     */
    async publish(opts: {
      workflowId: string;
      version: number;
      workflowJson: Record<string, unknown>;
    }): Promise<PublishResult> {
      const { workflowId, version, workflowJson } = opts;

      const wire = await buildWire({ workflowId, workflowJson, version });
      if ("error" in wire) {
        await store.recordFailure({
          workflowId,
          version,
          error: wire.error,
          revertTo: "draft",
        });
        return { status: "error", error: wire.error };
      }

      // Compile-only dry-run on the gateway: deterministic plan hash + validation.
      // Version is still a placeholder (0) here — allocated only after validation
      // succeeds so failed validates don't burn snapshot version numbers.
      const validated = await gateway.validate(wire);
      if (!validated.ok) {
        await store.recordFailure({
          workflowId,
          version,
          error: validated.error,
          revertTo: "draft",
          planHash: "",
          snapshotVersion: wire.snapshot_version,
        });
        return { status: "error", error: validated.error };
      }
      const planHash =
        validated.workflows.find((w) => w.workflow_id === workflowId)?.plan_hash ?? "";
      await store.recordCompiled(workflowId, version, planHash);

      // Allocate a real snapshot version NOW — only after validation passed.
      const publishedWire = await allocateSnapshotVersion(wire, () => store.nextSnapshotVersion());

      // Atomic publish — the gateway swaps snapshot + lane pools in one store.
      const published = await gateway.publish(publishedWire);
      if (!published.ok) {
        await store.recordFailure({
          workflowId,
          version,
          error: published.error,
          revertTo: "compiled",
          planHash,
          snapshotVersion: publishedWire.snapshot_version,
        });
        return { status: "error", error: published.error };
      }

      // Post-publish metadata as ONE transaction: if control-plane state and
      // the gateway swap ever disagree, a crash here leaves ACTIVE pointer
      // consistent with the gateway (no silent rollback on next reboot).
      const publishedAt = await store.recordPublished(
        workflowId,
        version,
        planHash,
        published.snapshot_version,
      );
      return {
        status: "published",
        snapshot_version: published.snapshot_version,
        plan_hash: planHash,
        published_at: publishedAt,
      };
    },

    /**
     * Deactivate a workflow: republish the coherent bundle WITHOUT this
     * workflow, then remove the `workflow_active` pointer. The gateway
     * stops serving this workflow; the control-plane status reverts to
     * `draft`; the DELETE guard no longer blocks deletion.
     */
    async deactivate(opts: {
      workflowId: string;
    }): Promise<{ status: "deactivated" | "error"; error?: string }> {
      const { workflowId } = opts;

      // Build the coherent wire bundle EXCLUDING the target workflow.
      const others = await store.listActiveWorkflows([workflowId]);
      if (others.length === 0) {
        // No other active workflows — just remove the pointer and skip
        // a gateway publish (nothing left to serve).
        await store.removeActivePointer(workflowId);
        return { status: "deactivated" };
      }

      const wire = await buildCoherentWireNoVersion(
        others.map((w) => ({ ...w, revision: "active" as const })),
        (id) => store.getLane(id),
        credentials,
      );
      if ("error" in wire) {
        return { status: "error", error: wire.error };
      }

      const publishedWire = await allocateSnapshotVersion(wire, () => store.nextSnapshotVersion());
      const published = await gateway.publish(publishedWire);
      if (!published.ok) {
        return { status: "error", error: published.error };
      }

      // Remove the active pointer and revert status to draft.
      await store.removeActivePointer(workflowId);
      return { status: "deactivated" };
    },
  };
}
