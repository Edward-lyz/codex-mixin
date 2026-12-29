import { DurableObject } from "cloudflare:workers";

// Only routing metadata and opaque frames cross this boundary. Each room and
// the account-wide counter store one aggregate, never frames or identifiers.
const endpoint =
  /^\/_mixin\/(host|client|accept)\/([A-Za-z0-9_-]{43})(?:\/([a-f0-9-]{36}))?$/;
const reject = (status) =>
  new Response(null, { status, headers: { "Cache-Control": "no-store" } });

// Free plan pilot. Budget an admitted upgrade as two DO calls (gate + room).
// Each block costs one reservation plus 200/20 incoming message equivalents.
// 8,000 * 2 + 4,000 * 11 + up to 12,000 room cleanup alarms = 72,000.
// Leave headroom for refusals and other apps. Platform limits still apply.
// Operators may lower these four ceilings for smaller pilots. Deployment
// bindings cannot silently raise the free-plan defaults.
const GLOBAL = { opens: 8_000, blocks: 4_000 };
const ROOM = { opens: 800, blocks: 400 }; // 10% per publishing certificate.
const BLOCK = 200;
const DAY = 86_400_000;
const GATE_TIMEOUT = 5000; // Fail closed well before the DO critical section timeout.
const today = () => Math.floor(Date.now() / DAY);
// This name cannot be a 43-character public fingerprint. Use the existing
// SQLite namespace so enabling the guard requires no new service or migration.
const POOL = "relay-daily-v1";
const exhausted = () =>
  new Response(null, {
    status: 429,
    headers: {
      "Cache-Control": "no-store",
      "Retry-After": String(Math.ceil((DAY - (Date.now() % DAY)) / 1000)),
    },
  });
// A deny-only cache. Eviction can cause an extra counter lookup, never a grant.
let closedDay = -1;

export default {
  async fetch(req, env) {
    const url = new URL(req.url);
    if (url.pathname === "/_mixin/health") return reject(204);
    if (url.pathname === "/_mixin/version")
      return Response.json(
        {
          source:
            "https://github.com/Edward-lyz/codex-mixin/tree/main/cloudflare/relay",
          license: "MIT",
          sha256: env.SOURCE_SHA256,
        },
        { headers: { "Cache-Control": "no-store" } },
      );
    const match = endpoint.exec(url.pathname);
    if (
      !match ||
      url.search ||
      req.method !== "GET" ||
      req.headers.get("Upgrade")?.toLowerCase() !== "websocket" ||
      req.headers.has("Origin") ||
      req.headers.has("Authorization") ||
      (match[1] === "accept") !== Boolean(match[3])
    )
      return reject(404);
    const room = env.ROOMS.getByName(match[2]);
    // Reserve both sides of a connection together, even if a host goes
    // offline before it can accept. Only that pending nonce can redeem it.
    if (match[1] === "accept") {
      return room.fetch("https://room.invalid/accept/" + match[3], {
        headers: { Upgrade: "websocket" },
      });
    }
    const day = today();
    if (closedDay === day) return exhausted();
    try {
      const gate = await env.ROOMS.getByName(POOL).fetch(
        "https://budget.invalid/" + match[1],
        {
          signal: AbortSignal.timeout(GATE_TIMEOUT),
        },
      );
      if (gate.status === 429) {
        closedDay = day;
        return exhausted();
      }
      if (!gate.ok || today() !== day) return reject(503);
    } catch {
      return reject(503);
    }
    return room.fetch("https://room.invalid/" + match[1] + "/", {
      headers: { Upgrade: "websocket" },
    });
  },
};

export class Relay extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    this.pool = ctx.id.equals(env.ROOMS.idFromName(POOL));
    const max = this.pool ? GLOBAL : ROOM;
    const prefix = this.pool ? "DAILY_" : "ROOM_";
    this.limits = {
      opens: Math.min(max.opens, Number(env[prefix + "OPENS"] ?? max.opens)),
      blocks: Math.min(
        max.blocks,
        Number(env[prefix + "BLOCKS"] ?? max.blocks),
      ),
    };
    // Protocol pings are answered by Cloudflare. Old clients' text heartbeats
    // pass through the same bounded path as every other application message.
    ctx.setWebSocketAutoResponse();
  }
  socket(tag) {
    return this.ctx.getWebSockets(tag).find((ws) => ws.readyState === 1);
  }

  // Synchronous SQLite KV operations cannot interleave. Reserve before letting
  // data out; unused credit on disconnect is intentionally not refunded.
  #spend(kind, count = 1) {
    const day = today();
    const kv = this.ctx.storage.kv;
    let row = kv.get("daily");
    const fresh = !row || row.day < day;
    if (fresh) row = { day, opens: 0, blocks: 0 };
    // No fresh sockets when there is no message budget. Existing connections
    // can still finish their already granted block. Bad overrides fail closed.
    if (
      row.day !== day ||
      !(row.blocks < this.limits.blocks) ||
      !(row[kind] + count <= this.limits[kind])
    )
      return false;
    row[kind] += count;
    kv.put("daily", row);
    if (fresh && !this.pool) {
      // Spread cleanup over the first UTC hour. At most one alarm per room
      // per day, with no timer or retained identifier in the global gate.
      this.ctx.waitUntil(
        this.ctx.storage.setAlarm(
          (day + 1) * DAY + Math.floor(Math.random() * 3_600_000),
        ),
      );
    }
    return true;
  }

  async alarm() {
    const row = this.ctx.storage.kv.get("daily");
    if (!this.pool && row && row.day < today()) {
      await this.ctx.storage.deleteAll();
    }
  }

  fetch(req) {
    const [, role, nonce] = new URL(req.url).pathname.split("/");
    if (this.pool) {
      if (!["host", "client", "blocks"].includes(role)) return reject(404);
      return this.#spend(
        role === "blocks" ? "blocks" : "opens",
        role === "client" ? 2 : 1,
      )
        ? reject(204)
        : exhausted();
    }
    const host = this.socket("host");
    if (role === "host" && host) return reject(409);
    if (role !== "host" && !host) return reject(503);
    // Keep a small bounded set per share, not an unbounded offline mailbox.
    if (role === "client" && this.ctx.getWebSockets("client").length >= 16)
      return reject(429);
    if (role === "accept") {
      const client = this.socket("client:" + nonce);
      const ticket = client?.deserializeAttachment();
      if (!ticket?.pending || this.socket("accept:" + nonce))
        return reject(404);
      if (ticket.day !== today()) {
        client.close(1013, "retry after reset");
        return reject(503);
      }
      client.serializeAttachment({ role: "client", id: nonce });
    } else if (!this.#spend("opens", role === "client" ? 2 : 1)) {
      return exhausted();
    }
    const id = role === "client" ? crypto.randomUUID() : nonce;
    const [socket, peer] = Object.values(new WebSocketPair());
    this.ctx.acceptWebSocket(peer, [role, role + ":" + id]);
    peer.serializeAttachment(
      role === "client"
        ? { role, id, pending: true, day: today() }
        : { role, id },
    );
    if (role === "client") host.send(id);
    if (role === "host") peer.send("ready");
    return new Response(null, { status: 101, webSocket: socket });
  }
  webSocketMessage(ws, bytes) {
    const { role, id } = ws.deserializeAttachment();
    const heartbeat = role === "host" && bytes === "ping";
    if (
      !heartbeat &&
      (role === "host" ||
        !(bytes instanceof ArrayBuffer) ||
        bytes.byteLength > 65536)
    ) {
      ws.close(1008, "invalid frame");
      return;
    }
    const other = heartbeat
      ? ws
      : this.socket((role === "client" ? "accept:" : "client:") + id);
    if (!other) {
      ws.close(1008, "offline");
      return;
    }
    const host = this.socket("host");
    if (!host) return ws.close(1001, "offline");
    const credit = host.deserializeAttachment();
    const day = today();
    const forward = () => {
      credit.left--;
      host.serializeAttachment(credit);
      other.send(heartbeat ? "pong" : bytes);
    };
    const stop = () => {
      ws.close(1013, "relay budget unavailable");
      if (!heartbeat) other.close(1013, "relay budget unavailable");
    };
    if (credit.day === day && credit.left > 0) {
      try {
        forward();
      } catch {
        stop();
      }
      return;
    }
    // Pause the room during a refill so racing frames cannot overspend or
    // overtake each other. The host attachment survives WebSocket hibernation.
    return this.ctx.blockConcurrencyWhile(async () => {
      try {
        if (!this.#spend("blocks")) return stop();
        const gate = await this.env.ROOMS.getByName(POOL).fetch(
          "https://budget.invalid/blocks",
          { signal: AbortSignal.timeout(GATE_TIMEOUT) },
        );
        if (!gate.ok || day !== today()) return stop();
        credit.day = day;
        credit.left = BLOCK;
        forward();
      } catch {
        stop();
      }
    });
  }
  webSocketClose(ws) {
    const { role, id } = ws.deserializeAttachment();
    if (role === "host") {
      if (!this.socket("host"))
        for (const peer of this.ctx.getWebSockets()) {
          if (peer.readyState === 1) peer.close(1001, "offline");
        }
    } else {
      this.socket((role === "client" ? "accept:" : "client:") + id)?.close(
        1000,
        "closed",
      );
    }
  }
  webSocketError(ws) {
    this.webSocketClose(ws);
  }
}
