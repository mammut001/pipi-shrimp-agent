import { useEffect, useState } from 'react';

import type { PermissionMode } from '@/core/protocol';
import { chooseModel, ensureProvider, getClient, retry, setPermissionMode, useApp } from '@/store/app';

const MODES: Array<[PermissionMode, string]> = [
  ['allow-all', 'Turbo (default): every tool runs; destructive calls are still confirmed'],
  ['ask', 'Ask: risky tools wait for your approval'],
  ['allow-read-only', 'Read-only: writes and commands are refused'],
  ['deny', 'No tools: the model can only answer in text'],
];

function Section({ title, children }: { title: string; children: React.ReactNode }) {
  return (
    <section className="space-y-2">
      <h3 className="text-xs font-semibold uppercase tracking-wide text-stone-500">{title}</h3>
      {children}
    </section>
  );
}

function ModelSection() {
  const current = useApp((s) => s.model ?? s.provider?.model ?? '');
  const [models, setModels] = useState<string[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [value, setValue] = useState(current);
  const [saved, setSaved] = useState<string | null>(null);
  const account = useApp((s) => `${s.provider?.id} ${s.provider?.baseUrl}`);
  useEffect(() => setValue(current), [current]);
  useEffect(() => {
    let alive = true;
    setModels(null);
    setError(null);
    ensureProvider()
      .then(() => getClient().listModels())
      .then((r) => {
        if (alive) setModels(r.models);
      })
      .catch((err: unknown) => {
        if (alive) setError(err instanceof Error ? err.message : String(err));
      });
    return () => {
      alive = false;
    };
  }, [account]);
  const save = async () => {
    const id = value.trim();
    if (!id) return;
    setSaved((await chooseModel(id)) ? 'Saved as your default (shared with the CLI).' : 'Used for this app session only.');
  };
  return (
    <Section title="Model">
      <div className="flex gap-2">
        <input
          list="pipi-models"
          value={value}
          onChange={(e) => {
            setValue(e.target.value);
            setSaved(null);
          }}
          placeholder={models ? 'Pick or type a model id' : 'Loading models…'}
          className="min-w-0 flex-1 rounded-md px-2 py-1 font-mono text-sm ring-1 ring-stone-300"
        />
        <datalist id="pipi-models">{models?.map((m) => <option key={m} value={m} />)}</datalist>
        <button type="button" onClick={() => void save()} className="rounded-md bg-stone-900 px-3 py-1 text-sm text-white">
          Use
        </button>
      </div>
      {error && <p className="text-xs text-red-600">Could not load the model list: {error}</p>}
      {saved && <p className="text-xs text-stone-500">{saved}</p>}
    </Section>
  );
}

export function Settings() {
  const provider = useApp((s) => s.provider);
  const coreVersion = useApp((s) => s.coreVersion);
  const mode = useApp((s) => s.permissionMode);
  const close = () => useApp.setState({ settingsOpen: false });
  // On the document: nothing in the dialog has focus right after it opens.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape' || e.defaultPrevented || e.isComposing || e.keyCode === 229) return;
      // The agents' worker drawer listens too and must see this press as taken.
      e.preventDefault();
      close();
    };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, []);
  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/30" onClick={close}>
      <div
        role="dialog"
        aria-label="Settings"
        className="max-h-[85vh] w-[520px] space-y-5 overflow-y-auto rounded-xl bg-white p-5 shadow-xl"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-center">
          <h2 className="text-base font-semibold text-stone-900">Settings</h2>
          <button type="button" onClick={close} aria-label="Close" className="ml-auto text-stone-400 hover:text-stone-900">
            ×
          </button>
        </div>
        <Section title="Provider">
          {provider ? (
            <p className="text-sm text-stone-800">
              <span className="font-medium">{provider.id}</span>
              {provider.baseUrl && <span className="font-mono text-xs text-stone-500"> {provider.baseUrl}</span>}
            </p>
          ) : (
            <p className="text-sm text-stone-800">No provider yet.</p>
          )}
          <p className="text-xs text-stone-500">
            The provider and API key are the CLI&apos;s: change them with <code>pipishrimp login</code> in a terminal, then reload.
            {coreVersion && ` Core ${coreVersion}.`}
          </p>
          <button type="button" onClick={() => void retry()} className="rounded-md px-3 py-1 text-sm ring-1 ring-stone-300 hover:bg-stone-50">
            Reload from the CLI
          </button>
        </Section>
        {provider && <ModelSection />}
        <Section title="Permissions">
          {MODES.map(([value, label]) => (
            <label key={value} className="flex items-start gap-2 text-sm text-stone-800">
              <input type="radio" name="permission-mode" checked={mode === value} onChange={() => setPermissionMode(value)} className="mt-1" />
              {label}
            </label>
          ))}
        </Section>
        <p className="text-xs text-stone-500">
          Orchestrator mode and the worker models live in the Agents panel (or <code>/orchestrate</code>); they are shared with the CLI.
        </p>
      </div>
    </div>
  );
}
