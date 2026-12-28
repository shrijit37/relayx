/**
 * Model catalog routes — read-only API backed by the catalog store.
 *
 * GET /catalog/status      — sync metadata
 * GET /catalog/models      — list models (filterable by provider, capability, search)
 * GET /catalog/providers   — list providers
 * GET /catalog/logos/:id   — SVG proxy (disk-cached)
 */

import type { FastifyInstance } from "fastify";
import type { CatalogQueryStore } from "../domain/ports";

const LOGO_CACHE = new Map<string, { svg: string; fetchedAt: number }>();
const LOGO_CACHE_MAX_SIZE = 512;
const LOGO_TTL_MS = 60 * 60 * 1000; // 1h
const LOGO_BASE = "https://models.dev/logos";

export function registerCatalogRoutes(
  app: FastifyInstance,
  catalog: CatalogQueryStore,
): void {
  // ── Status ────────────────────────────────────────────────────────
  app.get("/catalog/status", async () => {
    const status = await catalog.getStatus();
    return {
      version: status.lastSyncUpdatedAt ?? "never",
      last_sync: status.lastSyncValue
        ? new Date(Number(status.lastSyncValue)).toISOString()
        : "never",
      source: "models.dev",
      model_count: status.modelCount,
      provider_count: status.providerCount,
    };
  });

  // ── Models ────────────────────────────────────────────────────────
  app.get("/catalog/models", async (req) => {
    const q = req.query as Record<string, string>;
    return catalog.listModels({
      provider: q.provider ?? null,
      capability: q.capability ?? null,
      search: q.search ?? null,
    });
  });

  // ── Providers ─────────────────────────────────────────────────────
  app.get("/catalog/providers", async () => catalog.listProviders());

  // ── Logo proxy ────────────────────────────────────────────────────
  app.get("/catalog/logos/:id", async (req, reply) => {
    const { id } = req.params as { id: string };
    const safeId = id.replace(/\.svg$/, "").replace(/[^a-zA-Z0-9_\-]/g, "");

    const cached = LOGO_CACHE.get(safeId);
    if (cached && Date.now() - cached.fetchedAt < LOGO_TTL_MS) {
      return reply
        .header("Content-Type", "image/svg+xml")
        .header("Cache-Control", "public, max-age=3600")
        .send(cached.svg);
    }

    try {
      const url = `${LOGO_BASE}/${safeId}.svg`;
      const resp = await fetch(url, {
        signal: AbortSignal.timeout(5_000),
      });
      if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
      const svg = await resp.text();
      // Evict oldest entry when cache is full.
      if (LOGO_CACHE.size >= LOGO_CACHE_MAX_SIZE) {
        const oldest = LOGO_CACHE.keys().next().value;
        if (oldest !== undefined) LOGO_CACHE.delete(oldest);
      }
      LOGO_CACHE.set(safeId, { svg, fetchedAt: Date.now() });
      return reply
        .header("Content-Type", "image/svg+xml")
        .header("Cache-Control", "public, max-age=3600")
        .send(svg);
    } catch {
      return reply.code(404).send({ error: "logo not found" });
    }
  });
}
