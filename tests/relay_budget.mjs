// From the repository root, after npm ci in cloudflare/relay:
// node --test tests/relay_budget.mjs. The real Worker runs under workerd
// with a temporary SQLite namespace and NO Cloudflare account credentials.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createHash, randomBytes, randomUUID } from "node:crypto";
import { once } from "node:events";
import { copyFile, mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import http from "node:http";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../cloudflare/relay/", import.meta.url));
const workerd = createRequire(join(root, "package.json"))("workerd").default;
// Stable v1 pins and an independent 32-bit FNV-1a reference, so tests can
// exercise actual shard collisions without changing production routing.
const shards = Array.from({ length: 16 }, () => []);
for (let i = 0; i < 1_000; i++) {
  const pin = createHash("sha256").update(String(i)).digest("base64url");
  let hash = 2166136261n;
  for (const byte of Buffer.from(pin))
    hash = BigInt.asUintN(32, (hash ^ BigInt(byte)) * 16777619n);
  shards[Number(hash % 16n)].push(pin);
}
const [first, second, third] = shards[0];
// Bound failed handshakes and missing frame assertions on CI.
const options = { timeout: 15_000 };

async function start(t, limits = {}) {
  const dir = await mkdtemp(join(tmpdir(), "mixin-budget-"));
  await copyFile(join(root, "src/index.js"), join(dir, "index.js"));
  await mkdir(join(dir, "state"));
  // Only this isolated workerd entrypoint owns the test clock. The deployed
  // module has no test URL, clock override, or path to the internal ledger.
  await writeFile(
    join(dir, "clock.js"),
    `
    import relay, { Relay as WorkerRelay } from "./index.js";
    // Start one second before midnight. The test-only subclass observes the
    // real SQLite and live ledger, excluding probes from the request count.
    // The same date on every boot makes a disk-backed restart deterministic.
    let now = Date.UTC(2027, 0, 1) - 1000;
    Date.now = () => now;
    export class Relay extends WorkerRelay {
      calls = 0;
      async fetch(req) {
        const path = new URL(req.url).pathname;
        if (path.startsWith("/alarm/")) {
          const fixture = path.split("/")[2];
          const day = Math.floor(now / 86400000);
          if (fixture === "old" || fixture === "current") {
            this.ctx.storage.kv.put("daily", {
              day: fixture === "old" ? day - 1 : day, opens: 1, blocks: 0,
            });
          }
          await this.alarm();
          return Response.json(this.ctx.storage.kv.get("daily") ?? null);
        }
        if (new URL(req.url).pathname === "/stats") {
          const saved = this.ctx.storage.kv.get("daily");
          const rooms = !this.rebalancer && saved
            ? this.ctx.storage.sql.exec(
              "SELECT COUNT(*) AS count, SUM(used) AS total, MAX(epoch) AS epoch FROM room_usage"
            ).one() : null;
          return Response.json({ calls: this.calls, daily: this.daily, saved, rooms });
        }
        this.calls++;
        // Throw inside a real DO event so the Worker exercises its RPC catch.
        if (this.env.FAIL_UPGRADE === "yes") throw new Error("test shard failure");
        // Fail only the first configured grant attempts, then use the actual
        // pool and its SQLite ledger.
        if (this.rebalancer && this.calls <= Number(this.env.FAIL_GRANTS))
          return new Response(null, { status: 503 });
        return super.fetch(req);
      }
    }
    export default {
      fetch(req, env) {
        const [, cmd, key, seq] = new URL(req.url).pathname.split("/");
        if (cmd === "midnight" || cmd === "advance") {
          now += cmd === "midnight" ? 1000 : Number(key);
          return new Response(null, {status:204});
        }
        if (cmd === "stats") return env.ROOMS.getByName(key).fetch("https://test.invalid/stats");
        if (cmd === "alarm") return env.ROOMS.getByName(key).fetch("https://test.invalid/alarm/" + seq);
        if (cmd === "replay") return env.ROOMS.getByName("relay-rebalance-v1").fetch(
          "https://test.invalid/" + Math.floor(now / 86400000) + "/" + key + "/" + seq);
        return relay.fetch(req, env);
      }
    };
  `,
  );
  const bindings = Object.entries({ SOURCE_SHA256: "fixture", ...limits }).map(
    ([name, n]) => '(name = "' + name + '", text = "' + n + '")',
  );
  await writeFile(
    join(dir, "test.capnp"),
    [
      'using Workerd = import "/workerd/workerd.capnp";',
      "const config :Workerd.Config = (",
      'services = [(name = "relay", worker = (',
      'compatibilityDate = "2026-12-17",',
      'modules = [(name = "clock.js", esModule = embed "clock.js"), (name = "index.js", esModule = embed "index.js")],',
      'durableObjectNamespaces = [(className = "Relay", uniqueKey = "test", enableSql = true)],',
      'durableObjectStorage = (localDisk = "state"),',
      'bindings = [(name = "ROOMS", durableObjectNamespace = (className = "Relay")),',
      bindings.join(","),
      '])), (name = "state", disk = (path = "state", writable = true))],',
      'sockets = [(name = "web", address = "127.0.0.1:0", http = (), service = "relay")]);',
    ].join("\n"),
  );
  let worker;
  let port;
  const stop = async () => {
    if (worker.exitCode == null && worker.signalCode == null) {
      const exited = once(worker, "exit");
      // A graceful workerd exit waits for the live WebSockets under test.
      worker.kill("SIGKILL");
      await exited;
    }
  };
  const boot = async () => {
    worker = spawn(workerd, ["serve", "test.capnp", "--control-fd=3"], {
      cwd: dir,
      stdio: ["ignore", "ignore", "inherit", "pipe"],
    });
    const lines = createInterface({ input: worker.stdio[3] });
    const [line] = await Promise.race([
      once(lines, "line"),
      once(worker, "exit").then(() => {
        throw new Error("workerd failed to start");
      }),
    ]);
    port = JSON.parse(line).port;
    assert.ok(port);
  };
  t.after(async () => {
    await stop();
    await rm(dir, { recursive: true, force: true });
  });
  await boot();
  const restart = async () => {
    await stop();
    await boot();
  };
  const socket = (path) => {
    const ws = new WebSocket("ws://127.0.0.1:" + port + "/_mixin/" + path);
    ws.binaryType = "arraybuffer";
    t.after(() => {
      if (ws.readyState === WebSocket.OPEN) ws.close();
    });
    return ws;
  };
  const status = (path, headers = {}) =>
    new Promise((resolve, reject) => {
      // Query only expected denials. A 101 response here would be a test failure.
      const req = http.get(
        {
          host: "127.0.0.1",
          port,
          path: "/_mixin/" + path,
          headers: {
            Upgrade: "websocket",
            Connection: "Upgrade",
            "Sec-WebSocket-Version": "13",
            "Sec-WebSocket-Key": randomBytes(16).toString("base64"),
            ...headers,
          },
        },
        (res) => {
          res.resume();
          resolve({
            code: res.statusCode,
            after: Number(res.headers["retry-after"]),
            scope: res.headers["x-relay-scope"],
            cache: res.headers["cache-control"],
          });
        },
      );
      req.on("upgrade", (_, sock) => {
        sock.destroy();
        reject(new Error("unexpected 101"));
      });
      req.on("error", reject);
    });
  const midnight = async () => {
    const res = await fetch("http://127.0.0.1:" + port + "/midnight");
    assert.equal(res.status, 204);
  };
  const get = (path) => fetch("http://127.0.0.1:" + port + "/" + path);
  const stats = async (name = "shard-00") => (await get("stats/" + name)).json();
  return { socket, status, midnight, stats, get, restart };
}

async function host(socket, room) {
  const control = socket("host/" + room);
  assert.equal((await once(control, "message"))[0].data, "ready");
  return control;
}

async function pair(socket, room) {
  const control = await host(socket, room);
  const id = once(control, "message");
  const client = socket("client/" + room);
  const [[notice]] = await Promise.all([id, once(client, "open")]);
  assert.match(notice.data, /^[a-f0-9-]{36}$/);
  const peer = socket("accept/" + room + "/" + notice.data);
  await once(peer, "open");
  return { control, client, peer };
}

async function ping(control) {
  const pong = once(control, "message");
  control.send("ping");
  assert.equal((await pong)[0].data, "pong");
}

async function forward(sender, receiver, bytes) {
  const data = once(receiver, "message");
  sender.send(bytes);
  assert.deepEqual(new Uint8Array((await data)[0].data), bytes);
}

test("v1 routing, audit endpoints and upgrade validation", options, async (t) => {
  const { get, status, stats } = await start(t);
  assert.equal((await get("_mixin/health")).status, 204);
  const version = await (await get("_mixin/version")).json();
  assert.equal(version.license, "MIT");
  assert.equal(version.sha256, "fixture");
  assert.match(version.source, /cloudflare\/relay$/);
  assert.equal((await get("_mixin/host/" + first)).status, 404);
  for (const path of [
    "blocks", "host/short", "host/" + first + "?x", "accept/" + first,
    "accept/" + first + "/" + "-".repeat(36), "client/" + first + "/" + randomUUID(),
  ]) assert.equal((await status(path)).code, 404);
  for (const headers of [{ Origin: "https://example.org" }, { Authorization: "invalid" }])
    assert.equal((await status("host/" + first, headers)).code, 404);
  assert.equal((await stats()).calls, 0);
});

test("v1 control, both relay directions, 1 MiB boundary and oversized denial", options, async (t) => {
  const { socket, stats } = await start(t);
  const { control, client, peer } = await pair(socket, first);
  await ping(control);
  await forward(client, peer, Uint8Array.of(42));
  const max = 1_048_576; // 1 MiB is inclusive, one more byte violates policy.
  await forward(peer, client, new Uint8Array(max).fill(42));
  assert.equal((await stats()).daily.used, 63); // 3 opens and 3 inbound messages.
  const closed = once(client, "close");
  client.send(new Uint8Array(max + 1));
  assert.equal((await closed)[0].code, 1008);
});

test("ordered bursts cross both SQLite reservation boundaries", options, async (t) => {
  const { socket, stats } = await start(t);
  const { client, peer } = await pair(socket, first);
  // 60 opening credits plus 941 messages cross 500 and 1,000 by one.
  const count = 941;
  const received = [];
  const done = new Promise((resolve) => {
    client.addEventListener("message", (event) => {
      received.push(new Uint16Array(event.data)[0]);
      if (received.length === count) resolve();
    });
  });
  for (let i = 0; i < count; i++) peer.send(Uint16Array.of(i));
  await done;
  assert.deepEqual(received, Array.from({ length: count }, (_, i) => i));
  const { daily, saved, rooms } = await stats();
  assert.equal(daily.used, 1_001);
  assert.equal(saved.used, 2_000);
  assert.equal(rooms.total, 1_000);
  assert.equal(saved.pending[first][1], 1_500);
});

test("hot rooms borrow up to their hard cap and cannot poison the shard", options, async (t) => {
  // Leave exactly one message after a complete pair. Soft covers one host.
  const { socket, status, stats } = await start(t, {
    ROOM_SOFT_CREDITS: 20, ROOM_HARD_CREDITS: 61,
  });
  const a = await pair(socket, first);
  await ping(a.control);
  const denied = await status("client/" + first);
  assert.equal(denied.code, 429);
  assert.equal(denied.scope, undefined);
  assert.equal(denied.after, 1); // Fixture starts one second before UTC midnight.
  const closed = once(a.client, "close");
  a.client.send(Uint8Array.of(1));
  assert.equal((await closed)[0].code, 1013);
  await host(socket, second);
  assert.equal((await stats()).daily.used, 81);
});

test("at 85% a heavy room yields to a newcomer with a full soft allowance", options, async (t) => {
  // Three complete pairs consume 180/200, crossing the 85% threshold.
  // One 20-credit floor remains. Disable borrowing from other shards here.
  const { socket, stats } = await start(t, {
    SHARD_CREDITS: 200, ROOM_SOFT_CREDITS: 20, REBALANCE_CREDITS: 0,
  });
  const a = await pair(socket, first);
  await pair(socket, second);
  await pair(socket, third);
  assert.equal((await stats()).daily.used, 180);
  const closed = once(a.control, "close");
  a.control.send("ping");
  assert.equal((await closed)[0].code, 1013);
  await host(socket, shards[0][3]);
  assert.equal((await stats()).daily.used, 200);
});

test("coarse grants are replayable and an empty pool is negatively cached", options, async (t) => {
  // 360/400 triggers a partial 120-credit grant. Its RPC costs 20.
  // At 480/520 the second RPC is denied, leaving one final host open.
  const { socket, get, stats } = await start(t, {
    SHARD_CREDITS: 400, REBALANCE_CREDITS: 120, REBALANCE_CHUNK_CREDITS: 200,
  });
  const pool = "relay-rebalance-v1";
  for (const room of shards[0].slice(0, 17)) await host(socket, room);
  assert.equal((await stats(pool)).calls, 0);
  await host(socket, shards[0][17]);
  const { daily } = await stats();
  assert.equal(daily.cap, 520);
  assert.equal(daily.used, 380);
  assert.equal(daily.seq, 1);
  assert.equal(await (await get("replay/shard-00/1")).json(), 120);
  assert.equal((await stats(pool)).saved.used, 120);
  for (const room of shards[0].slice(18, 23)) await host(socket, room);
  assert.equal((await stats()).saved.exhausted, true);
  assert.equal((await stats(pool)).calls, 3); // Grant, replay and 429.
  await host(socket, shards[0][23]);
  assert.equal((await stats(pool)).calls, 3);
  assert.equal((await stats()).daily.used, 520);
});

test("a transient grant failure at capacity leaves the same client free to retry", options, async (t) => {
  // Nine hosts use 180/200. The proactive RPC costs the final 20 credits.
  // Fail it and the first forced refill, then let the next request recover.
  const { socket, status, stats, midnight, get } = await start(t, {
    SHARD_CREDITS: 200, REBALANCE_CREDITS: 200, FAIL_GRANTS: 2,
  });
  await midnight(); // Leave a full day for same-day retries.
  const control = await host(socket, first);
  for (const pin of shards[0].slice(1, 9)) await host(socket, pin);
  const boundary = (await stats()).daily;
  assert.equal(boundary.used, boundary.cap);
  assert.equal(boundary.retryAt, boundary.cap);
  const cooldown = await status("client/" + first);
  assert.deepEqual(cooldown, { code: 503, cache: "no-store", scope: undefined, after: 5 });
  await get("advance/4001");
  assert.equal((await status("client/" + first)).after, 1); // Not cached as offline.
  assert.equal((await stats("relay-rebalance-v1")).calls, 1);
  assert.equal((await stats()).saved.used, 200);
  await get("advance/999");
  const denial = await status("client/" + first);
  assert.equal(denial.code, 503);
  assert.equal(denial.cache, "no-store");
  assert.equal(denial.scope, undefined);
  assert.equal(denial.after, 10);
  const failed = (await stats()).saved;
  assert.equal(failed.exhausted, false);
  assert.equal(failed.seq, 0);
  assert.equal(failed.used, 220);
  assert.equal(failed.rebalanceFails, 2);
  await get("advance/10000");
  const notice = once(control, "message");
  const client = socket("client/" + first);
  const [[id]] = await Promise.all([notice, once(client, "open")]);
  const peer = socket("accept/" + first + "/" + id.data);
  await once(peer, "open");
  const recovered = (await stats()).daily;
  assert.equal(recovered.cap, 400);
  assert.equal(recovered.used, 280); // 180 for hosts + 3 RPCs + 40 for the tunnel.
  assert.equal(recovered.seq, 1);
  assert.equal(recovered.retryAt, undefined);
  assert.equal(recovered.rebalanceFails, 0);
  assert.equal(recovered.retryAfter, 0);
  assert.equal(recovered.dailyFails, 2);
  assert.equal((await stats("relay-rebalance-v1")).calls, 3);
  await forward(client, peer, Uint8Array.of(1));
});

test("a transient refill closes only the affected WebSocket and another room can retry", options, async (t) => {
  // Three full pairs trigger the first failed RPC exactly at 90% of 200.
  const { socket, stats, midnight, get } = await start(t, {
    SHARD_CREDITS: 200, REBALANCE_CREDITS: 200, FAIL_GRANTS: 2,
  });
  await midnight();
  const a = await pair(socket, first);
  const b = await pair(socket, second);
  const c = await pair(socket, third);
  const closed = once(a.client, "close");
  a.client.send(Uint8Array.of(1));
  assert.equal((await closed)[0].code, 1013);
  assert.equal((await stats()).saved.exhausted, false);
  assert.equal((await stats("relay-rebalance-v1")).calls, 1);
  await get("advance/5000");
  const retried = once(c.client, "close");
  c.client.send(Uint8Array.of(1));
  assert.equal((await retried)[0].code, 1013);
  assert.equal((await stats("relay-rebalance-v1")).calls, 2);
  await get("advance/10000");
  await forward(b.client, b.peer, Uint8Array.of(2));
  assert.equal((await stats()).daily.used, 241); // Pairs, three RPCs, one forwarded frame.
});

test("a day-long grant outage costs at most 16 failed requests per shard", options, async (t) => {
  const { socket, stats, status, midnight, get, restart } = await start(t, {
    SHARD_CREDITS: 40, FAIL_GRANTS: 16,
  });
  await midnight();
  await host(socket, first); // Below 90%, so the first client forces an immediate RPC.
  for (let attempt = 0; attempt < 16; attempt++) {
    const denial = await status("client/" + first);
    const after = Math.min(60, 5 * 2 ** attempt);
    assert.deepEqual(denial, { code: 503, cache: "no-store", scope: undefined, after });
    assert.equal((await stats("relay-rebalance-v1")).calls, attempt + 1);
    await get("advance/" + after * 1000);
  }
  assert.equal((await status("client/" + first)).after, 60);
  assert.equal((await stats("relay-rebalance-v1")).calls, 16);
  assert.equal((await stats()).saved.used, 340); // Host and 16 failed grants.
  await restart();
  await midnight();
  await get("advance/3600000"); // One hour past midnight, well beyond the cooldown.
  const blocked = await status("host/" + second);
  assert.deepEqual(blocked, { code: 503, cache: "no-store", scope: undefined, after: 60 });
  assert.equal((await stats("relay-rebalance-v1")).calls, 0);
  await get("advance/86400000");
  await host(socket, second);
  assert.equal((await stats()).saved.dailyFails, 0);
});

test("offline LRU suppresses DO requests until a host arrives", options, async (t) => {
  const { socket, status, stats } = await start(t);
  for (let attempt = 0; attempt < 3; attempt++) {
    const result = await status("client/" + first);
    assert.equal(result.code, 503);
    assert.equal(result.after, 5);
    assert.equal(result.cache, "no-store");
  }
  assert.equal((await stats()).calls, 1);
  assert.equal((await stats()).daily.used, 20);
  await pair(socket, first);
  assert.equal((await stats()).calls, 4);
  assert.equal((await stats()).daily.used, 80);
});

test("a shard exception returns an uncached 503 without poisoning the offline LRU", options, async (t) => {
  const { status } = await start(t, { FAIL_UPGRADE: "yes" });
  for (let attempt = 0; attempt < 2; attempt++) {
    const result = await status("client/" + first);
    assert.equal(result.code, 503);
    assert.equal(result.cache, "no-store");
    assert.ok(Number.isNaN(result.after)); // Cached offline responses have Retry-After: 5.
  }
});

test("a full shard suppresses subsequent opens only there and only for this day", options, async (t) => {
  const { socket, stats, status, midnight } = await start(t, {
    SHARD_CREDITS: 20, REBALANCE_CREDITS: 0, // Exactly one host per shard.
  });
  await host(socket, first);
  for (const room of [second, third]) {
    const denial = await status("host/" + room);
    assert.equal(denial.code, 429);
    assert.equal(denial.after, 1);
    assert.equal(denial.scope, undefined);
  }
  assert.equal((await stats()).calls, 2);
  await host(socket, shards[1][0]);
  await midnight();
  await host(socket, second);
  assert.equal((await stats()).calls, 3);
});

test("reconnect settles reservations and isolates pending tickets and other rooms", options, async (t) => {
  // First host + pending client + replacement host exhaust this room.
  const { socket, status, stats } = await start(t, { ROOM_HARD_CREDITS: 80 });
  const control = await host(socket, first);
  const before = await stats();
  assert.equal(before.rooms.count, 0); // No SQL insert for a fresh host.
  assert.equal(before.saved.pending[first][1], 80);
  assert.equal(before.saved.used, 1_000); // Shard watermark.
  assert.equal((await status("host/" + first)).code, 409);
  const notice = once(control, "message");
  const client = socket("client/" + first);
  const [[id]] = await Promise.all([notice, once(client, "open")]);
  const closed = once(client, "close");
  control.close();
  assert.equal((await closed)[0].code, 1001);
  assert.equal((await stats()).rooms.total, 60);
  await host(socket, first);
  assert.ok((await stats()).saved.pending[first][0] > before.saved.pending[first][0]);
  assert.equal((await status("accept/" + first + "/" + id.data)).code, 404);
  assert.equal((await status("client/" + first)).code, 429);
  const b = await pair(socket, second);
  await forward(b.peer, b.client, Uint8Array.of(42));
});

test("sixteen pending clients exhaust only their own room's connection slots", options, async (t) => {
  const { socket, status } = await start(t);
  const control = await host(socket, first);
  for (let i = 0; i < 16; i++) {
    const notice = once(control, "message");
    await Promise.all([once(socket("client/" + first), "open"), notice]);
  }
  assert.equal((await status("client/" + first)).code, 429);
  const b = await pair(socket, second);
  await ping(b.control);
});

test("UTC rollover discards old tickets and charges existing sockets to today's cap", options, async (t) => {
  const { socket, status, stats, midnight } = await start(t, {
    SHARD_CREDITS: 120, REBALANCE_CREDITS: 0, // Two complete pairs per day.
  });
  const a = await pair(socket, first);
  const control = await host(socket, second);
  const notice = once(control, "message");
  const waiting = socket("client/" + second);
  const [[ticket]] = await Promise.all([notice, once(waiting, "open")]);
  await midnight();
  assert.equal((await status("accept/" + second + "/" + ticket.data)).code, 503);
  await forward(a.client, a.peer, Uint8Array.of(1));
  assert.equal((await stats()).daily.used, 1);
  assert.equal((await stats()).rooms.count, 0);
  assert.deepEqual(Object.keys((await stats()).saved.pending), [first]);
  // Fill the other 119 credits with a pair, two hosts and 19 legacy pings.
  await pair(socket, third);
  await host(socket, shards[0][3]);
  await host(socket, shards[0][4]);
  for (let i = 0; i < 19; i++) await ping(a.control);
  const closed = once(a.client, "close");
  a.client.send(Uint8Array.of(2));
  assert.equal((await closed)[0].code, 1013);
});

test("invalid bindings fail closed and oversized overrides cannot increase defaults", options, async (t) => {
  for (const value of ["NaN", -1]) {
    const { status } = await start(t, { SHARD_CREDITS: value });
    assert.equal((await status("host/" + first)).code, 429);
  }
  const { socket, stats } = await start(t, { SHARD_CREDITS: 200_000 });
  await host(socket, first);
  assert.equal((await stats()).daily.cap, 100_000);
});

test("a same-day process crash retains shard and room reservations exactly once", options, async (t) => {
  // Keep one host below the first SQL boundary and one above both watermarks.
  // One more open after recovering its 1,500-point reservation hits the cap.
  const { socket, stats, status, restart } = await start(t, { ROOM_HARD_CREDITS: 1_520 });
  const { client, peer } = await pair(socket, first);
  const count = 941; // 60 opening credits + 941 frames = 1,001.
  let received = 0;
  const done = new Promise((resolve) => {
    peer.addEventListener("message", () => {
      if (++received === count) resolve();
    });
  });
  for (let i = 0; i < count; i++) client.send(Uint8Array.of(1));
  await done;
  await host(socket, second);
  const before = await stats();
  assert.equal(before.daily.used, 1_021);
  assert.equal(before.saved.used, 2_000);
  assert.equal(before.rooms.total, 1_000);
  assert.equal(before.saved.pending[first][1], 1_500);
  assert.equal(before.saved.pending[second][1], 500);
  await restart(); // SIGKILL bypasses host close callbacks. Reuse the same SQLite files.
  const cold = await stats();
  assert.equal(cold.calls, 0);
  assert.deepEqual(cold.saved, before.saved);
  assert.deepEqual(cold.rooms, before.rooms);
  const control = await host(socket, first);
  await host(socket, second);
  const warm = await stats();
  assert.equal(warm.daily.used, 2_040); // Prior shard watermark plus two hosts.
  assert.equal(warm.saved.writes, before.saved.writes + 2);
  for (const pin of [first, second])
    assert.ok(warm.saved.pending[pin][0] > before.saved.pending[pin][0]);
  const closed = once(control, "close");
  control.send("ping");
  assert.equal((await closed)[0].code, 1013);
  assert.equal((await status("host/" + first)).code, 429);
});

test("SQLite write cap survives reboot and charges next-day cleanup", options, async (t) => {
  // Four writes buy one reset, one reservation and one SQL + KV settlement.
  const { socket, stats, status, restart, midnight } = await start(t, { SHARD_WRITES: 4 });
  const { control, client } = await pair(socket, first);
  const closed = once(client, "close");
  control.close();
  await closed;
  const before = await stats();
  assert.equal(before.saved.writes, 4);
  assert.equal(before.saved.used, 60);
  assert.equal(before.rooms.total, 60);
  await restart();
  for (const pin of [second, third]) {
    const denied = await status("host/" + pin);
    assert.equal(denied.code, 429);
    assert.equal(denied.scope, undefined);
  }
  assert.equal((await stats()).calls, 1); // Second denial used the Worker cache.
  assert.equal((await stats()).saved.writes, 4);
  await midnight();
  await host(socket, first);
  const after = await stats();
  assert.equal(after.rooms.count, 0);
  assert.equal(after.saved.writes, 3); // Old row delete + reset + fresh reservation.
  assert.ok(after.saved.pending[first][0] > before.rooms.epoch);
});

test("legacy alarm drains old per-pin state without resetting live ledgers", options, async (t) => {
  const { get, socket, stats, midnight } = await start(t);
  assert.equal(await (await get("alarm/" + first + "/old")).json(), null);
  const retained = await (await get("alarm/" + first + "/current")).json();
  assert.equal(retained.opens, 1);
  await host(socket, second);
  const shard = (await stats()).saved;
  const pool = "relay-rebalance-v1";
  await (await get("replay/shard-00/1")).json();
  const reserve = (await stats(pool)).saved;
  await midnight();
  assert.deepEqual(await (await get("alarm/shard-00/check")).json(), shard);
  assert.deepEqual(await (await get("alarm/" + pool + "/check")).json(), reserve);
  assert.equal(await (await get("alarm/" + first + "/check")).json(), null);
});

test("1,000 deterministic rooms share 16 SQLite shards within the free pilot", { timeout: 120_000 }, async (t) => {
  const { socket, stats } = await start(t);
  // Keep well below CI file descriptor limits. Closing in batches also checks
  // that previously settled rows survive subsequent admissions on the shard.
  const batch = 20;
  const pins = shards.flat();
  for (let i = 0; i < pins.length; i += batch) {
    const hosts = await Promise.all(pins.slice(i, i + batch).map((pin) => host(socket, pin)));
    await Promise.all(hosts.map(async (ws) => {
      const closed = once(ws, "close");
      ws.close();
      await closed;
    }));
  }
  let credits = 0;
  let rows = 0;
  let writes = 0;
  for (const [index, pins] of shards.entries()) {
    const state = await stats("shard-" + String(index).padStart(2, "0"));
    assert.ok(pins.length > 0);
    assert.equal(state.rooms.count, pins.length);
    assert.equal(state.rooms.total, pins.length * 20);
    assert.equal(state.saved.used, state.rooms.total);
    rows += state.rooms.count;
    credits += state.saved.used;
    writes += state.saved.writes;
  }
  assert.equal(rows, 1_000);
  assert.equal(credits, 20_000);
  // A KV reservation, a room settlement and its KV update per short host,
  // plus one daily reset per shard. No second SQL write on admission.
  assert.equal(writes, rows * 3 + shards.length);
  assert.ok(writes < 72_000); // Independent shard write ceiling.
  assert.ok(credits <= 85_000 * 20); // Free pilot ceiling in message units.
});
