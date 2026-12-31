// tvs-mobile Cloudflare free-tier Worker: token-scoped subscription
// distribution from KV + token management in D1. Mirrors the serve
// public surface routes. See docs/design/cloudflare-free.md.

export interface Env {
  DOCS: KVNamespace;
  DB: D1Database;
  TVS_ADMIN_TOKEN: string;
  ADMIN_LIMITER: { limit(opts: { key: string }): Promise<{ success: boolean }> };
}

// Must equal DEPLOY_TEMPLATE_VERSION in crates/cli (meta.schema).
const SCHEMA_VERSION = 1;

const CLIENTS = ["libretv", "tvbox", "lunatv", "plain", "drpy"] as const;
const SCOPES = ["family", "adult", "all"] as const;
type Scope = (typeof SCOPES)[number];

interface Meta {
  schema?: number;
  version?: string;
  generated_at?: number;
  groups?: number;
  family?: number;
  adult?: number;
  unknown?: number;
  adult_enabled?: boolean;
}

async function sha256Hex(text: string): Promise<string> {
  const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(text));
  return [...new Uint8Array(digest)].map((b) => b.toString(16).padStart(2, "0")).join("");
}

function timingSafeEqual(a: string, b: string): boolean {
  if (a.length !== b.length) return false;
  let diff = 0;
  for (let i = 0; i < a.length; i++) diff |= a.charCodeAt(i) ^ b.charCodeAt(i);
  return diff === 0;
}

function json(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json", "cache-control": "no-store" },
  });
}

async function readMeta(env: Env): Promise<Meta | null> {
  try {
    const raw = await env.DOCS.get("meta");
    return raw ? (JSON.parse(raw) as Meta) : null;
  } catch {
    return null;
  }
}

/** Adult/all allowed only with a known-schema meta that enables it. */
function adultAllowed(meta: Meta | null): boolean {
  return meta?.schema === SCHEMA_VERSION && meta.adult_enabled === true;
}

async function handleHealthz(env: Env): Promise<Response> {
  const meta = await readMeta(env);
  if (!meta) return json({ status: "no-snapshot" }, 503);
  return json({
    status: "ok",
    groups: meta.groups ?? 0,
    snapshot_at: meta.generated_at ?? 0,
  });
}

async function handleSubscription(
  env: Env,
  request: Request,
  token: string,
  client: string,
  file: string,
): Promise<Response> {
  const match = /^(family|adult|all)(-fast)?\.(json|txt)$/.exec(file);
  if (!match || !(CLIENTS as readonly string[]).includes(client)) {
    return json({ error: "not found" }, 404);
  }
  const scope = match[1] as Scope;
  const hash = await sha256Hex(token);
  const row = await env.DB.prepare(
    "SELECT id, scope, last_used_at FROM tokens WHERE hash = ? AND revoked_at IS NULL",
  )
    .bind(hash)
    .first<{ id: number; scope: string; last_used_at: number | null }>();
  // Invalid token: always 401, before any scope/adult disclosure.
  if (!row || row.scope !== scope) return json({ error: "unauthorized" }, 401);

  if (scope !== "family" && !adultAllowed(await readMeta(env))) {
    return json({ error: "not found" }, 404);
  }

  const key = `docs/${client}-${file}`;
  const { value, metadata } = await env.DOCS.getWithMetadata<{ etag?: string }>(key);
  if (value === null) return json({ error: "not found" }, 404);

  const now = Math.floor(Date.now() / 1000);
  if (!row.last_used_at || now - row.last_used_at >= 60) {
    await env.DB.prepare("UPDATE tokens SET last_used_at = ? WHERE id = ?")
      .bind(now, row.id)
      .run();
  }

  const etag = metadata?.etag ? `"${metadata.etag}"` : null;
  if (etag && request.headers.get("if-none-match") === etag) {
    return new Response(null, { status: 304, headers: { etag } });
  }
  const headers: Record<string, string> = {
    "content-type": file.endsWith(".json") ? "application/json" : "text/plain; charset=utf-8",
    "cache-control": "private, no-cache",
  };
  if (etag) headers.etag = etag;
  return new Response(value, { headers });
}

async function requireAdmin(env: Env, request: Request): Promise<Response | null> {
  const ip = request.headers.get("cf-connecting-ip") ?? "unknown";
  const { success } = await env.ADMIN_LIMITER.limit({ key: ip });
  if (!success) return json({ error: "rate limited" }, 429);
  const auth = request.headers.get("authorization") ?? "";
  const presented = auth.startsWith("Bearer ") ? auth.slice(7) : "";
  const [a, b] = await Promise.all([sha256Hex(presented), sha256Hex(env.TVS_ADMIN_TOKEN ?? "")]);
  if (!env.TVS_ADMIN_TOKEN || !timingSafeEqual(a, b)) {
    return json({ error: "unauthorized" }, 401);
  }
  return null;
}

function subscriptionUrls(origin: string, token: string, scope: Scope): string[] {
  const ext = (c: string) => (c === "libretv" || c === "tvbox" || c === "drpy" ? "json" : "txt");
  return CLIENTS.map((c) => `${origin}/s/${token}/sub/${c}/${scope}.${ext(c)}`);
}

async function handleAdmin(env: Env, request: Request, url: URL): Promise<Response> {
  const denied = await requireAdmin(env, request);
  if (denied) return denied;

  if (url.pathname === "/api/v1/status" && request.method === "GET") {
    const meta = await readMeta(env);
    return json({ meta, schema: SCHEMA_VERSION });
  }

  if (url.pathname === "/api/v1/tokens" && request.method === "GET") {
    const { results } = await env.DB.prepare(
      "SELECT id, scope, label, masked, created_at, last_used_at, revoked_at FROM tokens ORDER BY id",
    ).all();
    return json({ tokens: results });
  }

  if (url.pathname === "/api/v1/tokens" && request.method === "POST") {
    const body = (await request.json().catch(() => ({}))) as { scope?: string; label?: string };
    if (!(SCOPES as readonly string[]).includes(body.scope ?? "")) {
      return json({ error: "scope must be family, adult or all" }, 400);
    }
    const scope = body.scope as Scope;
    if (scope !== "family" && !adultAllowed(await readMeta(env))) {
      return json({ error: "adult tier is disabled" }, 400);
    }
    const bytes = crypto.getRandomValues(new Uint8Array(32));
    const token = [...bytes].map((b) => b.toString(16).padStart(2, "0")).join("");
    const now = Math.floor(Date.now() / 1000);
    const masked = `${token.slice(0, 4)}…${token.slice(-4)}`;
    await env.DB.prepare(
      "INSERT INTO tokens (hash, scope, label, masked, created_at) VALUES (?, ?, ?, ?, ?)",
    )
      .bind(await sha256Hex(token), scope, body.label ?? "", masked, now)
      .run();
    return json({ token, scope, urls: subscriptionUrls(url.origin, token, scope) }, 201);
  }

  const del = /^\/api\/v1\/tokens\/(\d+)$/.exec(url.pathname);
  if (del && request.method === "DELETE") {
    const now = Math.floor(Date.now() / 1000);
    const res = await env.DB.prepare(
      "UPDATE tokens SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL",
    )
      .bind(now, Number(del[1]))
      .run();
    if (!res.meta.changes) return json({ error: "not found" }, 404);
    return json({ revoked: Number(del[1]) });
  }

  return json({ error: "not found" }, 404);
}

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);
    if (url.pathname === "/healthz" && request.method === "GET") {
      return handleHealthz(env);
    }
    const sub = /^\/s\/([^/]+)\/sub\/([^/]+)\/([^/]+)$/.exec(url.pathname);
    if (sub && request.method === "GET") {
      return handleSubscription(env, request, sub[1], sub[2], sub[3]);
    }
    if (url.pathname.startsWith("/api/v1/")) {
      return handleAdmin(env, request, url);
    }
    return json({ error: "not found" }, 404);
  },
};
