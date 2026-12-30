// Run npm ci --ignore-scripts in oracle/relay first. No external network.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const entry = fileURLToPath(new URL("../oracle/relay/server.cjs", import.meta.url));
const WebSocket = createRequire(entry)("ws");

test("Oracle v2 forwards opaque batches, isolates peers and stops on budget exhaustion",
  { timeout: 20_000 }, async t => {
    const dir = await mkdtemp(join(tmpdir(), "mixin-oracle-"));
    t.after(() => rm(dir, { recursive: true, force: true }));
    execFileSync("openssl", ["req", "-newkey", "rsa:2048", "-nodes", "-x509", "-days", "1",
      "-subj", "/CN=localhost", "-addext", "subjectAltName=IP:127.0.0.1",
      "-keyout", "key", "-out", "chain"], { cwd: dir, stdio: "ignore" });
    const ca = await readFile(join(dir, "chain"));
    const meter = join(dir, "status");
    const mark = state => writeFile(meter, Math.floor(Date.now() / 1000) + " " + state);
    await mark("open");
    const proc = spawn(process.execPath, [entry], {
      cwd: dir, stdio: ["ignore", "pipe", "inherit"],
      env: { CREDENTIALS_DIRECTORY: dir, RELAY_BUDGET_FILE: meter, RELAY_PORT: "0" },
    });
    t.after(async () => {
      if (proc.exitCode === null && proc.signalCode === null) {
        const exit = once(proc, "exit");
        proc.kill();
        await exit;
      }
    });
    const lines = createInterface({ input: proc.stdout });
    let port;
    for await (const line of lines) {
      if (line.startsWith("relay listening ")) {
        port = Number(line.split(" ").at(-1));
        break;
      }
    }
    assert.ok(port);
    const pin = randomBytes(32).toString("base64url");
    const socket = role => {
      const ws = new WebSocket("wss://127.0.0.1:" + port + "/_mixin/v2/" + role + "/" + pin, { ca });
      t.after(() => { if (ws.readyState === WebSocket.OPEN) ws.terminate(); });
      return ws;
    };
    const host = socket("host");
    const [ready] = await once(host, "message");
    assert.equal(ready[0], 3);
    assert.equal(ready.length, 5);
    const conflict = socket("host");
    const [, refused] = await once(conflict, "unexpected-response");
    assert.equal(refused.statusCode, 409);
    refused.resume();
    const clients = [];
    for (const id of [1, 2]) {
      const opening = once(host, "message");
      const client = socket("client");
      clients.push(client);
      await once(client, "open");
      assert.deepEqual((await opening)[0], Buffer.from([1, 0, id]));
      client.send(Buffer.from([id]));
      assert.deepEqual((await once(host, "message"))[0], Buffer.from([0, 0, id, id]));
    }
    const received = clients.map(ws => once(ws, "message"));
    host.send(Buffer.from([16, 0,1, 0,0,0,1, 7, 0,2, 0,0,0,1, 8]));
    assert.deepEqual((await Promise.all(received)).map(([bytes]) => [...bytes]), [[7], [8]]);
    const closed = [host, ...clients].map(ws => once(ws, "close"));
    await mark("spent");
    await Promise.all(closed);
    const denied = socket("host");
    const [, response] = await once(denied, "unexpected-response");
    assert.equal(response.statusCode, 429);
    assert.ok(Number(response.headers["retry-after"]) > 0);
    response.resume();
  });
