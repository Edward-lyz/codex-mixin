import { DurableObject } from "cloudflare:workers";

// Keep the released v1 path. A SHA-256 pin occupies 43 unpadded
// Base64URL characters. Only accept carries a canonical lowercase UUID.
const endpoint =
  /^\/_mixin\/(host|client|accept)\/([A-Za-z0-9_-]{43})(?:\/([a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12}))?$/;
const MAX_CLIENTS = 16; // Bound pending and paired tunnels together, per pin.
const MAX_FRAME = 1_048_576; // 1 MiB permits bulk transfers and legacy 64 KiB frames.
const DAY = 86_400_000; // UTC days in JS milliseconds.
const SECOND = 1_000; // Retry-After uses whole seconds.
const today = () => Math.floor(Date.now() / DAY);

// Free pilot: 16 x 5,000 DO requests + 5,000 shared = 85,000/day.
// Keep 15,000 requests for refusals, platform overhead and other applications.
const SHARD_COUNT = 16;
const REBALANCER = "relay-rebalance-v1"; // Separate from shard names and legacy pins.
const OPEN_CREDITS = 20; // One DO request costs as much as 20 inbound messages.
const CLIENT_OPEN_CREDITS = 2 * OPEN_CREDITS; // Prepay the matching accept once.
const SHARD_MAX_WRITES = 4_500; // 16 shards use <=72,000 rows, leaving 28,000 for other DOs.
const REBALANCE_MAX_WRITES = 2_000; // Cap tiny-chunk overrides, leaving 26,000 rows for legacy/other DOs.
const DEFAULTS = {
  SHARD_WRITES: SHARD_MAX_WRITES, // Includes the daily KV row and rollover deletes.
  SHARD_CREDITS: 100_000, // 5,000 DO requests per shard.
  REBALANCE_CREDITS: 100_000, // 5,000 DO requests shared by busy shards.
  REBALANCE_CHUNK_CREDITS: 10_000, // 500 requests, ten full grants per day.
  ROOM_SOFT_CREDITS: 800, // Protect 40 requests per light room under pressure.
  ROOM_HARD_CREDITS: 6_000, // At most 300 requests per certificate.
  SHARD_ELASTIC_RATIO: 0.85, // Leave the last 15% for light rooms.
};
const REBALANCE_RATIO = 0.9; // Ask only with 10% left, after throttling heavy rooms.
const RPC_TIMEOUT = 5_000; // Bound shard stalls below the DO concurrency gate timeout.
const REBALANCE_BACKOFF_MS = 5_000; // Wait one RPC timeout before probing a failed pool.
const REBALANCE_MAX_BACKOFF_MS = 60_000; // Cap the recovery delay at one minute.
const REBALANCE_MAX_FAILS = 16; // Limit failed RPCs to 320 credits per shard per UTC day.
const SHARD_FLUSH_STEP = 1_000; // One KV checkpoint per 50 DO request equivalents.
const ROOM_FLUSH_STEP = 500; // 25 request equivalents between room checkpoints.
const SQL_AND_KV = 2; // One WITHOUT ROWID room and one shard KV checkpoint.
const GRANT_WRITES = 2; // Persist the debit before RPC and the result afterwards.

function shardIndex(pin) {
  // FNV-1a 32-bit offset basis and prime. Pins are ASCII, one byte per character.
  let hash = 0x811c9dc5;
  for (let i = 0; i < pin.length; i++)
    hash = Math.imul(hash ^ pin.charCodeAt(i), 0x01000193);
  return (hash >>> 0) % SHARD_COUNT;
}
const shardName = (index) => "shard-" + String(index).padStart(2, "0"); // Stable 00..15 IDs.

// Denials are isolate-local. Eviction can cause an extra lookup, never a grant.
const OFFLINE_CACHE_MAX = 2_000; // Bound memory even under a flood of random pins.
const OFFLINE_TTL_MS = 5_000; // Short retry window for a host on another isolate.
const offline = new Map();
const closedShard = new Map();
const reject = (status, headers = {}) =>
  new Response(null, { status, headers: { "Cache-Control": "no-store", ...headers } });
const unavailable = () => reject(503, { "Retry-After": String(OFFLINE_TTL_MS / SECOND) });
const exhausted = (shard = false) =>
  reject(429, {
    "Retry-After": String(Math.ceil((DAY - (Date.now() % DAY)) / SECOND)),
    ...(shard ? { "X-Relay-Scope": "shard" } : {}),
  });

export default {
  async fetch(req, env) {
    const url = new URL(req.url);
    if (req.method !== "GET" || req.url.includes("?")) return reject(404);
    if (url.pathname === "/_mixin/health") return reject(204);
    if (url.pathname === "/_mixin/version")
      return Response.json(
        {
          source: "https://github.com/Edward-lyz/codex-mixin/tree/main/cloudflare/relay",
          license: "MIT",
          sha256: env.SOURCE_SHA256,
        },
        { headers: { "Cache-Control": "no-store" } },
      );
    const match = endpoint.exec(url.pathname);
    if (
      !match ||
      req.headers.get("Upgrade")?.toLowerCase() !== "websocket" ||
      req.headers.has("Origin") ||
      req.headers.has("Authorization") ||
      (match[1] === "accept") !== Boolean(match[3])
    )
      return reject(404);

    const [, role, pin] = match;
    const index = shardIndex(pin);
    const day = today();
    if (role === "host") offline.delete(pin);
    if (closedShard.get(index) === day) return exhausted();
    if (role === "client" && offline.has(pin)) {
      const until = offline.get(pin);
      offline.delete(pin);
      if (until > Date.now()) {
        offline.set(pin, until); // Refresh LRU order without extending the TTL.
        return unavailable();
      }
    }
    // Forward the upgrade directly, stripping all caller-supplied metadata.
    let response;
    try {
      response = await env.ROOMS.getByName(shardName(index)).fetch(
        "https://shard.invalid" + url.pathname,
        { headers: { Upgrade: "websocket" } },
      );
    } catch {
      // Transport failures say nothing about the host. Do not cache them.
      return reject(503);
    }
    if (response.status === 429) {
      if (response.headers.get("X-Relay-Scope") === "shard")
        closedShard.set(index, day);
      return exhausted(); // Never expose the internal scope header.
    }
    // Grant cooldowns also carry Retry-After. Cache only confirmed offline pins.
    if (response.status === 503 && response.headers.get("X-Relay-Scope") === "offline") {
      if (role === "client") {
        offline.delete(pin);
        if (offline.size >= OFFLINE_CACHE_MAX)
          offline.delete(offline.keys().next().value);
        offline.set(pin, Date.now() + OFFLINE_TTL_MS);
      }
      return unavailable();
    }
    if (role === "host" && response.status === 101) offline.delete(pin);
    return response;
  },
};

export class Relay extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    this.rebalancer = ctx.id.equals(env.ROOMS.idFromName(REBALANCER));
    this.shardVer = 0;
    this.limits = {};
    for (const [key, ceiling] of Object.entries(DEFAULTS)) {
      const value = Number(env[key] ?? ceiling);
      const valid = Number.isFinite(value) && value >= 0;
      const bounded = valid ? Math.min(value, ceiling) : 0;
      this.limits[key] = key === "SHARD_ELASTIC_RATIO" ? bounded : Math.floor(bounded);
    }
    // Protocol Ping is free. Application-level text ping still reaches the meter.
    ctx.setWebSocketAutoResponse();
  }

  socket(tag) {
    return this.ctx.getWebSockets(tag).find((ws) => ws.readyState === WebSocket.OPEN);
  }

  // Drain only timers scheduled by pre-sharding per-pin objects. Shard and
  // rebalancer ledgers never have the legacy opens/blocks schema.
  async alarm() {
    const row = this.ctx.storage.kv.get("daily");
    if (!this.rebalancer && row?.opens !== undefined && row.day < today())
      await this.ctx.storage.deleteAll();
  }

  #grant(req) {
    const [, date, key, number] = new URL(req.url).pathname.split("/");
    const day = today();
    const seq = Number(number);
    if (Number(date) !== day || !/^shard-(0\d|1[0-5])$/.test(key) ||
        !Number.isSafeInteger(seq) || seq < 1)
      return reject(400);
    const kv = this.ctx.storage.kv;
    let pool = kv.get("daily");
    if (!pool || pool.day < day) pool = { day, used: 0, writes: 0, seqs: {} };
    if (pool.day !== day) return exhausted();
    // Bounded by the daily reserve. Remember even old sequence numbers so a
    // lost response cannot debit the pool twice after a later shard checkpoint.
    const grants = (pool.seqs[key] ??= []);
    if (seq <= grants.length) return Response.json(grants[seq - 1]);
    if (seq !== grants.length + 1) return reject(409);
    const grant = Math.min(
      this.limits.REBALANCE_CHUNK_CREDITS,
      this.limits.REBALANCE_CREDITS - pool.used,
    );
    if (grant <= 0 || pool.writes >= REBALANCE_MAX_WRITES) return exhausted();
    grants.push(grant);
    pool.used += grant;
    pool.writes++;
    kv.put("daily", pool);
    return Response.json(grant);
  }

  #checkpoint(reserved = this.daily.used) {
    // SQLite holds the upper bound, memory the exact debit. A crash may waste
    // the remainder of one batch but never restores credits already forwarded.
    this.daily.writes++;
    this.ctx.storage.kv.put("daily", { ...this.daily, used: reserved });
    this.reserved = reserved;
  }

  #stampShard(preferredHost, room) {
    // Hibernation preserves attachments. Piggyback on the room update so a
    // normal frame still serializes only once and never scans the shard.
    const host = preferredHost?.readyState === WebSocket.OPEN ? preferredHost : this.socket("host");
    if (!host) return;
    const ledger = this.daily;
    const att = host === preferredHost && room ? room : host.deserializeAttachment();
    host.serializeAttachment({
      ...att, shardDay: ledger.day, shardVer: ++this.shardVer,
      shardUsed: ledger.used, shardWrites: ledger.writes,
    });
  }

  #ledger(closing) {
    const day = today();
    if (this.daily?.day === day) return this.daily;
    const { sql, kv } = this.ctx.storage;
    if (!this.daily) {
      // Store the composite primary key directly in the table B-tree, so one
      // upsert or delete touches one row without maintaining a second index.
      sql.exec(`CREATE TABLE IF NOT EXISTS room_usage (
        day INTEGER NOT NULL, pin TEXT NOT NULL, used INTEGER NOT NULL,
        epoch INTEGER NOT NULL, PRIMARY KEY (day, pin)) WITHOUT ROWID`);
      this.daily = kv.get("daily");
    }
    if (!this.daily || this.daily.day < day) {
      this.daily = {
        day, used: 0, cap: this.limits.SHARD_CREDITS, seq: 0, exhausted: false,
        base: this.limits.SHARD_CREDITS, writes: 0, pending: {},
        rebalanceFails: 0, dailyFails: 0, retryAfter: 0,
      };
      // A lower override may leave more old rows than today's write limit.
      // Delete only what fits alongside the reset checkpoint. Retry next day.
      if (this.limits.SHARD_WRITES) {
        this.ctx.storage.transactionSync(() => {
          this.daily.writes = sql.exec(
            `DELETE FROM room_usage WHERE (day, pin) IN (
               SELECT day, pin FROM room_usage WHERE day < ? LIMIT ?
             ) RETURNING 1`,
            day, this.limits.SHARD_WRITES - 1,
          ).toArray().length;
          this.#checkpoint();
        });
        this.#stampShard();
      }
    } else if (this.daily.day === day) {
      const ledger = this.daily;
      // A same-day deploy can restore a checkpoint predating grant backoff.
      ledger.rebalanceFails ??= 0;
      ledger.dailyFails ??= 0;
      ledger.retryAfter ??= 0;
      // A redeploy with lower limits may only shrink the existing allowance.
      const borrowed = Math.min(ledger.cap - ledger.base, this.limits.REBALANCE_CREDITS);
      ledger.base = Math.min(ledger.base, this.limits.SHARD_CREDITS);
      ledger.cap = ledger.base + borrowed;
      this.reserved = ledger.used;
      let active = 0;
      // A close can itself wake the object. Its latest stamp is still valid
      // even when the closing socket is no longer in the open host list.
      let best = closing?.shardDay === day && typeof closing.shardUsed === "number"
        ? closing : null;
      for (const host of this.ctx.getWebSockets("host")) {
        if (host.readyState !== WebSocket.OPEN) continue;
        const room = host.deserializeAttachment();
        if (room.day === day) active += room.used;
        if (room.shardDay === day && typeof room.shardUsed === "number" &&
            (!best || room.shardVer > best.shardVer)) best = room;
      }
      // Keep SQLite's upper bound for the next batch. Without a surviving
      // stamp (process crash), the entire reservation stays charged.
      if (best) {
        this.shardVer = best.shardVer;
        ledger.used = Math.max(best.shardUsed, active);
        this.reserved = Math.max(this.reserved, ledger.used);
        ledger.writes = Math.max(ledger.writes, best.shardWrites ?? 0);
      }
    }
    return this.daily;
  }

  #canRebalance() {
    const ledger = this.daily;
    return !ledger.exhausted && ledger.cap > 0 &&
      this.limits.REBALANCE_CREDITS > 0 && this.limits.REBALANCE_CHUNK_CREDITS > 0;
  }

  #rebalance(pin, retry) {
    const ledger = this.daily;
    // An over-cap request can skip the credit threshold, never the cooldown
    // or the daily failure limit. Recheck it locally without another debit.
    if (ledger.dailyFails >= REBALANCE_MAX_FAILS || Date.now() < ledger.retryAfter)
      return retry?.();
    if (!retry && (ledger.used < ledger.cap * REBALANCE_RATIO ||
        ledger.used < (ledger.retryAt ?? 0) || !this.#canRebalance()))
      return;
    // A lone remaining write cannot cover a grant attempt. Recheck the
    // request locally without declaring the entire shard permanently closed.
    if (ledger.writes + GRANT_WRITES > this.limits.SHARD_WRITES) return retry?.();
    return this.ctx.blockConcurrencyWhile(async () => {
      // One DO request per attempt. Keep seq unchanged until the grant and
      // raised cap commit together, allowing safe replay after a lost reply.
      ledger.used += OPEN_CREDITS;
      // Reserve a failure slot with the debit so a crash during the RPC
      // cannot bypass the daily ceiling. A definitive reply releases the slot.
      ledger.dailyFails++;
      ledger.rebalanceFails++;
      const delay = Math.min(REBALANCE_MAX_BACKOFF_MS,
        REBALANCE_BACKOFF_MS * 2 ** (ledger.rebalanceFails - 1));
      ledger.retryAfter = Date.now() + delay;
      this.#checkpoint();
      this.#stampShard();
      try {
        const key = shardName(shardIndex(pin));
        const response = await this.env.ROOMS.getByName(REBALANCER).fetch(
          `https://budget.invalid/${ledger.day}/${key}/${ledger.seq + 1}`,
          { signal: AbortSignal.timeout(RPC_TIMEOUT) },
        );
        if (response.status === 429) ledger.exhausted = true;
        else if (response.ok) {
          const grant = await response.json();
          if (!Number.isSafeInteger(grant) || grant <= 0 ||
              grant > this.limits.REBALANCE_CHUNK_CREDITS) throw new Error("grant");
          ledger.cap += grant;
          ledger.seq++;
          delete ledger.retryAt;
        } else throw new Error("rebalance");
        ledger.dailyFails--;
        ledger.rebalanceFails = 0;
        ledger.retryAfter = 0;
      } catch {
        // Keep spending the old allowance. Wait a batch before retrying to
        // prevent a transient failure from turning into an RPC per frame.
        ledger.retryAt = Math.min(ledger.cap, ledger.used + SHARD_FLUSH_STEP);
        ledger.retryAfter = Date.now() + delay;
      }
      this.#checkpoint();
      this.#stampShard();
      // Finish the interrupted operation before releasing the gate. A second
      // frame cannot overtake it and each event issues at most one grant RPC.
      if (retry) return retry();
    });
  }

  #persist(room, reserved) {
    // Commit each room and the KV write count together. If a close cannot fit,
    // its existing KV reservation remains charged even after a process crash.
    this.ctx.storage.transactionSync(() => {
      this.ctx.storage.sql.exec(
        `INSERT INTO room_usage(day, pin, used, epoch) VALUES (?, ?, ?, ?)
         ON CONFLICT(day, pin) DO UPDATE SET used = excluded.used,
           epoch = excluded.epoch WHERE excluded.epoch >= room_usage.epoch`,
        room.day, room.pin, room.used, room.epoch,
      );
      room.persisted = room.used;
      this.daily.writes++;
      this.#checkpoint(reserved);
    });
  }

  #spend(room, cost) {
    const ledger = this.daily;
    if (ledger.writes >= this.limits.SHARD_WRITES) return exhausted(true);
    if (ledger.day !== today()) return reject(503);
    if (ledger.used + cost > ledger.cap) {
      // Only terminal exhaustion may populate the Worker's daily deny cache.
      if (this.#canRebalance()) {
        const remaining = ledger.dailyFails >= REBALANCE_MAX_FAILS
          ? REBALANCE_MAX_BACKOFF_MS : ledger.retryAfter - Date.now();
        return remaining > 0
          ? reject(503, { "Retry-After": String(Math.ceil(remaining / SECOND)) })
          : reject(503);
      }
      return exhausted(ledger.used >= ledger.cap);
    }
    let reserveRoom = false;
    let flushRoom = false;
    if (room) {
      const hard = this.limits.ROOM_HARD_CREDITS;
      const limit = ledger.used < ledger.cap * this.limits.SHARD_ELASTIC_RATIO
        ? hard : Math.min(this.limits.ROOM_SOFT_CREDITS, hard);
      if (room.used + cost > limit) return exhausted();
      room.used += cost;
      flushRoom = room.used - room.persisted >= ROOM_FLUSH_STEP;
      if (flushRoom && ledger.writes + SQL_AND_KV > this.limits.SHARD_WRITES)
        return exhausted(); // One write remains available for a smaller operation.
      // New hosts do not create SQL rows. Keep the epoch and the upper bound
      // in the shard checkpoint until settlement or the next 500-credit batch.
      const pending = ledger.pending[room.pin];
      reserveRoom = !pending || pending[0] !== room.epoch || flushRoom;
      if (reserveRoom) {
        const base = flushRoom ? room.used : room.persisted;
        ledger.pending[room.pin] = [room.epoch, Math.min(hard, base + ROOM_FLUSH_STEP)];
      }
    }
    ledger.used += cost;
    // Room traffic has a live or incoming host. An offline lookup can batch
    // only when a different host can carry its exact debit through sleep.
    const otherHost = !room && this.socket("host");
    let reserved = this.reserved;
    if (!room && !otherHost) reserved = ledger.used;
    else if (ledger.used > reserved)
      reserved = Math.min(ledger.cap, reserved + SHARD_FLUSH_STEP);
    if (flushRoom) this.#persist(room, reserved);
    else if (reserveRoom || reserved !== this.reserved) this.#checkpoint(reserved);
    if (otherHost) this.#stampShard(otherHost);
  }

  fetch(req) {
    if (this.rebalancer) return this.#grant(req);
    const match = endpoint.exec(new URL(req.url).pathname);
    if (!match) return reject(404);
    return this.#upgrade(match);
  }

  #upgrade(match, retried = false) {
    const [, role, pin, nonce] = match;
    const ledger = this.#ledger();
    if (ledger.writes >= this.limits.SHARD_WRITES) return exhausted(true);
    const host = this.socket("h:" + pin);
    // The pin is public. A second registration must never evict a live host.
    if (role === "host" && host) return reject(409);
    // A live host redeems an already prepaid accept ticket. Offline lookups
    // cost one request regardless of role, with no second reservation.
    const cost = !host || role === "host" ? OPEN_CREDITS :
      role === "client" ? CLIENT_OPEN_CREDITS : 0;
    if (!retried && cost && ledger.used + cost > ledger.cap && this.#canRebalance())
      return this.#rebalance(pin, () => this.#upgrade(match, true));
    if (role !== "host" && !host) {
      const denial = this.#spend(null, cost);
      if (denial) return denial;
      const offlineResponse = reject(503, { "X-Relay-Scope": "offline" });
      if (retried) return offlineResponse;
      return this.#rebalance(pin)?.then(() => offlineResponse) ?? offlineResponse;
    }
    let room;
    if (role === "host") {
      const [row] = this.ctx.storage.sql.exec(
        "SELECT used, epoch FROM room_usage WHERE day = ? AND pin = ?", ledger.day, pin,
      ).toArray();
      // Pending reservations survive a crash, including registrations that
      // never reached their first SQL batch. A UTC day's milliseconds exceed
      // the maximum possible daily registrations, separating epoch ranges.
      const [epoch = 0, reserved = 0] = ledger.pending[pin] ?? [];
      const used = Math.max(row?.used ?? 0, reserved);
      room = {
        role, pin, day: ledger.day, used, persisted: used,
        epoch: Math.max(ledger.day * DAY, row?.epoch ?? 0, epoch) + 1,
      };
    } else {
      room = host.deserializeAttachment();
      if (room.day < ledger.day)
        Object.assign(room, { day: ledger.day, used: 0, persisted: 0 });
    }
    if (role === "client" && this.ctx.getWebSockets("c:" + pin).filter(
      (ws) => ws.readyState === WebSocket.OPEN &&
        ws.deserializeAttachment().epoch === room.epoch,
    ).length >= MAX_CLIENTS) return exhausted();

    if (role === "accept") {
      const client = this.socket("cn:" + pin + ":" + nonce);
      const ticket = client?.deserializeAttachment();
      if (!ticket?.pending || ticket.epoch !== room.epoch ||
          this.socket("an:" + pin + ":" + nonce)) return reject(404);
      // A valid same-day ticket was paid for by the client open.
      if (ticket.day !== today()) {
        client.close(1013, "retry after reset");
        return reject(503);
      }
      client.serializeAttachment({ ...ticket, pending: false });
    } else {
      const denied = this.#spend(room, cost);
      if (denied) return denied;
      if (host) this.#stampShard(host, room);
    }

    const id = role === "client" ? crypto.randomUUID() : nonce;
    const [socket, peer] = Object.values(new WebSocketPair());
    if (role === "host") {
      this.ctx.acceptWebSocket(peer, ["host", "h:" + pin]);
      this.#stampShard(peer, room);
      peer.send("ready");
    } else {
      const prefix = role === "client" ? "c" : "a";
      this.ctx.acceptWebSocket(peer, [prefix + ":" + pin, prefix + "n:" + pin + ":" + id]);
      peer.serializeAttachment({
        role, pin, id, epoch: room.epoch, pending: role === "client", day: ledger.day,
      });
      if (role === "client") host.send(id);
    }
    const response = new Response(null, { status: 101, webSocket: socket });
    if (retried || role === "accept") return response;
    return this.#rebalance(pin)?.then(() => response) ?? response;
  }

  webSocketMessage(ws, bytes, retried = false) {
    const ticket = ws.deserializeAttachment();
    const { role, pin, id, epoch } = ticket;
    const host = this.socket("h:" + pin);
    const room = host?.deserializeAttachment();
    if (!host || room.epoch !== epoch) return ws.close(1001, "offline");
    const heartbeat = role === "host" && bytes === "ping";
    const other = role === "host" ? ws :
      this.socket((role === "client" ? "an:" : "cn:") + pin + ":" + id);
    const ledger = this.#ledger();
    if (!retried && ledger.used + 1 > ledger.cap && this.#canRebalance())
      return this.#rebalance(pin, () => this.webSocketMessage(ws, bytes, true));
    if (room.day < ledger.day)
      Object.assign(room, { day: ledger.day, used: 0, persisted: 0 });

    // Meter inbound application messages before forwarding, including legacy
    // heartbeats. No await, timer, SQL read or concurrency gate on normal frames.
    if (this.#spend(room, 1)) {
      ws.close(1013, "relay budget unavailable");
      if (other && other !== ws && other.deserializeAttachment().epoch === epoch)
        other.close(1013, "relay budget unavailable");
      return;
    }
    this.#stampShard(host, room);
    if (!heartbeat && (role === "host" || !(bytes instanceof ArrayBuffer) ||
        bytes.byteLength > MAX_FRAME)) ws.close(1008, "invalid frame");
    else if (!other || other.deserializeAttachment().epoch !== epoch)
      ws.close(1008, "offline");
    else {
      try {
        other.send(heartbeat ? "pong" : bytes);
      } catch {
        ws.close(1013, "relay unavailable");
        if (other !== ws) other.close(1013, "relay unavailable");
      }
    }
    if (!retried) return this.#rebalance(pin);
  }

  webSocketClose(ws, code, reason) {
    const ticket = ws.deserializeAttachment();
    const { role, pin, id, epoch } = ticket;
    // Hibernating sockets need a close reply even for legacy attachments.
    // Use normal closure for missing or reserved codes such as 1005.
    try {
      const status = code === 1000 || (code >= 3000 && code <= 4999) ? code : 1000;
      ws.close(status, typeof reason === "string" ? reason : "");
    } catch {
      // An errored or already closed socket still needs ledger and peer cleanup.
    }
    // Legacy per-pin DO attachments lack these tags. They do not own any
    // sharded sockets or ledger entries after a rolling upgrade.
    if (!pin) return;
    if (role === "host") {
      const ledger = this.#ledger(ticket);
      if (ticket.day === ledger.day && ledger.pending[pin]?.[0] === epoch) {
        const dirty = ticket.used > ticket.persisted;
        if (ledger.writes + (dirty ? SQL_AND_KV : 1) <= this.limits.SHARD_WRITES) {
          delete ledger.pending[pin];
          if (dirty) this.#persist(ticket, ledger.used);
          else this.#checkpoint();
        }
      }
      const otherHost = this.ctx.getWebSockets("host").find(
        (host) => host !== ws && host.readyState === WebSocket.OPEN,
      );
      if (otherHost) this.#stampShard(otherHost);
      // Normal room settlement above already saved the exact debit.
      else if (this.reserved > ledger.used && ledger.writes < this.limits.SHARD_WRITES)
        this.#checkpoint();
      for (const tag of ["c:" + pin, "a:" + pin])
        for (const peer of this.ctx.getWebSockets(tag)) {
          if (peer.readyState !== WebSocket.OPEN || peer.deserializeAttachment().epoch !== epoch)
            continue;
          try {
            peer.close(1001, "offline");
          } catch {
            // A concurrent disconnect must not strand the remaining peers.
          }
        }
    } else {
      const other = this.socket((role === "client" ? "an:" : "cn:") + pin + ":" + id);
      if (other?.deserializeAttachment().epoch === epoch) {
        try {
          other.close(1000, "closed");
        } catch {
          // The paired socket may already be closing.
        }
      }
    }
  }
  webSocketError(ws) {
    this.webSocketClose(ws);
  }
}
