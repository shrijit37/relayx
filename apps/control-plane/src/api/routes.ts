/**
 * Control-plane route wiring.
 *
 * HTTP adapters only: they validate request input, call an injected domain
 * service / store port, and map results to Fastify responses. Composition
 * (`src/composition.ts`) supplies the concrete adapters; this module never
 * imports `pg` or the process environment.
 *
 * Route registrations are split by resource into `routes/`:
 * - `routes/health.ts` — health probes
 * - `routes/workflows.ts` — workflow CRUD + validate/publish/rollback/run
 * - `routes/providers.ts` — provider CRUD
 * - `routes/lanes.ts` — lane CRUD
 */

import Fastify, { type FastifyInstance } from "fastify";
import cors from "@fastify/cors";
import type {
  CatalogQueryStore,
  LaneStore,
  ProviderStore,
  RunStore,
} from "../domain/ports";
import type { WorkflowService } from "../domain/workflow-service";
import type { GatewayClient } from "../gateway/client";
import { registerHealthRoutes } from "./routes/health";
import { registerWorkflowRoutes } from "./routes/workflows";
import { registerProviderRoutes } from "./routes/providers";
import { registerLaneRoutes } from "./routes/lanes";
import { registerRunRoutes } from "./routes/runs";
import { registerCatalogRoutes } from "../models-dev/routes";

export type AppServices = {
  workflows: WorkflowService;
  runs: RunStore;
  providers: ProviderStore;
  lanes: LaneStore;
  catalog: CatalogQueryStore;
  gateway: GatewayClient;
  defaultProjectId: string;
};

export async function buildApp(services: AppServices): Promise<FastifyInstance> {
  const app = Fastify({ logger: true });
  await app.register(cors, { origin: true });

  registerHealthRoutes(app, services.gateway);
  registerWorkflowRoutes(app, {
    workflows: services.workflows,
    runs: services.runs,
    gateway: services.gateway,
  });
  registerProviderRoutes(app, services.providers, services.defaultProjectId);
  registerLaneRoutes(app, services.lanes, services.defaultProjectId);
  registerRunRoutes(app, services.runs);
  registerCatalogRoutes(app, services.catalog);

  return app;
}
