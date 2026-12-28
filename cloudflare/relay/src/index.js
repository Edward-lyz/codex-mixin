import { DurableObject } from "cloudflare:workers";

// Only socket routing metadata crosses this boundary. There is no HTTP proxy,
// target URL, database, analytics, or application credential in this Worker.
const endpoint =
  /^\/_mixin\/(host|client|accept)\/([A-Za-z0-9_-]{43})(?:\/([a-f0-9-]{36}))?$/;
const reject = (status) =>
  new Response(null, { status, headers: { "Cache-Control": "no-store" } });
export default {
  fetch(req, env) {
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
    const room = env.ROOMS.get(env.ROOMS.idFromName(match[2]));
    return room.fetch(
      "https://room.invalid/" + match[1] + "/" + (match[3] || ""),
      {
        headers: { Upgrade: "websocket" },
      },
    );
  },
};

export class Relay extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    ctx.setWebSocketAutoResponse(
      new WebSocketRequestResponsePair("ping", "pong"),
    );
  }
  socket(tag) {
    return this.ctx.getWebSockets(tag).find((ws) => ws.readyState === 1);
  }
  fetch(req) {
    const [, role, nonce] = new URL(req.url).pathname.split("/");
    const host = this.socket("host");
    if (role === "host" && host) return reject(409);
    if (role !== "host" && !host) return reject(503);
    // Keep a small bounded set per share, not an unbounded offline mailbox.
    if (role === "client" && this.ctx.getWebSockets("client").length >= 16)
      return reject(429);
    if (
      role === "accept" &&
      (!this.socket("client:" + nonce) || this.socket("accept:" + nonce))
    )
      return reject(404);
    const id = role === "client" ? crypto.randomUUID() : nonce;
    const [socket, peer] = Object.values(new WebSocketPair());
    this.ctx.acceptWebSocket(peer, [role, role + ":" + id]);
    peer.serializeAttachment({ role, id });
    if (role === "client") host.send(id);
    if (role === "host") peer.send("ready");
    return new Response(null, { status: 101, webSocket: socket });
  }
  webSocketMessage(ws, bytes) {
    const { role, id } = ws.deserializeAttachment();
    // Reject text and oversized frames. Only opaque TLS records and the initial
    // public certificate are carried over a paired socket.
    if (
      role === "host" ||
      !(bytes instanceof ArrayBuffer) ||
      bytes.byteLength > 65536
    ) {
      ws.close(1008, "invalid frame");
      return;
    }
    const other = this.socket((role === "client" ? "accept:" : "client:") + id);
    if (!other) {
      ws.close(1008, "offline");
      return;
    }
    try {
      other.send(bytes);
    } catch {
      ws.close(1011, "disconnected");
      other.close(1011, "disconnected");
    }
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
