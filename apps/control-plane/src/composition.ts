/**
 * Composition root for the control plane.
 *
 * Wires concrete adapters (Postgres store, env credentials, gateway HTTP
 * client) into the domain services. `index.ts` and the integration tests call
 * this; `api/routes.ts` receives the composed services and never touches a
 * `pg.Pool` or the process environment.
 */

import type { Pool } from "pg";
import { buildApp, type AppServices } from "./api/routes";
import { createPostgresControlPlaneStore } from "./db/store";
import { createEnvCredentialResolver } from "./secrets";
import { createPublishService } from "./domain/publish";
import { createWorkflowService } from "./domain/workflow-service";
import type { ControlPlaneStore } from "./domain/ports";
import type { GatewayClient } from "./gateway/client";
import type { FastifyInstance } from "fastify";

export type ControlPlaneRuntime = {
  store: ControlPlaneStore;
  services: AppServices;
  publish: ReturnType<typeof createPublishService>;
  credentials: ReturnType<typeof createEnvCredentialResolver>;
};

export async function createControlPlane(opts: {
  pool: Pool;
  gateway: GatewayClient;
  defaultProjectId?: string;
  credentials?: ReturnType<typeof createEnvCredentialResolver>;
  store?: ControlPlaneStore;
}): Promise<ControlPlaneRuntime> {
  const defaultProjectId = opts.defaultProjectId ?? "proj_default";
  const store = opts.store ?? createPostgresControlPlaneStore(opts.pool);
  const credentials = opts.credentials ?? createEnvCredentialResolver();
  const publish = createPublishService({
    store: store.publications,
    credentials,
    gateway: opts.gateway,
  });
  const workflows = createWorkflowService({ store: store.workflows, publish });
  await store.projects.ensureDefault(defaultProjectId);

  const services: AppServices = {
    workflows,
    runs: store.runs,
    providers: store.providers,
    lanes: store.lanes,
    catalog: store.catalog,
    gateway: opts.gateway,
    defaultProjectId,
  };

  return { store, services, publish, credentials };
}

/** Compose the control plane and build its Fastify application. */
export async function createApp(opts: {
  pool: Pool;
  gateway: GatewayClient;
  defaultProjectId?: string;
  credentials?: ReturnType<typeof createEnvCredentialResolver>;
  store?: ControlPlaneStore;
}): Promise<FastifyInstance> {
  const runtime = await createControlPlane(opts);
  return buildApp(runtime.services);
}
