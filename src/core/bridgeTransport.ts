/**
 * Browser transport for development: talks to `tools/dev/core-bridge.mjs`, which runs
 * `pipishrimp serve` and relays JSON-RPC over HTTP (requests) and server-sent events (events and
 * core -> client requests). Never used inside Tauri.
 */
import type { CoreExitInfo, CoreRequest, CoreWireEvent, RpcErrorBody } from './protocol';
import { CoreRpcError, type CoreTransport } from './Transport';
import type { CliResult, InstallResult } from './host';

const BASE = (import.meta.env?.VITE_CORE_BRIDGE as string | undefined) ?? 'http://127.0.0.1:4317';

async function post<T>(path: string, body: unknown): Promise<T> {
  const res = await fetch(`${BASE}${path}`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(body),
  });
  if (!res.ok) throw new Error(`core bridge ${path}: HTTP ${res.status}`);
  return (await res.json()) as T;
}

export function bridgeCli(args: string[], cwd?: string): Promise<CliResult> {
  return post<CliResult>('/cli', { args, cwd });
}

/**
 * Development stand-in for the shell's `plugin_install`: the bridge returns the CLI's summary,
 * the page asks, and the bridge installs the version that was shown.
 */
export async function bridgeInstallPlugin(name: string): Promise<InstallResult> {
  const preview = await post<{ ok: boolean; summary?: string; version?: string; error?: string }>(
    '/plugin-install',
    { name },
  );
  if (!preview.ok || !preview.summary || !preview.version) throw new Error(preview.error || 'no install summary');
  if (!window.confirm(preview.summary)) return { installed: false, message: 'cancelled; nothing was installed' };
  return post<InstallResult>('/plugin-install', { name, version: preview.version });
}

type Listener<T> = (v: T) => void;

export class BridgeTransport implements CoreTransport {
  private source: EventSource | null = null;
  private readonly events = new Set<Listener<CoreWireEvent>>();
  private readonly exits = new Set<Listener<CoreExitInfo>>();
  private readonly requests = new Set<Listener<CoreRequest>>();

  async start(): Promise<void> {
    await post('/start', {});
    if (this.source) return;
    const source = new EventSource(`${BASE}/events`);
    source.onmessage = (m) => {
      const msg = JSON.parse(m.data as string) as { kind: string; payload: unknown };
      if (msg.kind === 'event') this.events.forEach((cb) => cb(msg.payload as CoreWireEvent));
      else if (msg.kind === 'exit') this.exits.forEach((cb) => cb(msg.payload as CoreExitInfo));
      else if (msg.kind === 'request') this.requests.forEach((cb) => cb(msg.payload as CoreRequest));
    };
    this.source = source;
  }

  async request(method: string, params?: unknown): Promise<unknown> {
    const reply = await post<{ result?: unknown; error?: RpcErrorBody }>('/rpc', { method, params: params ?? null });
    if (reply.error) throw new CoreRpcError(reply.error);
    return reply.result;
  }

  async stop(): Promise<void> {
    this.source?.close();
    this.source = null;
    await post('/stop', {});
  }

  onEvent(cb: Listener<CoreWireEvent>): () => void {
    this.events.add(cb);
    return () => this.events.delete(cb);
  }

  onExit(cb: Listener<CoreExitInfo>): () => void {
    this.exits.add(cb);
    return () => this.exits.delete(cb);
  }

  onRequest(cb: Listener<CoreRequest>): () => void {
    this.requests.add(cb);
    return () => this.requests.delete(cb);
  }

  async respond(id: string | number, outcome: { result: unknown } | { error: RpcErrorBody }): Promise<void> {
    await post('/respond', { id, ...outcome });
  }
}
