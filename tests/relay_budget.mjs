// From the repository root, after npm ci in cloudflare/relay:
// node --test tests/relay_budget.mjs. The real Worker runs under workerd
// with a temporary SQLite namespace and NO Cloudflare account credentials.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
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
// Deterministic SHA-256 pins exercise all 16 production shards. Independently
// compute the expected placement using the standard FNV-1a 32-bit constants.
const pins = Array.from({ length: 1_000 }, (_, n) =>
  createHash("sha256").update(String(n)).digest("base64url"));
const shards = Array.from({ length: 16 }, () => []);
for (const pin of pins) {
  let hash = 0x811c9dc5;
  for (const c of pin) hash = Math.imul(hash ^ c.charCodeAt(0), 0x01000193);
  shards[(hash >>> 0) % shards.length].push(pin);
}
const [a, b, c, d] = shards[0];
const timeout = 30_000; // Allow cold workerd startup on shared CI runners.
const mib = 1_048_576; // v2 inbound frame boundary.
const fixtureTime = Date.now(); // A retained-ledger restart must use the same UTC day.
const dayMs = 86_400_000;
const epochsPerDay = (100_000 + 100_000) / 20; // Base shard plus the entire reserve.
// The sharded Worker deployed before v2. Exercise its actual read and write
// paths on the same SQLite files, even after main moves to the new protocol.
const shardedV1 = "dadd832a046e0341b1be818a9c9de4bc5f35ce4b";

async function start(t, limits = {}, retainedDir, v1 = false) {
  const dir = retainedDir ?? await mkdtemp(join(tmpdir(), "mixin-budget-"));
  if (v1) {
    await writeFile(join(dir, "index.js"), execFileSync("git",
      ["show", shardedV1 + ":cloudflare/relay/src/index.js"], { cwd: root }));
  } else await copyFile(join(root, "src/index.js"), join(dir, "index.js"));
  await mkdir(join(dir, "state"), { recursive: true });
  // Only this isolated workerd entrypoint owns the test clock. The deployed
  // module has no test URL, clock override, or path to the internal ledger.
  await writeFile(
    join(dir, "clock.js"),
    `
    import relay, { Relay as Production } from "./index.js";
    // Ten seconds to UTC midnight gives room for two five-second TTLs.
    const day = ${dayMs};
    let now = (Math.floor(${fixtureTime}/day) + 2) * day - 10_000;
    Date.now = () => now;
    let calls = 0;
    export class Relay extends Production {
      fetch(req) {
        const path = new URL(req.url).pathname;
        if (path === "/drop-base" || path === "/bad-room") {
          const daily = this.ctx.storage.kv.get("daily");
          if (path === "/drop-base") delete daily.base;
          // One more than any shard could fund, even with the entire reserve.
          else this.ctx.storage.sql.exec("UPDATE room_usage SET used = 200001");
          this.ctx.storage.kv.put("daily", daily);
          return Response.json(daily);
        }
        if (new URL(req.url).pathname === "/inspect") {
          return Response.json({
            daily: this.ctx.storage.kv.get("daily"),
            cap: this.daily?.cap,
            grants: this.grants ?? 0,
            rows: this.pool || this.rebalancer ? [] :
              [...this.ctx.storage.sql.exec("SELECT * FROM room_usage")],
          });
        }
        const result = super.fetch(req);
        if (this.pool) {
          this.grants = (this.grants ?? 0) + 1;
          // Lose a successful grant reply once, after its durable commit.
          if (this.env.LOSE_FIRST_GRANT && this.grants === 1 && result.ok)
            return new Response(null, { status: 503 });
        }
        return result;
      }
    }
    export default {
      fetch(req, env) {
        const [, route, name, seq] = new URL(req.url).pathname.split("/");
        if (route === "tick") now += Number(name);
        if (route === "calls" || route === "tick") return Response.json(calls);
        if (route === "inspect")
          return env.ROOMS.getByName(name).fetch("https://test.invalid/inspect");
        if (route === "drop-base" || route === "bad-room")
          return env.ROOMS.getByName(name).fetch("https://test.invalid/" + route);
        if (route === "grant")
          return env.ROOMS.getByName("relay-rebalance-v1").fetch(
            "https://test.invalid/grant/" + Math.floor(now/day) + "/" + name + "/" + seq);
        // Count actual edge lookups without exposing test routes in production.
        return relay.fetch(req, {
          SOURCE_SHA256: "fixture",
          ROOMS: { getByName(key) { calls++; return env.ROOMS.getByName(key); } }
        });
      }
    };
  `,
  );
  const bindings = Object.entries(limits).map(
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
      'bindings = [(name = "ROOMS", durableObjectNamespace = (className = "Relay"))',
      ...bindings.map((binding) => "," + binding),
      '])), (name = "state", disk = (path = "state", writable = true))],',
      'sockets = [(name = "web", address = "127.0.0.1:0", http = (), service = "relay")]);',
    ].join("\n"),
  );
  const worker = spawn(workerd, ["serve", "test.capnp", "--control-fd=3"], {
    cwd: dir,
    stdio: ["ignore", "ignore", "inherit", "pipe"],
  });
  const stop = async () => {
    if (worker.exitCode == null && worker.signalCode == null) {
      const exited = once(worker, "exit");
      // A graceful workerd exit waits for the live WebSockets under test.
      worker.kill("SIGKILL");
      await exited;
    }
  };
  t.after(async () => {
    await stop();
    if (!retainedDir) await rm(dir, { recursive: true, force: true });
  });
  const lines = createInterface({ input: worker.stdio[3] });
  const [line] = await Promise.race([
    once(lines, "line"),
    once(worker, "exit").then(() => {
      throw new Error("workerd failed to start");
    }),
  ]);
  const port = JSON.parse(line).port;
  assert.ok(port);
  const socket = (path) => {
    const ws = new WebSocket("ws://127.0.0.1:" + port + "/_mixin/" + (v1 ? "" : "v2/") + path);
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
            headers: res.headers,
          });
        },
      );
      req.on("upgrade", (_, sock) => {
        sock.destroy();
        reject(new Error("unexpected 101"));
      });
      req.on("error", reject);
    });
  const get = (path) => fetch("http://127.0.0.1:" + port + "/" + path);
  const json = async (path) => (await get(path)).json();
  return { socket, status, get, json, dir, stop };
}

async function message(ws, openingClient) {
  const controller = new AbortController();
  const { signal } = controller;
  try {
    // WebSocket is an EventTarget. A failed upgrade does not reject once().
    const failed = new Promise((_, reject) => {
      for (const socket of openingClient ? [ws, openingClient] : [ws]) {
        if (socket.readyState === WebSocket.CLOSED)
          return reject(new Error(`${socket.url} already closed before message`));
        socket.addEventListener("close", ({ code, reason }) => {
          reject(new Error(`${socket.url} closed before message: ${code} ${reason}`));
        }, { signal });
        socket.addEventListener("error", ({ error }) => {
          reject(new Error(`${socket.url} failed before message`, { cause: error }));
        }, { signal });
      }
    });
    const pending = [once(ws, "message", { signal })];
    if (openingClient) pending.push(once(openingClient, "open", { signal }));
    const settled = Promise.all(pending);
    settled.catch(() => {});
    failed.catch(() => {});
    const [[{ data }]] = await Promise.race([settled, failed]);
    if (typeof data === "string" && !ws.url.includes("/_mixin/v2/")) return data;
    assert.ok(data instanceof ArrayBuffer);
    return Buffer.from(data);
  } finally {
    controller.abort();
  }
}

async function publish(socket, pin) {
  const host = socket("host/" + pin);
  const ready = await message(host);
  // READY is one opcode followed by the big-endian u32 epoch.
  assert.equal(ready.length, 5);
  assert.equal(ready[0], 0x03);
  return { host, epoch: ready.readUInt32BE(1) };
}

async function connect(socket, host, pin, slot) {
  const client = socket("client/" + pin);
  const frame = await message(host, client);
  // OPEN must allocate monotonic, nonzero, big-endian u16 slots.
  assert.deepEqual(frame, Buffer.from([0x01, slot >> 8, slot & 0xff]));
  return client;
}

test("v1 upgrades and malformed v2 requests never touch a DO", { timeout }, async (t) => {
  const { status, get, json } = await start(t);
  const health = await get("_mixin/health");
  assert.equal(health.status, 204);
  assert.equal(health.headers.get("cache-control"), "no-store");
  const version = await get("_mixin/version");
  assert.equal(version.headers.get("cache-control"), "no-store");
  assert.deepEqual(await version.json(), {
    source: "https://github.com/Edward-lyz/codex-mixin/tree/main/cloudflare/relay",
    license: "MIT", sha256: "fixture", protocol: 2,
  });
  const nonce = "01234567-89ab-4cde-8fab-0123456789ab";
  for (const path of ["host/" + a, "client/" + a, "accept/" + a + "/" + nonce]) {
    const { code, headers } = await status(path);
    assert.equal(code, 426);
    assert.equal(headers["x-relay-min-protocol"], "2");
    assert.equal(headers["cache-control"], "no-store");
  }
  for (const path of ["v2/accept/" + a, "v2/host/" + a + "?extra", "v2/client/short", "grant",
    "accept/" + a + "/" + "a".repeat(36),
    "accept/" + a, "client/" + a + "/" + nonce, "host/" + a + "/" + nonce]) {
    assert.equal((await status(path)).code, 404);
  }
  for (const header of ["Origin", "Authorization"])
    assert.equal((await status("v2/client/" + a, { [header]: "fixture" })).code, 404);
  assert.equal((await get("_mixin/v2/host/" + a)).status, 404);
  assert.equal(await json("calls"), 0);
});

test("multiplexing, bidirectional 1 MiB boundaries and close races", { timeout }, async (t) => {
  const { socket, status } = await start(t);
  const { host } = await publish(socket, a);
  assert.equal((await status("v2/host/" + a)).code, 409);
  const first = await connect(socket, host, a, 1);
  const second = await connect(socket, host, a, 2);
  // A full client message grows by the three-byte DATA header on the host leg.
  const payload = Buffer.alloc(mib, 0xab);
  const incoming = message(host);
  first.send(payload);
  assert.deepEqual(await incoming, Buffer.concat([Buffer.from([0, 0, 1]), payload]));
  const outgoing = message(second);
  host.send(Buffer.concat([Buffer.from([0, 0, 2]), payload.subarray(3)]));
  assert.deepEqual(await outgoing, payload.subarray(3));
  // Exercise both directions before server close. A silent Hibernation socket
  // can leave workerd waiting for the close handshake until its idle timeout.
  const reply = message(host);
  second.send(Uint8Array.of(9));
  assert.deepEqual(await reply, Buffer.from([0, 0, 2, 9]));

  // BATCH_DATA includes an unknown slot and an inline u32::MAX close.
  const left = message(first), right = message(second), ended = once(second, "close");
  host.send(Uint8Array.of(
    0x10,
    0, 1, 0, 0, 0, 2, 11, 12,
    0, 9, 0, 0, 0, 1, 99,
    0, 2, 0, 0, 0, 1, 22,
    0, 2, 255, 255, 255, 255,
  ));
  assert.deepEqual(await left, Buffer.from([11, 12]));
  assert.deepEqual(await right, Buffer.from([22]));
  assert.equal((await ended)[0].code, 1000);
  host.send(Uint8Array.of(0x00, 0, 2, 33)); // Already closed.
  host.send(Uint8Array.of(0x02, 0, 9)); // Never existed.
  const closed = once(first, "close");
  host.send(Uint8Array.of(0x02, 0, 1));
  assert.equal((await closed)[0].code, 1000);

  const third = await connect(socket, host, a, 3);
  const notice = message(host);
  third.close();
  assert.deepEqual(await notice, Buffer.from([0x02, 0, 3]));
  let slot = 3;
  for (const invalid of ["ping", new ArrayBuffer(0), new ArrayBuffer(mib + 1)]) {
    const client = await connect(socket, host, a, ++slot);
    const stopped = once(client, "close"), close = message(host);
    client.send(invalid);
    assert.equal((await stopped)[0].code, 1008);
    assert.deepEqual(await close, Buffer.from([0x02, 0, slot]));
  }
});

test("a room admits sixteen clients and frees capacity without reusing a slot", { timeout }, async (t) => {
  const { socket, status } = await start(t);
  const { host } = await publish(socket, a);
  const clients = [];
  for (let slot = 1; slot <= 16; slot++) clients.push(await connect(socket, host, a, slot));
  assert.equal((await status("v2/client/" + a)).code, 429);
  const notice = message(host);
  clients[0].close();
  assert.deepEqual(await notice, Buffer.from([2, 0, 1]));
  await connect(socket, host, a, 17);
});

test("invalid host frames end only that epoch, including malformed batches", { timeout }, async (t) => {
  const { socket } = await start(t);
  const other = await publish(socket, b);
  const peer = await connect(socket, other.host, b, 1);
  // 65 valid records exceed the 64-record fan-out ceiling by one.
  const record = [0, 1, 0, 0, 0, 1, 42];
  const invalid = [
    "ping", new ArrayBuffer(0), new ArrayBuffer(mib + 1),
    [0x03], [0, 0, 1], [0x02, 0], [0x10], [0x10, 0, 1],
    [0x10, 0, 1, 0, 0, 0, 0], [0x10, 0, 1, 0, 0, 0, 2, 42],
    [0x10, ...record, 0], [0x10, ...Array(65).fill(record).flat()],
  ];
  let previous;
  for (const frame of invalid) {
    const { host, epoch } = await publish(socket, a);
    if (previous !== undefined) assert.equal(epoch, previous + 1);
    previous = epoch;
    const client = await connect(socket, host, a, 1);
    const data = message(host);
    client.send(Uint8Array.of(7));
    assert.deepEqual(await data, Buffer.from([0, 0, 1, 7]));
    const ended = once(host, "close"), stopped = once(client, "close");
    let forwarded = false;
    client.onmessage = () => { forwarded = true; };
    host.send(Array.isArray(frame) ? Uint8Array.from(frame) : frame);
    const [close] = await ended;
    assert.equal(close.code, 1008);
    assert.equal(close.reason, "invalid frame");
    assert.equal((await stopped)[0].code, 1008);
    assert.equal(forwarded, false);
  }
  const good = message(peer);
  other.host.send(Uint8Array.of(0, 0, 1, 42));
  assert.deepEqual(await good, Buffer.from([42]));
});

test("offline LRU coalesces probes for five seconds and host arrival evicts", { timeout }, async (t) => {
  const { status, socket, json } = await start(t);
  const probe = () => status("v2/client/" + a);
  const denied = await probe();
  assert.equal(denied.code, 503);
  assert.equal(denied.after, 5);
  assert.equal((await json("inspect/shard-00")).daily.used, 20);
  await json("tick/4999"); // One millisecond before expiry.
  assert.equal((await probe()).code, 503);
  assert.equal(await json("calls"), 1);
  await json("tick/1");
  assert.equal((await probe()).code, 503);
  assert.equal(await json("calls"), 2);
  const { host } = await publish(socket, a);
  await connect(socket, host, a, 1);
  assert.equal(await json("calls"), 4);
});

test("shard denials are scoped and reset lazily at UTC midnight", { timeout }, async (t) => {
  // Four 20-credit requests exhaust shard zero.
  const { socket, status, json } = await start(t, {
    SHARD_CREDITS: 80, REBALANCE_CREDITS: 0,
  });
  const { host } = await publish(socket, a);
  await connect(socket, host, a, 1);
  await publish(socket, b);
  await publish(socket, c);
  const denied = await status("v2/host/" + d);
  assert.equal(denied.code, 429);
  assert.equal(denied.after, 10);
  assert.equal(denied.headers["x-relay-scope"], undefined);
  assert.equal((await status("v2/client/" + b)).code, 429);
  assert.equal(await json("calls"), 5);
  await publish(socket, shards[1][0]);
  await json("tick/10000");
  await publish(socket, d);
  const { rows } = await json("inspect/shard-00");
  assert.deepEqual(rows.map((row) => row.pin), [d]);
});

test("a lone room borrows past 85% while leaving space for a new pair", { timeout }, async (t) => {
  const { socket, status } = await start(t, {
    SHARD_CREDITS: 600, ROOM_SOFT_CREDITS: 80, REBALANCE_CREDITS: 0,
  });
  const { host } = await publish(socket, a);
  const client = await connect(socket, host, a, 1);
  // Two opens plus 499 messages spend 539/600. Then exercise the actual
  // cutoff and one automatic host retry before connecting a new pair.
  for (let i = 0; i < 499; i++) {
    const data = message(host);
    client.send(Uint8Array.of(42));
    await data;
  }
  const ended = once(host, "close"), stopped = once(client, "close");
  client.send(Uint8Array.of(42));
  assert.equal((await ended)[0].code, 1013);
  assert.equal((await stopped)[0].code, 1013);
  assert.equal((await status("v2/host/" + a)).code, 503);
  const newcomer = await publish(socket, b);
  await connect(socket, newcomer.host, b, 1);
});

test("busy-room denials protect other rooms and lift as peers leave", { timeout }, async (t) => {
  const { socket, status } = await start(t, {
    SHARD_CREDITS: 2_400, ROOM_SOFT_CREDITS: 160, REBALANCE_CREDITS: 0,
  });
  const { host } = await publish(socket, a);
  const client = await connect(socket, host, a, 1);
  const other = await publish(socket, b);
  const peer = await connect(socket, other.host, b, 1);
  const third = await publish(socket, c);
  // 100 credits for opens plus 2,120 messages. At 2,220, the 180
  // credits left exactly cover half of the 360-credit target (2×160 + 40).
  // After the denied frame and retry, peer traffic and a new pair, the
  // recovered room still has room to reconnect above the 61-credit floor.
  const upstream = message(host);
  client.send(Uint8Array.of(42));
  await upstream;
  for (let i = 0; i < 2_119; i++) {
    const data = message(client);
    host.send(Uint8Array.of(0, 0, 1, 42));
    await data;
  }
  const ended = once(host, "close"), stopped = once(client, "close");
  client.send(Uint8Array.of(42));
  assert.equal((await ended)[0].code, 1013);
  assert.equal((await stopped)[0].code, 1013);
  const busy = await status("v2/host/" + a);
  assert.equal(busy.code, 503);
  assert.equal(busy.after, 5);
  const good = message(other.host);
  peer.send(Uint8Array.of(42));
  assert.deepEqual(await good, Buffer.from([0, 0, 1, 42]));
  const newcomer = await publish(socket, d);
  const newPeer = await connect(socket, newcomer.host, d, 1);
  const received = message(newcomer.host);
  newPeer.send(Uint8Array.of(42));
  assert.deepEqual(await received, Buffer.from([0, 0, 1, 42]));
  for (const [publisher, receiver] of [
    [other.host, peer], [newcomer.host, newPeer], [third.host, third.host],
  ]) {
    const retired = once(receiver, "close");
    publisher.close();
    await retired;
  }
  // All of these operations stay on the same UTC day with no reserve grant.
  const recovered = await publish(socket, a);
  const resumed = await connect(socket, recovered.host, a, 1);
  const reply = message(resumed);
  recovered.host.send(Uint8Array.of(0, 0, 1, 43));
  assert.deepEqual(await reply, Buffer.from([43]));
});

test("a busy room can refill from the reserve before the usual watermark", { timeout }, async (t) => {
  const { socket, json } = await start(t, {
    SHARD_CREDITS: 200, ROOM_SOFT_CREDITS: 80,
    REBALANCE_CREDITS: 60, REBALANCE_CHUNK_CREDITS: 40,
  });
  const { host } = await publish(socket, a);
  const client = await connect(socket, host, a, 1);
  await publish(socket, b);
  await publish(socket, c);
  // 80 used by opens. By 175, a message would invade the fair reserve
  // while the shard is still below the 90% refill watermark.
  for (let i = 0; i < 95; i++) {
    const data = message(client);
    host.send(Uint8Array.of(0, 0, 1, 42));
    await data;
  }
  const shard = await json("inspect/shard-00");
  assert.equal(shard.daily.seq, 1);
  assert.equal(shard.cap, 240);
});

test("host close settles actual usage and a live epoch survives midnight", { timeout }, async (t) => {
  // One pair, a message, another pair and one more message cost 82 credits.
  const { socket, json } = await start(t);
  const first = await publish(socket, a);
  const client = await connect(socket, first.host, a, 1);
  const data = message(first.host);
  client.send(Uint8Array.of(42));
  await data;
  const offline = once(client, "close");
  first.host.close();
  assert.equal((await offline)[0].code, 1001);
  const { rows: [row], daily } = await json("inspect/shard-00");
  assert.equal(row.used, 41);
  assert.equal(daily.used, 41);
  // Storage retains v1's millisecond range while the host sees the compact u32.
  assert.equal(row.epoch, daily.day * dayMs + 1);
  assert.equal(first.epoch, daily.day * epochsPerDay + 1);
  const second = await publish(socket, a);
  assert.equal(second.epoch, first.epoch + 1);
  const current = await connect(socket, second.host, a, 1);
  const last = message(current);
  second.host.send(Uint8Array.of(0, 0, 1, 42));
  await last;
  await json("tick/10000");
  const next = message(second.host);
  current.send(Uint8Array.of(43));
  assert.deepEqual(await next, Buffer.from([0, 0, 1, 43]));
  const { rows } = await json("inspect/shard-00");
  assert.equal(rows.length, 1);
  assert.equal(rows[0].epoch, row.epoch + 1);
  const retired = once(current, "close");
  second.host.close();
  assert.equal((await retired)[0].code, 1001);
  const third = await publish(socket, a);
  assert.equal(third.epoch, (daily.day + 1) * epochsPerDay + 1);
});

test("one room forwards over 6,000 messages and keeps its debit through a restart and rollback", { timeout }, async (t) => {
  const messageCount = 6_001;
  const original = await start(t);
  const { host } = await publish(original.socket, a);
  const client = await connect(original.socket, host, a, 1);
  const payload = Uint8Array.of(0, 0, 1, 42);
  const delivered = new Promise((resolve, reject) => {
    let received = 0;
    client.addEventListener("close", ({ code }) => {
      reject(new Error(`room closed with ${code} after ${received} messages`));
    }, { once: true });
    client.addEventListener("message", () => {
      if (++received === messageCount) resolve();
    });
  });
  for (let i = 0; i < messageCount; i++) host.send(payload);
  await delivered;
  const closed = once(client, "close");
  host.close();
  assert.equal((await closed)[0].code, 1001);
  const before = await original.json("inspect/shard-00");
  assert.equal(before.daily.used, messageCount + 40);
  assert.equal(before.rows[0].used, before.daily.used);
  await original.stop();

  const rollback = await start(t, {}, original.dir, true);
  assert.equal((await rollback.status("host/" + a)).code, 429);
  const allowed = rollback.socket("host/" + b);
  assert.equal(await message(allowed), "ready");
  const ended = once(allowed, "close");
  allowed.close();
  await ended;
  const rolledBack = await rollback.json("inspect/shard-00");
  assert.equal(rolledBack.daily.used, before.daily.used + 20);
  assert.deepEqual(rolledBack.rows.find((row) => row.pin === a), before.rows[0]);
  await rollback.stop();

  const restarted = await start(t, {}, original.dir);
  const republished = await publish(restarted.socket, a);
  const retired = once(republished.host, "close");
  republished.host.close();
  await retired;
  const after = await restarted.json("inspect/shard-00");
  const room = after.rows.find((row) => row.pin === a);
  assert.equal(after.daily.used, rolledBack.daily.used + 20);
  assert.equal(room.used, before.rows[0].used + 20);
  assert.equal(room.epoch, before.rows[0].epoch + 1);
});

test("coarse grants replay idempotently and an exhausted reserve is negatively cached", { timeout }, async (t) => {
  // 40/44 crosses 90%. Reserve funds one 20-credit RPC and one 40-credit grant.
  const { socket, json, get } = await start(t, {
    SHARD_CREDITS: 44, REBALANCE_CREDITS: 60, REBALANCE_CHUNK_CREDITS: 40,
  });
  const { host } = await publish(socket, a);
  const client = await connect(socket, host, a, 1);
  assert.equal((await json("inspect/shard-00")).cap, 84);
  assert.deepEqual(await json("grant/shard-00/1"), { seq: 1, credits: 40 });
  assert.equal((await get("grant/shard-00/3")).status, 409);
  await publish(socket, b);
  await publish(socket, c); // 80/84 triggers a denied refill.
  assert.equal((await json("inspect/shard-00")).daily.exhausted, true);
  for (let i = 0; i < 4; i++) {
    const good = message(client);
    host.send(Uint8Array.of(0, 0, 1, i));
    await good;
  }
  const ended = once(host, "close");
  host.send(Uint8Array.of(0, 0, 1, 42));
  assert.equal((await ended)[0].code, 1013);
  // Initial grant + replay + skipped sequence + one denial, no per-frame RPCs.
  const pool = await json("inspect/relay-rebalance-v1");
  assert.equal(pool.grants, 4);
  assert.equal(pool.daily.used, 60);
});

test("invalid ceilings fail closed and cannot inflate the free plan", { timeout }, async (t) => {
  const { status, json } = await start(t, { SHARD_CREDITS: 999999, ROOM_SOFT_CREDITS: "bad" });
  assert.equal((await status("v2/host/" + a)).code, 429);
  assert.equal((await json("inspect/shard-00")).cap, 100_000);
});

test("same-day v1 to v2 to v1 preserves existing and new shard ledgers", { timeout }, async (t) => {
  // The old shard crosses 100 credits during v2. The reserve covers one
  // 60-credit grant and its 20-credit RPC. The new shard needs no grant.
  const limits = { SHARD_CREDITS: 100, REBALANCE_CREDITS: 80, REBALANCE_CHUNK_CREDITS: 60 };
  const original = await start(t, limits, undefined, true);
  const publisher = original.socket("host/" + a);
  assert.equal(await message(publisher), "ready");
  const receiver = original.socket("client/" + a);
  const ticket = await message(publisher, receiver);
  const tunnel = original.socket("accept/" + a + "/" + ticket);
  await once(tunnel, "open");
  const packet = message(tunnel);
  receiver.send(Uint8Array.of(1));
  assert.deepEqual(await packet, Buffer.from([1]));
  const retired = once(publisher, "close");
  publisher.close();
  await retired;
  const originalShard = await original.json("inspect/shard-00");
  // One host, a prepaid client/accept pair and one message.
  assert.equal(originalShard.daily.used, 61);
  assert.equal(originalShard.rows[0].used, 61);
  const baseEpoch = originalShard.daily.day * dayMs;
  assert.equal(originalShard.rows[0].epoch, baseEpoch + 1);
  await original.stop();

  const v2 = await start(t, limits, original.dir);
  const cases = [
    ["shard-00", a, 103, 160, 2],
    ["shard-01", shards[1][0], 42, 100, 1],
  ];
  for (const [shard, pin, used] of cases) {
    const { host } = await publish(v2.socket, pin);
    const client = await connect(v2.socket, host, pin, 1);
    const request = message(host);
    client.send(Uint8Array.of(1));
    assert.deepEqual(await request, Buffer.from([0, 0, 1, 1]));
    const response = message(client);
    host.send(Uint8Array.of(0, 0, 1, 2));
    assert.deepEqual(await response, Buffer.from([2]));
    const closed = once(client, "close");
    host.close();
    assert.equal((await closed)[0].code, 1001);
    const snapshot = await v2.json("inspect/" + shard);
    assert.equal(snapshot.daily.used, used);
    assert.equal(snapshot.rows[0].used, used);
  }
  await v2.stop();

  const rollback = await start(t, limits, original.dir, true);
  for (const [shard, pin, used, cap, generation] of cases) {
    const host = rollback.socket("host/" + pin);
    assert.equal(await message(host), "ready");
    const active = await rollback.json("inspect/" + shard);
    assert.equal(active.cap, cap);
    assert.equal(active.daily.base, limits.SHARD_CREDITS);
    assert.equal(active.daily.seq, Number(shard === "shard-00"));
    assert.equal(active.daily.exhausted, false);
    assert.equal(active.rows[0].epoch, baseEpoch + generation);
    assert.equal(active.daily.pending[pin][0], baseEpoch + generation + 1);
    const pong = message(host);
    host.send("ping");
    assert.equal(await pong, "pong");
    const closed = once(host, "close");
    host.close();
    await closed;
    const settled = await rollback.json("inspect/" + shard);
    assert.equal(settled.daily.used, used + 21); // v1 open and ping.
    assert.equal(settled.rows[0].used, used + 21);
    assert.equal(settled.rows[0].epoch, baseEpoch + generation + 1);
    assert.deepEqual(settled.daily.pending, {});
  }
  await rollback.stop();
});

test("a crashed v1 registration keeps its reserved credits and epoch through v2", { timeout }, async (t) => {
  const original = await start(t, {}, undefined, true);
  const host = original.socket("host/" + a);
  assert.equal(await message(host), "ready");
  const before = await original.json("inspect/shard-00");
  assert.equal(before.daily.used, 1_000);
  assert.deepEqual(before.rows, []);
  const [epoch, reserved] = before.daily.pending[a];
  assert.equal(reserved, 500);
  await original.stop(); // No close callback: v1 has only its KV reservation.
  const v2 = await start(t, {}, original.dir);
  const resumed = await publish(v2.socket, a);
  assert.equal(resumed.epoch, before.daily.day * epochsPerDay + 2);
  const closed = once(resumed.host, "close");
  resumed.host.close();
  await closed;
  const after = await v2.json("inspect/shard-00");
  assert.equal(after.daily.used, before.daily.used + 20);
  assert.deepEqual(after.daily.pending, {});
  assert.equal(after.rows[0].epoch, epoch + 1);
  assert.equal(after.rows[0].used, reserved + 20);
  await v2.stop();
});

test("an unreadable same-day shard preserves its debit and rejects admission", { timeout }, async (t) => {
  const original = await start(t, {}, undefined, true);
  const host = original.socket("host/" + a);
  assert.equal(await message(host), "ready");
  const closed = once(host, "close");
  host.close();
  await closed;
  const damaged = await original.json("drop-base/shard-00");
  assert.equal(damaged.used, 20);
  const other = original.socket("host/" + shards[1][0]);
  assert.equal(await message(other), "ready");
  const retired = once(other, "close");
  other.close();
  await retired;
  const intact = await original.json("bad-room/shard-01");
  await original.stop();
  const resumed = await start(t, {}, original.dir);
  assert.equal((await resumed.status("v2/host/" + a)).code, 503);
  assert.deepEqual((await resumed.json("inspect/shard-00")).daily, damaged);
  assert.equal((await resumed.status("v2/host/" + shards[1][0])).code, 503);
  const rejected = await resumed.json("inspect/shard-01");
  assert.deepEqual(rejected.daily, intact);
  assert.equal(rejected.rows[0].used, 200_001);
  await resumed.json("tick/10000");
  await publish(resumed.socket, a);
  await resumed.stop();
});

test("a zero base still lets a previously funded shard refill as in v1", { timeout }, async (t) => {
  // 40 of 44 triggers the first grant. The reserve covers two 40-credit
  // grants and two 20-credit RPCs across the configuration change.
  const limits = { SHARD_CREDITS: 44, REBALANCE_CREDITS: 120, REBALANCE_CHUNK_CREDITS: 40 };
  const original = await start(t, limits);
  for (const pin of [a, b]) {
    const { host } = await publish(original.socket, pin);
    const ended = once(host, "close");
    host.close();
    await ended;
  }
  const before = await original.json("inspect/shard-00");
  assert.equal(before.daily.cap, 84);
  assert.equal(before.daily.used, 40);
  await original.stop();
  const resumed = await start(t, { ...limits, SHARD_CREDITS: 0 }, original.dir);
  await publish(resumed.socket, c);
  const after = await resumed.json("inspect/shard-00");
  assert.equal(after.daily.base, 0);
  assert.equal(after.daily.seq, 2);
  assert.equal(after.daily.cap, 80);
  assert.equal((await resumed.status("v2/host/" + shards[1][0])).code, 429);
  await resumed.stop();
});

test("a same-day restart applies a lowered base to the retained ledger", { timeout }, async (t) => {
  // SIGKILL drops the live host, leaving its 1,000-credit reservation in KV.
  const initial = await start(t, { SHARD_CREDITS: 2_000, REBALANCE_CREDITS: 0 });
  await publish(initial.socket, a);
  const before = await initial.json("inspect/shard-00");
  assert.equal(before.daily.used, 1_000);
  await initial.stop();
  const resumed = await start(t, { SHARD_CREDITS: 1_000, REBALANCE_CREDITS: 0 }, initial.dir);
  assert.equal((await resumed.status("v2/host/" + a)).code, 429);
  const after = await resumed.json("inspect/shard-00");
  assert.equal(after.daily.day, before.daily.day);
  assert.equal(after.cap, 1_000);
  assert.equal(after.daily.used, before.daily.used);
  await resumed.stop();
});

test("a lost refill reply retries the same sequence without poisoning the edge", { timeout }, async (t) => {
  // 20/25 is below 90%, but the next 20-credit admission requires a grant.
  const { socket, status, json } = await start(t, {
    SHARD_CREDITS: 25, REBALANCE_CREDITS: 60, REBALANCE_CHUNK_CREDITS: 40,
    LOSE_FIRST_GRANT: 1,
  });
  const { host } = await publish(socket, a);
  const failure = await status("v2/client/" + a);
  assert.equal(failure.code, 503);
  assert.equal(failure.after, 5);
  assert.equal(failure.headers["x-relay-scope"], undefined);
  assert.equal(failure.headers["cache-control"], "no-store");
  await json("tick/4999");
  const cooling = await status("v2/client/" + a);
  assert.equal(cooling.code, 503);
  assert.equal(cooling.after, 1);
  assert.equal(cooling.headers["x-relay-scope"], undefined);
  assert.equal(cooling.headers["cache-control"], "no-store");
  assert.equal((await json("inspect/relay-rebalance-v1")).grants, 1);
  await json("tick/1");
  await connect(socket, host, a, 1);
  assert.equal(await json("calls"), 4);
  const shard = await json("inspect/shard-00");
  assert.equal(shard.daily.cap - shard.daily.base, 40);
  assert.equal(shard.daily.seq, 1);
  assert.equal(shard.cap, 65);
  const pool = await json("inspect/relay-rebalance-v1");
  assert.equal(pool.daily.used, 60);
  assert.equal(pool.grants, 2);
});

test("SQLite write exhaustion closes one shard independently of credits", { timeout }, async (t) => {
  // Day initialization + shard reservation + one room upsert consume three writes.
  const { socket, status, json } = await start(t, { SHARD_WRITES: 3 });
  await publish(socket, a);
  const denied = await status("v2/host/" + b);
  assert.equal(denied.code, 429);
  assert.equal(denied.headers["x-relay-scope"], undefined);
  assert.equal((await status("v2/host/" + c)).code, 429);
  assert.equal(await json("calls"), 2);
  const { daily, rows, cap } = await json("inspect/shard-00");
  assert.equal(daily.writes, 3);
  assert.ok(daily.used < cap);
  assert.deepEqual(rows.map((r) => r.pin), [a]);
  await publish(socket, shards[1][0]);
  await json("tick/10000");
  // Deleting yesterday's room takes the write that would fund today's upsert.
  assert.equal((await status("v2/host/" + b)).code, 429);
  assert.deepEqual((await json("inspect/shard-00")).rows, []);
});

test("1,000 deterministic rooms use all sixteen isolated ledgers", { timeout: timeout * 4 }, async (t) => {
  const { socket, json } = await start(t);
  // Keep only one wave of sixteen pairs alive to bound CI file descriptors.
  for (let i = 0; i < pins.length; i += shards.length) {
    await Promise.all(pins.slice(i, i + shards.length).map(async (pin) => {
      const { host } = await publish(socket, pin);
      const client = await connect(socket, host, pin, 1);
      const received = message(host);
      client.send(Buffer.from(pin));
      assert.deepEqual((await received).subarray(3), Buffer.from(pin));
      const closed = once(client, "close");
      host.close();
      assert.equal((await closed)[0].code, 1001);
    }));
  }
  assert.equal(await json("calls"), 2 * pins.length);
  for (const [index, expected] of shards.entries()) {
    const { rows, daily } = await json("inspect/shard-" + String(index).padStart(2, "0"));
    assert.ok(expected.length > 0);
    assert.deepEqual(rows.map((row) => row.pin).sort(), [...expected].sort());
    assert.ok(rows.every((row) => row.used === 41)); // Two opens and one message.
    assert.ok(daily.used >= 41 * expected.length && daily.used < 41 * expected.length + 1_000);
  }
});
