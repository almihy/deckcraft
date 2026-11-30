// Throwaway relay for the live-editing proof (not part of the app): one WebSocket session that
// numbers every batch in arrival order and sends it to everyone, the sender included, plus a
// static file server for the browser build. A new client gets its id and every batch so far
// (all clients start from the same sample deck).
//
//   node proof/relay.mjs <web dir> [port=8791]
//   http://127.0.0.1:8791/two.html       two editors side by side (A and B)
//   GET /hold, /release                   queue batches, then order the queue in arrival order
//   GET /state                            sequence, clients, queue;  GET /reset  forget the log
import { createServer } from "node:http";
import { createReadStream, existsSync, statSync } from "node:fs";
import { createRequire } from "node:module";
import { extname, join, normalize } from "node:path";
import { fileURLToPath } from "node:url";

const require = createRequire("G:/Software Development/arqiflow/web/package.json");
const { WebSocketServer } = require("ws");

const [webDir, portArg] = process.argv.slice(2);
const port = Number(portArg || 8791);
const proofDir = fileURLToPath(new URL(".", import.meta.url));
const types = { ".html": "text/html", ".js": "text/javascript", ".wasm": "application/wasm", ".png": "image/png", ".json": "application/json" };

let log = [];
let held = false;
let queue = [];
let nextClient = 0;
const clients = new Map();

function order(client, msg) {
  const a = { t: "accepted", seq: log.length + 1, client, id: msg.id, changes: msg.changes };
  log.push(a);
  const ops = msg.changes.map((c) => c.op + (c.prop ? ":" + c.prop : "")).join(", ");
  console.log(`#${a.seq} from ${client} batch ${msg.id}: ${ops}`);
  const text = JSON.stringify(a);
  for (const ws of clients.keys()) if (ws.readyState === 1) ws.send(text);
}

const http = createServer((req, res) => {
  const url = new URL(req.url, "http://x");
  const json = (v) => { res.writeHead(200, { "content-type": "application/json", "access-control-allow-origin": "*" }); res.end(JSON.stringify(v)); };
  if (url.pathname === "/hold") { held = true; return json({ held }); }
  if (url.pathname === "/release") {
    held = false;
    const q = queue; queue = [];
    for (const [client, msg] of q) order(client, msg);
    return json({ released: q.length, seq: log.length });
  }
  if (url.pathname === "/state") return json({ seq: log.length, held, queued: queue.length, clients: [...clients.values()] });
  if (url.pathname === "/reset") { log = []; queue = []; nextClient = 0; return json({ reset: true }); }
  const rel = normalize(decodeURIComponent(url.pathname)).replace(/^[\/]+/, "") || "two.html";
  const file = [join(proofDir, rel), join(webDir, rel)].find((f) => existsSync(f) && statSync(f).isFile());
  if (!file) { res.writeHead(404); return res.end("not found"); }
  res.writeHead(200, { "content-type": types[extname(file)] || "application/octet-stream", "cache-control": "no-store" });
  createReadStream(file).pipe(res);
});

const wss = new WebSocketServer({ server: http });
wss.on("connection", (ws) => {
  const client = ++nextClient;
  clients.set(ws, client);
  console.log(`client ${client} joined (${log.length} batches to catch up)`);
  ws.send(JSON.stringify({ t: "welcome", client, log }));
  ws.on("message", (data) => {
    let msg;
    try { msg = JSON.parse(String(data)); } catch { return; }
    if (msg.t !== "batch") return;
    if (held) { queue.push([client, msg]); console.log(`(held) batch ${msg.id} from ${client}`); }
    else order(client, msg);
  });
  ws.on("close", () => { clients.delete(ws); console.log(`client ${client} left`); });
});
http.listen(port, "127.0.0.1", () => console.log(`relay on http://127.0.0.1:${port} (web: ${webDir})`));
