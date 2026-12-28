/**
 * Postgres adapter composition.
 *
 * Binds a `pg.Pool` to the control-plane's inward-facing store ports. This is
 * the only place routes/use cases obtain persistence: inner modules never see
 * a `Pool` or raw SQL.
 */

import type { Pool } from "pg";
import type {
  ControlPlaneStore,
  LaneStore,
  ProjectStore,
  ProviderStore,
  RunStore,
  WorkflowStore,
} from "../domain/ports";
import { createPostgresPublicationStore } from "./publication-store";
import { createPostgresCatalogStore } from "./catalog-store";
import { createPostgresRunReaper } from "./run-reaper";
import * as repo from "./repositories";

function createWorkflowStore(pool: Pool): WorkflowStore {
  return {
    list: () => repo.workflows.list(pool),
    create: (projectId, name, id) => repo.workflows.create(pool, projectId, name, id),
    get: (id) => repo.workflows.get(pool, id),
    update: (id, name) => repo.workflows.update(pool, id, name),
    setStatus: (id, status) => repo.workflows.setStatus(pool, id, status),
    listVersions: (workflowId) => repo.workflows.listVersions(pool, workflowId),
    createNextVersion: (workflowId, workflowJson) =>
      repo.workflows.createNextVersion(pool, workflowId, workflowJson),
    updateVersionStatus: (workflowId, version, status, planHash) =>
      repo.workflows.updateVersionStatus(pool, workflowId, version, status, planHash ?? null),
    remove: (id) => repo.workflows.remove(pool, id),
    getActiveVersion: (workflowId) => repo.workflows.getActiveVersion(pool, workflowId),
  };
}

function createProviderStore(pool: Pool): ProviderStore {
  return {
    list: (projectId) => repo.providers.list(pool, projectId),
    get: (id) => repo.providers.get(pool, id),
    create: (data) => repo.providers.create(pool, data),
    update: (id, data) => repo.providers.update(pool, id, data),
    remove: (id) => repo.providers.remove(pool, id),
  };
}

function createLaneStore(pool: Pool): LaneStore {
  return {
    list: (projectId) => repo.lanes.list(pool, projectId),
    get: (id) => repo.lanes.get(pool, id),
    create: (data) => repo.lanes.create(pool, data),
    update: (id, data) => repo.lanes.update(pool, id, data),
    remove: (id) => repo.lanes.remove(pool, id),
  };
}

function createRunStore(pool: Pool): RunStore {
  return {
    create: (data) => repo.runs.create(pool, data),
    update: (id, patch) => repo.runs.update(pool, id, patch),
    get: (id) => repo.runs.get(pool, id),
    list: (workflowId, projectId) => repo.runs.list(pool, workflowId, projectId),
  };
}

function createProjectStore(pool: Pool): ProjectStore {
  return {
    async ensureDefault(id: string): Promise<void> {
      await pool.query(
        "INSERT INTO projects (id, name) VALUES ($1, 'default') ON CONFLICT (id) DO NOTHING",
        [id],
      );
    },
  };
}

export function createPostgresControlPlaneStore(pool: Pool): ControlPlaneStore {
  return {
    publications: createPostgresPublicationStore(pool),
    workflows: createWorkflowStore(pool),
    providers: createProviderStore(pool),
    lanes: createLaneStore(pool),
    runs: createRunStore(pool),
    projects: createProjectStore(pool),
    reaper: createPostgresRunReaper(pool),
    catalog: createPostgresCatalogStore(pool),
  };
}
