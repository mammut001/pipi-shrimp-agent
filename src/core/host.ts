/**
 * What the app needs from wherever it runs: a transport to `pipishrimp serve`, a way to run a few
 * read-mostly `pipishrimp` subcommands (the CLI owns the provider, key and default model), a
 * folder picker and a confirmed plugin install.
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

export interface InstallResult {
  installed: boolean;
  /** `installed browser 1.0.0 -> ...`, `cancelled; nothing was installed` or the CLI's error. */
  message: string;
}

export interface Host {
  transport: CoreTransport;
  /** Runs `pipishrimp <args>` (allowlisted on the other side), in `cwd` when given. */
  cli(args: string[], cwd?: string): Promise<CliResult>;
  pickFolder(): Promise<string | null>;
  /** Yes/no question (native dialog inside Tauri). */
  confirm(message: string): Promise<boolean>;
  /**
   * `pipishrimp plugin install <name>` after the user approves the CLI's summary of what it
   * provides. Inside Tauri the shell asks (native dialog), so the webview cannot approve an install.
   */
  installPlugin(name: string): Promise<InstallResult>;
}

export const isTauri = (): boolean =>
  typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;

/** Inside Tauri only: open an http(s) or mailto link in the system browser. */
export async function openExternal(url: string): Promise<void> {
  const { invoke } = await import('@tauri-apps/api/core');
  await invoke('open_url', { url });
}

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
      installPlugin: (name) => invoke<InstallResult>('plugin_install', { name }),
    };
  } else {
    const { BridgeTransport, bridgeCli, bridgeInstallPlugin } = await import('./bridgeTransport');
    host = {
      transport: new BridgeTransport(),
      cli: bridgeCli,
      async pickFolder() {
        const p = window.prompt('Project folder (absolute path)');
        return p?.trim() || null;
      },
      confirm: async (message) => window.confirm(message),
      installPlugin: bridgeInstallPlugin,
    };
  }
  return host;
}

/** Tests inject a fake host. */
export function setHost(next: Host | null): void {
  host = next;
}
