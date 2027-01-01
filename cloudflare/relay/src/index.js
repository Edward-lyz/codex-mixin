import { DurableObject } from "cloudflare:workers";

// The gateway's v2 binary wire format. Pins are unpadded SHA-256 base64url
// (43 characters). Only the retired accept path used a 36-character UUID.
const PROTOCOL = 2;
const legacy = /^\/_mixin\/(?:(?:host|client)\/[A-Za-z0-9_-]{43}|accept\/[A-Za-z0-9_-]{43}\/[a-f0-9]{8}-(?:[a-f0-9]{4}-){3}[a-f0-9]{12})$/;
const endpoint = /^\/_mixin\/v2\/(host|client)\/([A-Za-z0-9_-]{43})$/;
const DATA = 0x00, OPEN = 0x01, CLOSE = 0x02, READY = 0x03, BATCH_DATA = 0x10;
const HEADER = 3; // opcode + big-endian u16 slot
const BATCH_HEADER = 6; // u16 slot + u32 length, after the shared opcode
const CLOSE_LENGTH = 0xffffffff; // Reserved u32 length cannot be a payload.
const MAX_SLOT = 0xffff; // Slot zero is reserved for control.
const MAX_FRAME_BYTES = 1_048_576; // 1 MiB bounds inbound allocation on either leg.
const MAX_BATCH = 64; // Bound synchronous fan-out per paid message.
const MAX_CLIENTS_PER_ROOM = 16; // Bound concurrent sockets per public pin.

// 85,000 DO request equivalents leave headroom for denials and other apps.
// One inbound message costs one credit, one DO call costs twenty.
const REQUEST = 20;
const SHARDS = 16; // Spread 1,000 pilot rooms over independent SQLite writers.
const SHARD_MAX_WRITES = 4_500; // 72,000/day leaves 28,000 for reserve and platform writes.
const WRITE_BATCH = 16; // Amortize KV accounting with at most 16 lost writes per eviction.
const REBALANCE_MAX_WRITES = 2_000; // Keep the v1 reserve's independent daily write ceiling.
const REBALANCE_MAX_FAILS = 16; // Bound uncredited RPCs to 256/day across all shards.
const REBALANCE_BACKOFF_MS = 5_000; // Start at the RPC timeout.
const REBALANCE_MAX_BACKOFF_MS = 60_000; // Allow a recovery probe within a minute.
const POOL = "relay-rebalance-v1"; // Separate ledger in the existing ROOMS binding.
const LIMITS = {
  SHARD_CREDITS: 100_000, // 16 equal shares plus one reserve = 1,700,000.
  SHARD_WRITES: SHARD_MAX_WRITES,
  REBALANCE_CREDITS: 100_000,
  REBALANCE_CHUNK_CREDITS: 10_000, // Amortize RPCs over a tenth of a base share.
  ROOM_SOFT_CREDITS: 800, // Protect the starts of rooms' daily usage under pressure.
};
const MAX_SHARD_CREDITS = LIMITS.SHARD_CREDITS + LIMITS.REBALANCE_CREDITS;
const FAIR_SHARE_WINDOW = 0.15; // Phase in protection over the final 15% of capacity.
const NEW_ROOM_CREDITS = 2 * REQUEST; // Leave space for a publisher and its first receiver.
// The frame that trips fairness and the first host reconnect are both billed.
// Keep their cost outside the new pair's budget, even on small shards.
const FAIR_RETRY_CREDITS = 1 + REQUEST;
const REFILL_AT = 0.90; // Ask for more with a chunk's worth of headroom left.
const SHARD_FLUSH = 1_000, ROOM_FLUSH = 500; // Batch writes, with finer per-room accounting.
const DAY = 86_400_000; // Unix milliseconds in a UTC budget day.
// Each registration costs one DO request. Even with the entire shared
// reserve in one shard, adjacent UTC days have disjoint READY ranges.
const EPOCHS_PER_DAY = Math.floor(MAX_SHARD_CREDITS / REQUEST);
const MAX_READY_EPOCH = 0xffff_ffff; // READY carries an unsigned 32-bit epoch.
const SECOND = 1_000; // Retry-After uses seconds.
const today = () => Math.floor(Date.now() / DAY);
const RPC_TIMEOUT = 5_000; // Bound the rare critical section below the DO reset timeout.
const OFFLINE_CACHE_MAX = 2_000; // Bound isolate memory to twice the pilot population.
const OFFLINE_TTL_MS = 5_000; // Coalesce reconnect storms with at most 5s stale denial.
// A v2 publisher closes a silent OPEN after its 15s TLS handshake timeout.
// Allow four such intervals for scheduling and network stalls. Only a second
// registration can trigger a probe, and only a later one can retire the host.
const PROBE_GRACE_MS = 60_000;
const offline = new Map();
const closedShard = new Array(SHARDS);
const noStore = { "Cache-Control": "no-store" };
const reject = (status, headers) =>
  new Response(null, { status, headers: { ...noStore, ...headers } });
const unavailable = (delay = OFFLINE_TTL_MS) =>
  reject(503, { "Retry-After": String(Math.ceil(delay / SECOND)) });
const exhausted = (shard = false) => reject(429, {
  "Retry-After": String(Math.ceil((DAY - Date.now() % DAY) / SECOND)),
  ...(shard && { "X-Relay-Scope": "shard" }),
});

function shardIndex(pin) {
  // FNV-1a's standard 32-bit offset basis and prime. Pins are ASCII.
  let hash = 0x811c9dc5;
  for (const c of pin) hash = Math.imul(hash ^ c.charCodeAt(0), 0x01000193);
  return (hash >>> 0) % SHARDS;
}
// Fixed two-digit object names keep shard-00 through shard-15 stable.
const shardName = (index) => "shard-" + String(index).padStart(2, "0");

export default {
  async fetch(req, env) {
    const url = new URL(req.url);
    if (url.pathname === "/_mixin/health") return reject(204);
    if (url.pathname === "/_mixin/version")
      return Response.json({
        source: "https://github.com/Edward-lyz/codex-mixin/tree/main/cloudflare/relay",
        license: "MIT",
        sha256: env.SOURCE_SHA256,
        protocol: PROTOCOL,
      }, { headers: noStore });
    if (legacy.test(url.pathname))
      return reject(426, { "X-Relay-Min-Protocol": String(PROTOCOL) });
    const match = endpoint.exec(url.pathname);
    if (
      !match || req.url.includes("?") || req.method !== "GET" ||
      req.headers.get("Upgrade")?.toLowerCase() !== "websocket" ||
      req.headers.has("Origin") || req.headers.has("Authorization")
    ) return reject(404);

    const [, role, pin] = match;
    const index = shardIndex(pin);
    const day = today();
    if (role === "host") offline.delete(pin);
    if (closedShard[index] === day) return exhausted();
    const until = offline.get(pin);
    if (until !== undefined) {
      offline.delete(pin);
      const remaining = until - Date.now();
      if (remaining > 0) {
        offline.set(pin, until); // Touch LRU order without extending the TTL.
        return unavailable(remaining);
      }
    }
    try {
      // Only forward validated routing metadata. The shard owns both WS legs.
      const result = await env.ROOMS.getByName(shardName(index)).fetch(
        "https://room.invalid" + url.pathname, { headers: { Upgrade: "websocket" } },
      );
      if (result.status === 429 && result.headers.get("X-Relay-Scope") === "shard") {
        closedShard[index] = day;
        return exhausted(); // Strip the internal denial scope.
      }
      if (result.status === 503 && result.headers.get("X-Relay-Scope") === "offline") {
        if (offline.size >= OFFLINE_CACHE_MAX) offline.delete(offline.keys().next().value);
        offline.set(pin, Date.now() + OFFLINE_TTL_MS);
        return unavailable(); // Only real offline probes are cacheable.
      }
      if (role === "host" && result.status === 101) offline.delete(pin);
      return result;
    } catch {
      return unavailable();
    }
  },
};

function slotFrame(opcode, slot, payload) {
  const bytes = new Uint8Array(HEADER + (payload?.byteLength ?? 0));
  bytes[0] = opcode;
  new DataView(bytes.buffer).setUint16(1, slot);
  if (payload) bytes.set(new Uint8Array(payload), HEADER);
  return bytes;
}

export class Relay extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    // Only protocol Ping/Pong is automatic. No application text heartbeats.
    ctx.setWebSocketAutoResponse();
    this.pool = ctx.id.equals(env.ROOMS.idFromName(POOL));
    this.limits = {};
    for (const [key, ceiling] of Object.entries(LIMITS)) {
      const value = env[key] ?? ceiling;
      // Reject negative, fractional, non-decimal and unsafe values. Zero disables.
      this.limits[key] = /^\d+$/.test(value) && Number.isSafeInteger(Number(value))
        ? Math.min(ceiling, Number(value)) : 0;
    }
    this.kv = ctx.storage.kv;
    this.daily = this.kv.get("daily");
    if (this.pool || this.daily?.opens !== undefined) return;
    this.rooms = new Map();
    this.activeHosts = new Map();
    this.sql = ctx.storage.sql;
    this.sql.exec(`CREATE TABLE IF NOT EXISTS room_usage (
      day INTEGER, pin TEXT, used INTEGER, epoch INTEGER, PRIMARY KEY(day, pin)
    ) WITHOUT ROWID`); // One storage row per pin, no separate primary-key index.
    // Keep the durable upper bounds even when a hibernating host restores
    // exact counters. A process restart loses the sockets and charges both tails.
    this.shardVer = 0;
    this.checkpoint = this.daily?.used ?? 0;
    this.reservedWrites = this.daily?.writes ?? 0;
    if (this.daily) {
      // Keep one ledger format across deployments. Rolled-back v1 will
      // update cap and exhausted itself; a second copy would go stale.
      const shard = this.daily;
      const { base, cap, exhausted, pending, used, writes, seq } = shard;
      if (![base, cap, used, writes, seq, shard.dailyFails ?? 0,
        shard.rebalanceFails ?? 0, shard.retryAfter ?? 0]
        .every((n) => Number.isSafeInteger(n) && n >= 0) ||
        cap < base || base > LIMITS.SHARD_CREDITS || cap - base > LIMITS.REBALANCE_CREDITS ||
        typeof exhausted !== "boolean" || !pending || typeof pending !== "object" ||
        Array.isArray(pending)) {
        // Do not turn unknown counters into an unlimited cap or a fresh day.
        this.invalidLedger = true;
        return;
      }
      shard.base = Math.min(base, this.limits.SHARD_CREDITS);
      shard.cap = shard.base + Math.min(cap - base, this.limits.REBALANCE_CREDITS);
      shard.dailyFails ??= 0;
      shard.rebalanceFails ??= 0;
      shard.retryAfter ??= 0;
      let legacyHost = false;
      for (const host of ctx.getWebSockets("host")) {
        const state = host.deserializeAttachment();
        if (state?.slot === undefined) legacyHost = true;
        else {
          this.#restoreShard(state);
          if (!state.closed && host.readyState === WebSocket.OPEN)
            this.activeHosts.set(state.pin, state.epoch);
        }
      }
      if (legacyHost) {
        // Sharded v1 used the same host tags, but no u16 slot attachments.
        for (const ws of ctx.getWebSockets())
          if (ws.readyState === WebSocket.OPEN && ws.deserializeAttachment()?.slot === undefined)
            ws.close(1008, "upgrade required");
      }
    }
  }

  // Drain alarms already scheduled by legacy per-pin objects only.
  async alarm() {
    const row = this.kv.get("daily");
    if (!this.pool && row?.opens !== undefined && row.day < today())
      await this.ctx.storage.deleteAll();
  }

  #restoreShard(state) {
    // A peer close can wake the object with its newest host already CLOSING.
    if (!this.daily || state?.closed || state?.slot === undefined ||
        state.shardDay !== this.daily.day || !(state.shardVer > this.shardVer) ||
        !Number.isSafeInteger(state.shardUsed) || !Number.isSafeInteger(state.shardWrites)) return;
    this.shardVer = state.shardVer;
    this.daily.used = Math.min(this.checkpoint, state.shardUsed);
    this.daily.writes = Math.min(this.reservedWrites, state.shardWrites);
  }

  #stampShard(host, state = host.deserializeAttachment()) {
    const room = this.rooms.get(state.pin);
    if (room && room.epoch === state.epoch) {
      state.day = this.daily.day;
      state.used = room.used;
      state.checkpoint = room.checkpoint;
    }
    host.serializeAttachment({
      ...state, shardDay: this.daily.day, shardVer: ++this.shardVer,
      shardUsed: this.daily.used, shardWrites: this.daily.writes,
    });
  }

  #saveShard(checkpoint, settled = false) {
    const shard = this.daily;
    if (shard.writes >= this.limits.SHARD_WRITES) return false;
    shard.writes++; // The KV checkpoint itself writes a SQLite row.
    this.reservedWrites = settled ? shard.writes :
      Math.min(this.limits.SHARD_WRITES, shard.writes + WRITE_BATCH);
    this.kv.put("daily", { ...shard, used: checkpoint, writes: this.reservedWrites });
    this.checkpoint = checkpoint;
    return true;
  }

  #rollover() {
    const day = today();
    if (this.daily?.day === day) return !this.invalidLedger;
    if (this.daily !== undefined && (!Number.isSafeInteger(this.daily?.day) ||
        this.daily.day < 0 || this.daily.day > day)) return false;
    this.invalidLedger = false;
    if (this.pool) {
      this.daily = { day, used: 0, writes: 0, seqs: {} };
    } else {
      this.daily = {
        day, used: 0, base: this.limits.SHARD_CREDITS, cap: this.limits.SHARD_CREDITS,
        seq: 0, writes: 0, exhausted: false, pending: {},
        dailyFails: 0, rebalanceFails: 0, retryAfter: 0,
      };
      this.checkpoint = 0;
      this.shardVer = 0;
      this.reservedWrites = 0;
      this.rooms.clear();
      if (!this.limits.SHARD_WRITES) return true;
      // Reserve one write for the new ledger even if the operator lowered
      // the daily ceiling below the number of old room rows.
      this.ctx.storage.transactionSync(() => {
        this.daily.writes = this.sql.exec(`DELETE FROM room_usage WHERE (day, pin) IN
          (SELECT day, pin FROM room_usage WHERE day < ? LIMIT ?)`,
          day, this.limits.SHARD_WRITES - 1).rowsWritten;
        this.#saveShard(0);
      });
      const host = this.#socket("host");
      if (host) this.#stampShard(host);
    }
    return true;
  }

  #room(pin, closing) {
    let room = this.rooms.get(pin);
    if (!room) {
      const [row] = this.sql.exec(
        "SELECT used, epoch FROM room_usage WHERE day = ? AND pin = ?",
        this.daily.day, pin,
      );
      // A live host attachment survives both hibernation and UTC rollover.
      const host = this.#socket("h:" + pin)?.deserializeAttachment() ??
        (row?.epoch === closing?.epoch ? closing : undefined);
      // A crashed v1 host may have reserved its epoch only in KV. Keep
      // the same monotonic millisecond range in SQLite in both directions.
      const pending = this.daily.pending[pin];
      if (pending !== undefined && (!Array.isArray(pending) || pending.length !== 2 ||
          !pending.every((n) => Number.isSafeInteger(n) && n >= 0))) return null;
      const [reservedEpoch = 0, reserved = 0] = pending ?? [];
      const dayStart = this.daily.day * DAY;
      // A lower operator limit must not invalidate previously legal usage.
      if (reserved > MAX_SHARD_CREDITS ||
          (row && (!Number.isSafeInteger(row.used) || row.used < 0 ||
          row.used > MAX_SHARD_CREDITS ||
          !Number.isSafeInteger(row.epoch) || row.epoch < 0)) ||
          Math.max(row?.epoch ?? 0, reservedEpoch) > dayStart + EPOCHS_PER_DAY) return null;
      // SQL holds a reservation, so only a matching live epoch can recover
      // the smaller exact debit. A cold restart consumes the reservation.
      const live = host?.day === this.daily.day && host.epoch === row?.epoch &&
        typeof host.used === "number";
      const checkpoint = Math.max(row?.used ?? 0, reserved, live ? host.checkpoint ?? 0 : 0);
      const used = live ? host.used : checkpoint;
      const epoch = host?.epoch ?? Math.max(dayStart, row?.epoch ?? 0, reservedEpoch);
      room = { used, checkpoint, epoch };
      this.rooms.set(pin, room);
    }
    return room;
  }

  #flushRoom(pin, room, checkpoint = room.used) {
    if (this.daily.writes >= this.reservedWrites) this.#saveShard(this.checkpoint);
    if (this.daily.writes >= this.limits.SHARD_WRITES) return false;
    this.daily.writes++;
    this.sql.exec(`INSERT INTO room_usage VALUES (?, ?, ?, ?)
      ON CONFLICT(day, pin) DO UPDATE SET used = excluded.used, epoch = excluded.epoch`,
      this.daily.day, pin, checkpoint, room.epoch);
    delete this.daily.pending[pin];
    room.checkpoint = checkpoint;
    return true;
  }

  #grant(url) {
    const [, action, day, key, number] = url.pathname.split("/");
    const seq = Number(number);
    const ledger = this.daily;
    if (action !== "grant" || day !== String(ledger.day) ||
        !Number.isSafeInteger(seq) || seq < 1 ||
        !/^shard-(0\d|1[0-5])$/.test(key)) return reject(404);
    // Retain the sharded v1 sequence ledger so an in-flight grant can be
    // replayed after deployment. The write budget bounds its size.
    const grants = (ledger.seqs[key] ??= []);
    if (seq <= grants.length) return Response.json({ seq, credits: grants[seq - 1] });
    if (seq !== grants.length + 1) return reject(409);
    const credits = Math.min(this.limits.REBALANCE_CHUNK_CREDITS,
      this.limits.REBALANCE_CREDITS - ledger.used - REQUEST);
    if (credits <= 0 || ledger.writes >= REBALANCE_MAX_WRITES) return exhausted();
    ledger.used += credits + REQUEST;
    ledger.writes++;
    grants.push(credits);
    this.kv.put("daily", ledger);
    return Response.json({ seq, credits });
  }

  #rebalance(pin, retry) {
    const shard = this.daily;
    const key = shardName(shardIndex(pin));
    const seq = shard.seq + 1;
    // Reserve a failure slot before the RPC so eviction cannot bypass the
    // daily ceiling. Only a definitive reply releases this reservation.
    shard.dailyFails++;
    shard.rebalanceFails++;
    const delay = Math.min(REBALANCE_MAX_BACKOFF_MS,
      REBALANCE_BACKOFF_MS * 2 ** (shard.rebalanceFails - 1));
    shard.retryAfter = Date.now() + delay;
    const host = this.#socket("host");
    this.#saveShard(shard.used, !host);
    if (host) this.#stampShard(host);
    return this.ctx.blockConcurrencyWhile(async () => {
      try {
        const result = await this.env.ROOMS.getByName(POOL).fetch(
          `https://budget.invalid/grant/${shard.day}/${key}/${seq}`,
          { signal: AbortSignal.timeout(RPC_TIMEOUT) },
        );
        if (result.status === 429) {
          shard.exhausted = true;
        } else {
          if (!result.ok) throw new Error("rebalance");
          const grant = await result.json();
          if (grant?.seq !== seq || !Number.isSafeInteger(grant.credits) ||
              grant.credits <= 0 || grant.credits > this.limits.REBALANCE_CHUNK_CREDITS)
            throw new Error("grant");
          shard.cap += grant.credits;
          shard.seq = seq;
        }
        shard.dailyFails--;
        shard.rebalanceFails = 0;
        shard.retryAfter = 0;
      } catch {
        // Replay the same sequence after cooldown, even across hibernation.
        shard.retryAfter = Date.now() + delay;
      }
      const current = this.#socket("host");
      this.#saveShard(shard.used, !current);
      if (current) this.#stampShard(current);
      // Recheck this admission before releasing the input gate. At most one
      // RPC per event, even on transport errors or an undersized grant.
      return retry?.();
    });
  }

  #spend(pin, cost, room, host, retry, publisherState) {
    const shard = this.daily;
    if (shard.writes >= this.limits.SHARD_WRITES) return "shard";
    // Lowering the base to zero need not erase an existing grant. Match v1
    // on whether a shard with a positive residual cap can still refill.
    const canBorrow = !shard.exhausted && shard.cap > 0 &&
      this.limits.REBALANCE_CREDITS && this.limits.REBALANCE_CHUNK_CREDITS;
    const cooling = shard.dailyFails >= REBALANCE_MAX_FAILS ||
      (shard.retryAfter && Date.now() < shard.retryAfter);
    // Each refill must be able to persist both the request and its answer.
    const refillWrites = 2;
    if (shard.used + cost > shard.cap) {
      if (!canBorrow || shard.writes + refillWrites > this.limits.SHARD_WRITES) return "shard";
      if (cooling || !retry) return "transient";
      return this.#rebalance(pin, retry);
    }
    const roomShare = this.limits.ROOM_SOFT_CREDITS;
    let fairnessDenied = false;
    if (room && roomShare && room.used + cost > roomShare) {
      const remaining = shard.cap - shard.used - cost;
      const window = shard.cap * FAIR_SHARE_WINDOW;
      const pair = Math.min(roomShare, NEW_ROOM_CREDITS);
      const floor = pair + FAIR_RETRY_CREDITS;
      if (remaining < Math.max(window, floor)) {
        const competitors = this.activeHosts.size - Number(this.activeHosts.has(pin));
        const target = competitors * roomShare + pair;
        const reserve = Math.max(floor, target * (1 - remaining / window));
        fairnessDenied = remaining < reserve;
      }
      // A busy shard can need a grant before the normal refill watermark.
      if (fairnessDenied && retry && canBorrow && !cooling &&
          shard.writes + refillWrites <= this.limits.SHARD_WRITES)
        return this.#rebalance(pin, retry);
    }
    // Checkpoint *ahead* so eviction cannot refund a partial batch. On a
    // normal host close the exact room usage replaces its reservation.
    shard.used += cost;
    const admitted = room && roomShare && !fairnessDenied;
    // Offline probes and refused opens still cost shard credits. Without a
    // host there is no attachment to carry a partially consumed reservation.
    if (!admitted) host ??= this.#socket("host");
    if (!host && !admitted) this.#saveShard(shard.used, true);
    else if (shard.used > this.checkpoint) {
      this.#saveShard(Math.min(shard.cap, shard.used + SHARD_FLUSH - cost));
    }
    if (admitted) {
      // After a crash, a room can carry a larger reservation than the
      // separately checkpointed shard. Saturate the room debit for fairness;
      // admission still spends the full cost against the shard.
      room.used = Math.min(MAX_SHARD_CREDITS, room.used + cost);
      // Persist the new epoch with its first reservation, before READY.
      if (!host) room.epoch = Math.max(room.epoch, shard.day * DAY) + 1;
      if (!host || room.used > room.checkpoint) {
        const headroom = Math.min(ROOM_FLUSH - cost, shard.cap - shard.used);
        const reservation = Math.min(MAX_SHARD_CREDITS, room.used + headroom);
        if (!this.#flushRoom(pin, room, reservation)) {
          const survivor = host ?? this.#socket("host");
          if (survivor) this.#stampShard(survivor);
          return "shard";
        }
      }
    }
    if (host) this.#stampShard(host, publisherState);
    if (room && !admitted) return fairnessDenied ? "fairness" : "room";
    if (retry && canBorrow && !cooling && shard.used >= shard.cap * REFILL_AT &&
        shard.writes + refillWrites <= this.limits.SHARD_WRITES)
      this.ctx.waitUntil(this.#rebalance(pin));
  }

  #socket(tag, epoch) {
    return this.ctx.getWebSockets(tag).find((ws) => {
      if (ws.readyState !== WebSocket.OPEN) return false;
      const state = ws.deserializeAttachment();
      return !state.closed && (epoch === undefined || state.epoch === epoch);
    });
  }

  fetch(req) {
    const url = new URL(req.url);
    if (this.pool) {
      if (!this.#rollover()) return unavailable();
      return this.#grant(url);
    }
    const match = endpoint.exec(url.pathname);
    if (!match) return reject(404);
    const [, role, pin] = match;
    return this.#open(role, pin, true);
  }

  #open(role, pin, allowRetry) {
    if (!this.#rollover()) return unavailable();
    let host = this.#socket("h:" + pin);
    if (role === "host" && host) {
      const state = host.deserializeAttachment();
      const now = Date.now();
      if (state.probeAt !== undefined && now - state.probeAt >= PROBE_GRACE_MS) {
        this.#closeRoom(host, 1001, "publisher unresponsive");
        host = undefined;
      } else {
        // A protocol Ping is invisible to a hibernating object. Ask the
        // existing mux to open an empty slot only on an idle conflict.
        // A race at startup must not consume a slot or a message.
        if (state.probeAt === undefined && now - (state.lastSeen ?? now) >= PROBE_GRACE_MS) {
          do state.slot = state.slot % MAX_SLOT + 1;
          while (this.ctx.getWebSockets("cs:" + pin + ":" + state.slot)
            .some((ws) => ws.deserializeAttachment().epoch === state.epoch));
          state.probeAt = now;
          state.probeSlot = state.slot;
          host.serializeAttachment(state);
          host.send(slotFrame(OPEN, state.slot));
        } else if (state.lastSeen === undefined) {
          // Existing hibernated v2 attachments predate this check.
          state.lastSeen = now;
          host.serializeAttachment(state);
        }
        return reject(409, { "Retry-After": String(OFFLINE_TTL_MS / SECOND) });
      }
    }
    const room = host || role === "host" ? this.#room(pin) : undefined;
    if (room === null) return unavailable();
    let wireEpoch;
    if (role === "host") {
      const day = this.daily.day;
      const sequence = Math.max(0, room.epoch - day * DAY) + 1;
      wireEpoch = day * EPOCHS_PER_DAY + sequence;
      // Fail closed if a persisted sequence or the UTC day cannot fit READY.
      if (sequence > EPOCHS_PER_DAY || wireEpoch > MAX_READY_EPOCH) {
        this.rooms.delete(pin);
        return unavailable();
      }
    }
    const clients = host ? this.ctx.getWebSockets("c:" + pin)
      .filter((ws) => ws.readyState === WebSocket.OPEN &&
        ws.deserializeAttachment().epoch === room.epoch).length : 0;
    if (clients >= MAX_CLIENTS_PER_ROOM) return reject(429);
    const denial = this.#spend(pin, REQUEST, room, host,
      allowRetry && (() => this.#open(role, pin, false)));
    if (denial instanceof Promise) return denial;
    if (denial) {
      if (!host) this.rooms.delete(pin);
      if (denial === "fairness") return unavailable();
      if (denial === "transient") {
        const delay = this.daily.dailyFails >= REBALANCE_MAX_FAILS
          ? REBALANCE_MAX_BACKOFF_MS : this.daily.retryAfter - Date.now();
        return unavailable(delay > 0 ? delay : REBALANCE_BACKOFF_MS);
      }
      return exhausted(denial === "shard");
    }
    if (!room) return reject(503, { "X-Relay-Scope": "offline" });

    const [socket, peer] = Object.values(new WebSocketPair());
    if (role === "host") {
      this.ctx.acceptWebSocket(peer, ["host", "h:" + pin]);
      this.activeHosts.set(pin, room.epoch);
      this.#stampShard(peer, { role, pin, epoch: room.epoch, slot: 0, lastSeen: Date.now() });
      const ready = new Uint8Array(5); // READY opcode + big-endian u32 epoch.
      ready[0] = READY;
      new DataView(ready.buffer).setUint32(1, wireEpoch);
      peer.send(ready);
    } else {
      const state = host.deserializeAttachment();
      // Give the last real client priority over an outstanding probe.
      // A cancelled handshake no longer owes us a CLOSE.
      if (state.probeSlot !== undefined && clients === MAX_CLIENTS_PER_ROOM - 1) {
        host.send(slotFrame(CLOSE, state.probeSlot));
        delete state.probeAt;
        delete state.probeSlot;
      }
      // Keep pending closes reserved only within their own host epoch.
      do state.slot = state.slot % MAX_SLOT + 1;
      while (state.slot === state.probeSlot || this.ctx.getWebSockets("cs:" + pin + ":" + state.slot)
        .some((ws) => ws.deserializeAttachment().epoch === state.epoch));
      host.serializeAttachment(state);
      this.ctx.acceptWebSocket(peer, ["c:" + pin, "cs:" + pin + ":" + state.slot]);
      peer.serializeAttachment({ role, pin, epoch: state.epoch, slot: state.slot });
      host.send(slotFrame(OPEN, state.slot));
    }
    return new Response(null, { status: 101, webSocket: socket });
  }

  #deliver(pin, epoch, slot, payload) {
    const client = this.#socket("cs:" + pin + ":" + slot, epoch);
    if (!client) return; // A client may have closed while DATA was in flight.
    if (!payload) return this.#closeClient(client, 1000, "closed", false);
    try {
      client.send(payload);
    } catch {
      this.#closeClient(client, 1001, "offline");
    }
  }

  #route(pin, epoch, buffer) {
    const view = new DataView(buffer);
    const bytes = new Uint8Array(buffer);
    const op = bytes[0];
    if (op === DATA || op === CLOSE) {
      if (op === DATA ? bytes.length <= HEADER : bytes.length !== HEADER) return false;
      const slot = view.getUint16(1);
      if (!slot) return false;
      this.#deliver(pin, epoch, slot, op === DATA ? bytes.subarray(HEADER) : null);
      return true;
    }
    if (op !== BATCH_DATA || bytes.length === 1) return false;
    let count = 0, offset = 1;
    // Validate all lengths before delivering anything. A second bounded scan
    // keeps the payload zero-copy and prevents partial malformed batches.
    while (offset < bytes.length) {
      if (++count > MAX_BATCH || offset + BATCH_HEADER > bytes.length ||
          !view.getUint16(offset)) return false;
      const length = view.getUint32(offset + 2); // Skip the u16 slot.
      offset += BATCH_HEADER;
      if (length === CLOSE_LENGTH) continue;
      if (!length || offset + length > bytes.length) return false;
      offset += length;
    }
    offset = 1;
    while (offset < bytes.length) {
      const slot = view.getUint16(offset);
      const length = view.getUint32(offset + 2);
      offset += BATCH_HEADER;
      if (length === CLOSE_LENGTH) this.#deliver(pin, epoch, slot, null);
      else {
        this.#deliver(pin, epoch, slot, bytes.subarray(offset, offset + length));
        offset += length;
      }
    }
    return true;
  }

  #closeClient(ws, code, reason, notify = true) {
    const state = ws.deserializeAttachment();
    if (state.closed) return;
    const { pin, slot, epoch } = state;
    // Suppress duplicate CLOSE notifications from delayed error/close events.
    ws.serializeAttachment({ ...state, closed: true });
    try {
      if (ws.readyState === WebSocket.OPEN) ws.close(code, reason);
    } catch {
      // A racing disconnect must not suppress the host notification.
    }
    if (notify) this.#socket("h:" + pin, epoch)?.send(slotFrame(CLOSE, slot));
  }

  #closeRoom(host, code, reason) {
    const state = host.deserializeAttachment();
    if (state.closed) return;
    // The callback may be the only reference to the socket that woke us.
    this.#restoreShard(state);
    const { pin, epoch } = state;
    if (this.activeHosts.get(pin) === epoch) this.activeHosts.delete(pin);
    host.serializeAttachment({ ...state, closed: true });
    try {
      if (host.readyState === WebSocket.OPEN) host.close(code, reason);
    } catch {
      // Still close the clients and settle this epoch if the host is gone.
    }
    for (const peer of this.ctx.getWebSockets("c:" + pin))
      if (peer.deserializeAttachment().epoch === epoch)
        this.#closeClient(peer, code, reason, false);
    if (!this.#rollover()) return;
    const room = this.#room(pin, state);
    if (room?.epoch === epoch) {
      this.#flushRoom(pin, room);
      this.rooms.delete(pin);
    }
    const survivor = this.#socket("host");
    if (survivor) this.#stampShard(survivor);
    else this.#saveShard(this.daily.used, true);
  }

  webSocketMessage(ws, buffer, allowRetry = true) {
    const state = ws.deserializeAttachment();
    const { role, pin, epoch, slot, closed } = state;
    if (closed || ws.readyState !== WebSocket.OPEN) return;
    if (slot === undefined) return ws.close(1008, "upgrade required");
    const host = this.#socket("h:" + pin, epoch);
    if (!host) return ws.close(1001, "offline");
    if (!this.#rollover()) return this.#closeRoom(host, 1013, "relay budget unavailable");
    const room = this.#room(pin);
    if (!room) return this.#closeRoom(host, 1013, "relay budget unavailable");
    // Only inbound publisher frames prove liveness. Persist this with the
    // normal checkpoint, never a second attachment write per message.
    if (role === "host") {
      state.lastSeen = Date.now();
      delete state.probeAt;
    }
    const denial = this.#spend(pin, 1, room, host,
      allowRetry && (() => this.webSocketMessage(ws, buffer, false)), role === "host" ? state : undefined);
    if (denial instanceof Promise) return denial;
    if (denial) return this.#closeRoom(host, 1013, "relay budget unavailable");
    const valid = buffer instanceof ArrayBuffer &&
      buffer.byteLength > 0 && buffer.byteLength <= MAX_FRAME_BYTES;
    if (role === "host") {
      if (!valid || !this.#route(pin, epoch, buffer))
        this.#closeRoom(host, 1008, "invalid frame");
    } else if (!valid) this.#closeClient(ws, 1008, "invalid frame");
    else host.send(slotFrame(DATA, slot, buffer));
  }

  webSocketClose(ws, code, reason) {
    // A peer-initiated close can already be CLOSING. Acknowledge even v1
    // sockets, echoing only normal or application codes allowed by close().
    try {
      ws.close(code === 1000 || (code >= 3000 && code <= 4999) ? code : 1000,
        typeof reason === "string" ? reason : "");
    } catch {
      // The transport can already be gone, especially on webSocketError.
    }
    const { role, slot } = ws.deserializeAttachment();
    if (slot === undefined) return; // Legacy v1 sockets cannot settle a v2 room.
    if (role === "host") this.#closeRoom(ws, 1001, "offline");
    else this.#closeClient(ws, 1000, "closed");
  }

  webSocketError(ws) {
    this.webSocketClose(ws);
  }
}
