/**
 * What the app needs from wherever it runs: a transport to `pipishrimp serve`, a way to run a few
 * read-mostly `pipishrimp` subcommands (the CLI owns the provider, key and default model) and a
 * folder picker.
 *
 * Inside Tauri everything goes through the Rust shell. In a plain browser (`pnpm dev`) it goes
 * through the dev bridge (`node tools/dev/core-bridge.mjs`), which spawns the same CLI.
 */
import type { CoreTransport } from './Transport';

export interface CliResult {
  ok: boolean;
  stdout: string;
  stderr: string;
}

export interface Host {
  transport: CoreTransport;
  /** Runs `pipishrimp <args>` (allowlisted on the other side), in `cwd` when given. */
  cli(args: string[], cwd?: string): Promise<CliResult>;
  pickFolder(): Promise<string | null>;
  /** Yes/no question (native dialog inside Tauri). */
  confirm(message: string): Promise<boolean>;
}

export const isTauri = (): boolean =>
  typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;

let host: Host | null = null;

export async function getHost(): Promise<Host> {
  if (host) return host;
  if (isTauri()) {
    const [{ invoke }, { TauriCoreTransport }] = await Promise.all([
      import('@tauri-apps/api/core'),
      import('./tauriTransport'),
    ]);
    host = {
      transport: new TauriCoreTransport(),
      cli: (args, cwd) => invoke<CliResult>('cli_run', { args, cwd: cwd ?? null }),
      async pickFolder() {
        const { open } = await import('@tauri-apps/plugin-dialog');
        const picked = await open({ directory: true, multiple: false });
        return typeof picked === 'string' ? picked : null;
      },
      async confirm(message) {
        const { ask } = await import('@tauri-apps/plugin-dialog');
        return ask(message, { kind: 'warning' });
      },
    };
  } else {
    const { BridgeTransport, bridgeCli } = await import('./bridgeTransport');
    host = {
      transport: new BridgeTransport(),
      cli: bridgeCli,
      async pickFolder() {
        const p = window.prompt('Project folder (absolute path)');
        return p?.trim() || null;
      },
      confirm: async (message) => window.confirm(message),
    };
  }
  return host;
}

/** Tests inject a fake host. */
export function setHost(next: Host | null): void {
  host = next;
}
