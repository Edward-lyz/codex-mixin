// Public v2 WebSocket ferry. TLS and HTTP/2 between the paired peers remain opaque.
// No request URLs, IPs, frame contents, tickets or device identifiers are logged.
'use strict';
const { readFileSync } = require('node:fs');
const { createServer } = require('node:https');
const { join } = require('node:path');
const { WebSocketServer, WebSocket } = require('ws');

const credentials = process.env.CREDENTIALS_DIRECTORY;
const budget = process.env.RELAY_BUDGET_FILE || '/run/mixin-relay-budget/status';
const port = Number(process.env.RELAY_PORT || 80);
const address = process.env.RELAY_BIND || '127.0.0.1';
const DAY = 86400000;
// Match the backup's five-second offline cache. A conflict can clear sooner
// than the next ping when the previous publisher is already disconnecting.
const RETRY_SECONDS = 5;
const FRAME = 1 << 20; // Same limits and network byte order as the Worker and Rust mux.
const BATCH = 0x10, DATA = 0, OPEN = 1, CLOSE = 2, READY = 3, END = 0xffffffff;
const MAX_RECORDS = 64, MAX_CLIENTS = 16;
const MAX_PENDING = 4 * FRAME; // One H2 stream window per slow reader.
// The service has 1 GiB total RSS. Bound all retained writes to a quarter
// of it, with extra room for TLS, fragmented input and WebSocket state.
const MAX_QUEUED = 256 * FRAME;
let queued = 0;
const rooms = new Map();
const ws = new WebSocketServer({ noServer: true, perMessageDeflate: false, maxPayload: FRAME });
const server = createServer({
  cert: readFileSync(join(credentials, 'chain')),
  key: readFileSync(join(credentials, 'key')),
  minVersion: 'TLSv1.2', handshakeTimeout: 10000, headersTimeout: 10000,
  requestTimeout: 15000, maxHeaderSize: 8192,
});
// Bound handshakes and buffers independently of the daily egress quota.
server.maxConnections = 4096;
server.maxRequestsPerSocket = 1;
server.on('request', (req, res) => {
  const code = req.method === 'GET' && req.url === '/_mixin/health' ? (admission || 204) : 404;
  res.writeHead(code, { 'Cache-Control': 'no-store', Connection: 'close' }).end();
});

// Only fixed categories reach journald, at most once per heartbeat period.
let handshakes = {};
function reject(socket, status, wait, reason = status) {
  handshakes[reason] = (handshakes[reason] ?? 0) + 1;
  const retry = wait ? 'Retry-After: ' + wait + '\r\n' : '';
  socket.end('HTTP/1.1 ' + status + ' Unavailable\r\nConnection: close\r\n' +
    'Cache-Control: no-store\r\nContent-Length: 0\r\n' + retry + '\r\n');
}

function send(peer, bytes) {
  if (!peer || peer.readyState !== WebSocket.OPEN) return;
  if (peer.bufferedAmount + bytes.length > MAX_PENDING) return peer.terminate();
  // A tiny slice of a large BATCH must not pin the whole backing store.
  const payload = bytes.buffer.byteLength > FRAME / 2 && bytes.length < bytes.buffer.byteLength / 2
    ? Buffer.from(bytes) : bytes;
  if (queued + payload.length > MAX_QUEUED) {
    let slowest = peer;
    for (const socket of ws.clients) {
      if (socket.bufferedAmount > slowest.bufferedAmount) slowest = socket;
    }
    slowest.terminate();
    // Never silently drop a TLS record on the overflowing stream.
    if (peer !== slowest) peer.terminate();
    return;
  }
  queued += payload.length;
  peer.send(payload, { binary: true }, error => {
    queued -= payload.length;
    if (error) peer.terminate();
  });
}

function notify(room, op, slot, bytes) {
  const packet = Buffer.allocUnsafe(3 + (bytes?.length || 0));
  packet[0] = op;
  packet.writeUInt16BE(slot, 1);
  if (bytes) bytes.copy(packet, 3);
  send(room.host, packet);
}

function deliver(room, slot, payload) {
  const client = room.clients.get(slot);
  if (!client) return;
  if (payload) return send(client, payload);
  room.clients.delete(slot);
  client.close(1000);
}

// Validate the entire batch before delivering any record to a peer.
function route(room, bytes) {
  const op = bytes[0];
  if (op !== BATCH) {
    if (bytes.length < 3 || (op !== CLOSE && op !== DATA) ||
        (op === CLOSE) !== (bytes.length === 3)) return false;
    const slot = bytes.readUInt16BE(1);
    if (!slot) return false;
    deliver(room, slot, op === CLOSE ? null : bytes.subarray(3));
    return true;
  }
  const records = [];
  for (let pos = 1; pos < bytes.length;) {
    if (records.length >= MAX_RECORDS || pos + 6 > bytes.length) return false;
    const slot = bytes.readUInt16BE(pos);
    const len = bytes.readUInt32BE(pos + 2);
    pos += 6;
    if (!slot || !len || (len !== END && pos + len > bytes.length)) return false;
    records.push([slot, len === END ? null : bytes.subarray(pos, pos + len)]);
    if (len !== END) pos += len;
  }
  for (const [slot, payload] of records) deliver(room, slot, payload);
  return records.length > 0;
}

let epoch = 0;
function register(pin, host) {
  const room = { host, clients: new Map(), slot: 0 };
  rooms.set(pin, room);
  const ready = Buffer.alloc(5);
  ready[0] = READY;
  ready.writeUInt32BE(++epoch >>> 0, 1);
  send(host, ready);
  host.on('message', (bytes, binary) => {
    if (!binary || !route(room, bytes)) host.terminate();
  });
  host.once('close', () => {
    if (rooms.get(pin) === room) rooms.delete(pin);
    for (const peer of room.clients.values()) peer.terminate();
    room.clients.clear();
  });
}

function attach(room, client) {
  do { room.slot = room.slot % 65535 + 1; } while (room.clients.has(room.slot));
  const slot = room.slot;
  room.clients.set(slot, client);
  notify(room, OPEN, slot);
  client.on('message', (bytes, binary) => {
    if (room.clients.get(slot) !== client) return;
    if (!binary || !bytes.length) return client.terminate();
    notify(room, DATA, slot, bytes);
  });
  client.once('close', () => {
    if (room.clients.get(slot) !== client) return;
    room.clients.delete(slot);
    notify(room, CLOSE, slot);
  });
}

let admission = 503;
server.on('upgrade', (req, socket, head) => {
  socket.on('error', () => socket.destroy());
  const path = /^\/_mixin\/v2\/(host|client)\/([A-Za-z0-9_-]{43})$/.exec(req.url);
  if (!path || req.method !== 'GET' || req.headers.origin !== undefined ||
      req.headers.authorization !== undefined || req.headers['sec-websocket-protocol'] !== undefined)
    return reject(socket, 404);
  if (admission) return reject(socket, admission,
    admission === 429 ? Math.ceil((DAY - Date.now() % DAY) / 1000) : RETRY_SECONDS,
    admission === 429 ? 'budget429' : 'meter503');
  const [, role, pin] = path;
  const room = rooms.get(pin);
  if (role === 'host') {
    if (room) return reject(socket, 409, RETRY_SECONDS);
    // Leave most sockets for receivers even during a registration burst.
    if (rooms.size >= server.maxConnections / 4)
      return reject(socket, 503, RETRY_SECONDS, 'capacity503');
  } else {
    if (!room || room.host.readyState !== WebSocket.OPEN)
      return reject(socket, 503, RETRY_SECONDS, 'offline503');
    if (room.clients.size >= MAX_CLIENTS) return reject(socket, 429, undefined, 'capacity429');
  }
  ws.handleUpgrade(req, socket, head, peer => {
    handshakes[role] = (handshakes[role] ?? 0) + 1;
    peer.on('error', () => peer.terminate());
    peer.alive = true;
    peer.on('pong', () => { peer.alive = true; });
    if (role === 'host') register(pin, peer);
    else attach(room, peer);
  });
});

// Kernel quotas remain effective if the process dies. Stop accepting traffic
// if the independent meter misses three ten-second updates. Keep a fresh
// reading across midnight until the timer atomically rotates both quotas.
function checkBudget() {
  let next = 503;
  try {
    const [time, status] = readFileSync(budget, 'utf8').trim().split(' ');
    const stamp = Number(time) * 1000, now = Date.now();
    if (stamp <= now && now - stamp <= 30000) {
      if (status === 'open') next = 0;
      if (status === 'spent' && Math.floor(stamp / DAY) === Math.floor(now / DAY)) next = 429;
    }
  } catch { /* No valid reading, no forwarding. */ }
  if (next !== admission) {
    admission = next;
    console.info('relay admission', admission || 'open');
    if (admission) for (const peer of ws.clients) peer.terminate();
  }
}
checkBudget();
setInterval(checkBudget, 1000).unref();
// Protocol ping/pong detects a missing TCP peer without application traffic.
setInterval(() => {
  if (Object.keys(handshakes).length) {
    console.info('relay handshakes', JSON.stringify(handshakes));
    handshakes = {};
  }
  for (const peer of ws.clients) {
    if (!peer.alive) peer.terminate();
    else if (peer.readyState === WebSocket.OPEN) {
      peer.alive = false;
      peer.ping();
    }
  }
}, 30000).unref();
server.listen(port, address, () => console.info('relay listening', server.address().port));
