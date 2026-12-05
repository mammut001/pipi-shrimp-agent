#!/usr/bin/env node
/**
 * Development bridge: run the desktop UI in a plain browser (`pnpm dev`) against the real CLI core.
 *
 *   node tools/dev/core-bridge.mjs          # then open http://127.0.0.1:5173
 *
 * Spawns `pipishrimp serve` (PIPISHRIMP_BIN, else src-tauri/target/debug/pipishrimp, else the one on
 * PATH) and relays JSON-RPC: POST /rpc and /respond, server-sent events on /events. POST /cli runs
 * the same allowlisted subcommands as the Tauri `cli_run` command (keep the two lists in step);
 * POST /plugin-install stands in for the Tauri `plugin_install` command (the page asks instead of a
 * native dialog).
 * Listens on 127.0.0.1 only.
 */
import { spawn, execFile } from 'node:child_process';
import { existsSync } from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import readline from 'node:readline';

const PORT = Number(process.env.CORE_BRIDGE_PORT || 4317);
const local = path.resolve('src-tauri/target/debug/pipishrimp');
const BIN = process.env.PIPISHRIMP_BIN || (existsSync(local) ? local : 'pipishrimp');

/** Same rule as `cli_allowed` in src-tauri/src/commands.rs. */
export function allowed(args) {
  const [a, b, c] = args;
  return (
    (a === 'config' && b === 'export' && args.length === 2) ||
    (a === 'config' && b === 'set' && c === 'model' && args.length === 4) ||
    (a === 'context' && (args.length === 1 || (b === '--prompt' && args.length === 2))) ||
    (a === 'plugin' && (b === 'list' || b === 'commands') && args.length === 2) ||
    (a === 'plugin' && b === 'expand' && args.length === 3 && String(c).startsWith('/')) ||
    (a === 'pricing' && b === 'export' && args.length === 2)
  );
}

/** Same rules as `plugin_name_ok` / `summary_version` in src-tauri/src/commands.rs. */
const pluginName = (s) => typeof s === 'string' && /^[a-z0-9][a-z0-9-]{0,63}$/.test(s);
const versionOk = (s) => typeof s === 'string' && /^[A-Za-z0-9.+-]{1,64}$/.test(s);

function run(args, timeout) {
  return new Promise((resolve) =>
    execFile(BIN, args, { timeout }, (err, stdout, stderr) =>
      resolve({ code: err ? (typeof err.code === 'number' ? err.code : -1) : 0, stdout, stderr }),
    ),
  );
}

/** `{name}`: the CLI's summary and version. `{name, version}`: install exactly that version. */
async function pluginInstall(b) {
  if (!pluginName(b.name)) return { ok: false, error: 'not a plugin name' };
  if (b.version === undefined) {
    const r = await run(['plugin', 'install', b.name], 120000);
    const summary = r.stdout.trim();
    const first = summary.split('\n')[0] ?? '';
    const prefix = `Install plugin "${b.name}" `;
    const version = first.startsWith(prefix) ? first.slice(prefix.length).trim() : '';
    if (r.code !== 2 || !versionOk(version)) {
      return { ok: false, error: r.stderr.trim().replace(/^error: /, '') || 'no install summary' };
    }
    return { ok: true, summary, version };
  }
  if (!versionOk(b.version)) return { installed: false, message: 'not a version' };
  const r = await run(['plugin', 'install', `${b.name}@${b.version}`, '--yes'], 120000);
  const line = r.stdout.split('\n').find((l) => l.startsWith('installed '));
  return r.code === 0
    ? { installed: true, message: line ?? 'installed' }
    : { installed: false, message: r.stderr.trim() || r.stdout.trim() };
}

let core = null;
let nextId = 1;
const pending = new Map();
const clients = new Set();

function broadcast(kind, payload) {
  const line = `data: ${JSON.stringify({ kind, payload })}\n\n`;
  for (const res of clients) res.write(line);
}

function startCore() {
  if (core) return;
  core = spawn(BIN, ['serve'], { stdio: ['pipe', 'pipe', 'inherit'] });
  readline.createInterface({ input: core.stdout }).on('line', (line) => {
    let msg;
    try {
      msg = JSON.parse(line);
    } catch {
      return;
    }
    if (msg.method === 'event') broadcast('event', msg.params);
    else if (msg.method === 'events.lagged') broadcast('event', { type: 'events_lagged', ...msg.params });
    else if (msg.method) broadcast('request', msg);
    else if (pending.has(msg.id)) {
      pending.get(msg.id)(msg);
      pending.delete(msg.id);
    }
  });
  core.on('exit', (code) => {
    core = null;
    for (const done of pending.values()) done({ error: { code: -32603, message: 'core exited' } });
    pending.clear();
    broadcast('exit', { code });
  });
}

function send(obj) {
  core.stdin.write(`${JSON.stringify({ jsonrpc: '2.0', ...obj })}\n`);
}

function body(req) {
  return new Promise((resolve) => {
    let data = '';
    req.on('data', (c) => (data += c));
    req.on('end', () => resolve(data ? JSON.parse(data) : {}));
  });
}

http
  .createServer(async (req, res) => {
    res.setHeader('access-control-allow-origin', '*');
    res.setHeader('access-control-allow-headers', 'content-type');
    if (req.method === 'OPTIONS') return res.end();
    const json = (v) => {
      res.setHeader('content-type', 'application/json');
      res.end(JSON.stringify(v));
    };
    if (req.url === '/events') {
      res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache' });
      clients.add(res);
      req.on('close', () => clients.delete(res));
      return;
    }
    const b = await body(req);
    switch (req.url) {
      case '/start':
        startCore();
        return json({});
      case '/stop':
        core?.kill();
        return json({});
      case '/rpc': {
        startCore();
        const id = nextId++;
        const reply = await new Promise((resolve) => {
          pending.set(id, resolve);
          send({ id, method: b.method, params: b.params });
        });
        return json({ result: reply.result, error: reply.error });
      }
      case '/respond':
        if (core) send({ id: b.id, ...(b.error ? { error: b.error } : { result: b.result ?? null }) });
        return json({});
      case '/cli': {
        const args = Array.isArray(b.args) ? b.args.map(String) : [];
        if (!allowed(args)) return json({ ok: false, stdout: '', stderr: 'not allowed' });
        execFile(BIN, args, { cwd: b.cwd || undefined, timeout: 20000 }, (err, stdout, stderr) =>
          json({ ok: !err, stdout, stderr }),
        );
        return;
      }
      case '/plugin-install':
        return json(await pluginInstall(b));
      default:
        res.statusCode = 404;
        return res.end();
    }
  })
  .listen(PORT, '127.0.0.1', () => console.log(`core bridge on http://127.0.0.1:${PORT} using ${BIN}`));
