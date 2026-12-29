// From the repository root, after npm ci in cloudflare/relay:
// node --test tests/relay_budget.mjs. The real Worker runs under workerd
// with a temporary SQLite namespace and NO Cloudflare account credentials.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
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
const pin = () => randomBytes(32).toString("base64url");

async function start(t, limits) {
  const dir = await mkdtemp(join(tmpdir(), "mixin-budget-"));
  await copyFile(join(root, "src/index.js"), join(dir, "index.js"));
  await mkdir(join(dir, "state"));
  // Only this isolated workerd entrypoint owns the test clock. The deployed
  // module has no test URL, clock override, or path to the internal ledger.
  await writeFile(
    join(dir, "clock.js"),
    `
    import relay, { Relay } from "./index.js";
    export { Relay };
    let now = (Math.floor(Date.now()/86400000) + 2) * 86400000 - 1000;
    Date.now = () => now;
    export default {
      fetch(req, env) {
        if (new URL(req.url).pathname === "/midnight") {
          now += 1000;
          return new Response(null, {status:204});
        }
        return relay.fetch(req, env);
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
      'bindings = [(name = "ROOMS", durableObjectNamespace = (className = "Relay")),',
      bindings.join(","),
      '])), (name = "state", disk = (path = "state", writable = true))],',
      'sockets = [(name = "web", address = "127.0.0.1:0", http = (), service = "relay")]);',
    ].join("\n"),
  );
  const worker = spawn(workerd, ["serve", "test.capnp", "--control-fd=3"], {
    cwd: dir,
    stdio: ["ignore", "ignore", "inherit", "pipe"],
  });
  t.after(async () => {
    if (worker.exitCode == null && worker.signalCode == null) {
      const exited = once(worker, "exit");
      // A graceful workerd exit waits for the live WebSockets under test.
      worker.kill("SIGKILL");
      await exited;
    }
    await rm(dir, { recursive: true, force: true });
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
    const ws = new WebSocket("ws://127.0.0.1:" + port + "/_mixin/" + path);
    ws.binaryType = "arraybuffer";
    t.after(() => {
      if (ws.readyState === WebSocket.OPEN) ws.close();
    });
    return ws;
  };
  const status = (path) =>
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
          },
        },
        (res) => {
          res.resume();
          resolve({
            code: res.statusCode,
            after: Number(res.headers["retry-after"]),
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
  return { socket, status, midnight };
}

async function pair(socket, room) {
  const control = socket("host/" + room);
  assert.equal((await once(control, "message"))[0].data, "ready");
  const id = once(control, "message");
  const client = socket("client/" + room);
  const peer = socket("accept/" + room + "/" + (await id)[0].data);
  await once(peer, "open");
  return { control, client, peer };
}

test(
  "both directions share one daily block and cannot reorder or borrow from other rooms",
  { timeout: 15000 },
  async (t) => {
    const { socket, status } = await start(t, {
      ROOM_BLOCKS: 1,
      DAILY_BLOCKS: 2,
    });
    const first = pin();
    const a = await pair(socket, first);
    const b = await pair(socket, pin());
    const pong = once(a.control, "message");
    a.control.send("ping");
    assert.equal((await pong)[0].data, "pong");
    const received = [];
    const done = new Promise((resolve) => {
      a.client.addEventListener("message", (event) => {
        received.push(new Uint8Array(event.data)[0]);
        if (received.length === 198) resolve();
      });
    });
    // The legacy text ping above took one credit too.
    for (let i = 0; i < 198; i++) a.peer.send(Uint8Array.of(i));
    await done;
    assert.deepEqual(
      received,
      Array.from({ length: 198 }, (_, i) => i),
    );
    const last = once(a.peer, "message");
    a.client.send(Uint8Array.of(199));
    assert.equal(new Uint8Array((await last)[0].data)[0], 199);
    const closed = once(a.client, "close");
    a.client.send(Uint8Array.of(200));
    assert.equal((await closed)[0].code, 1013);
    assert.equal((await status("client/" + first)).code, 429);
    const ok = once(b.peer, "message");
    b.client.send(Uint8Array.of(42));
    assert.equal(new Uint8Array((await ok)[0].data)[0], 42);
    const denial = await status("host/" + pin());
    assert.equal(denial.code, 429);
    assert.ok(denial.after > 0 && denial.after <= 86400);
  },
);

test(
  "admission is global, including offline attempts; public input cannot call the counter",
  { timeout: 15000 },
  async (t) => {
    const { status, midnight } = await start(t, { DAILY_OPENS: 6 });
    assert.equal((await status("blocks")).code, 404);
    const results = await Promise.all(
      Array.from({ length: 8 }, () => status("client/" + pin())),
    );
    assert.equal(results.filter((r) => r.code === 503).length, 3);
    assert.equal(results.filter((r) => r.code === 429).length, 5);
    assert.ok(results.every((r) => r.code === 503 || r.after === 1));
    await midnight();
    assert.equal((await status("client/" + pin())).code, 503);
  },
);

test(
  "a single remaining slot cannot create a half-open tunnel",
  { timeout: 15000 },
  async (t) => {
    const { socket, status } = await start(t, { DAILY_OPENS: 4 });
    const room = pin();
    const a = await pair(socket, room);
    assert.equal((await status("client/" + room)).code, 429);
    const delivered = once(a.peer, "message");
    a.client.send(Uint8Array.of(42));
    assert.equal(new Uint8Array((await delivered)[0].data)[0], 42);
  },
);

test(
  "an open connection drops yesterday's unused credit at UTC rollover",
  { timeout: 15000 },
  async (t) => {
    const { socket, midnight } = await start(t, { DAILY_BLOCKS: 1 });
    const a = await pair(socket, pin());
    const b = await pair(socket, pin());
    const one = once(a.peer, "message");
    a.client.send(Uint8Array.of(1));
    await one;
    await midnight();
    const two = once(b.peer, "message");
    b.client.send(Uint8Array.of(2));
    await two;
    const closed = once(a.client, "close");
    a.client.send(Uint8Array.of(3));
    assert.equal((await closed)[0].code, 1013);
  },
);
