/**
 * Fastify request helpers.
 */

export function projectIdOf(req: import("fastify").FastifyRequest, fallback: string): string {
  return ((req.query as Record<string, string> | undefined)?.project_id ?? fallback);
}
