import { useEffect, useMemo, useRef, useState } from 'react';

import { t } from './strings';
import { loadModels, saveSlotModel, type SlotTarget } from './orchestratorConfigApi';
import { truncate } from './orchestratorTheme';

type Load = { state: 'loading' } | { state: 'ready'; models: string[] } | { state: 'error'; message: string };
type Option = { id: string; value: string | null; label: string };

const SAVED_MS = 900;

/**
 * Inline panel (never an overlay) to choose the model of one slot: "inherit" plus the models the
 * configured provider key can use. If the list cannot be loaded, a free-text input still accepts an id.
 * Model ids come from the provider: rendered as text only, long ones truncated with a title.
 */
export function ModelPicker({
  slot,
  name,
  current,
  onClose,
}: {
  slot: SlotTarget;
  /** Human label of what is being edited (for the heading and aria). */
  name: string;
  current: string | null;
  onClose: () => void;
}) {
  const [load, setLoad] = useState<Load>({ state: 'loading' });
  const [query, setQuery] = useState('');
  const [active, setActive] = useState(0);
  const [status, setStatus] = useState<{ kind: 'idle' } | { kind: 'saving' } | { kind: 'saved' } | { kind: 'error'; message: string }>({ kind: 'idle' });
  const alive = useRef(true);
  const closeTimer = useRef<ReturnType<typeof setTimeout>>();
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    alive.current = true;
    const opener = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    void loadModels().then((r) => {
      if (alive.current) setLoad('models' in r ? { state: 'ready', models: r.models } : { state: 'error', message: r.error });
    });
    inputRef.current?.focus();
    return () => {
      alive.current = false;
      clearTimeout(closeTimer.current);
      if (opener?.isConnected) opener.focus();
    };
  }, []);

  const typed = query.trim();
  const options = useMemo<Option[]>(() => {
    if (load.state !== 'ready') return [];
    const q = typed.toLowerCase();
    const list: Option[] = [];
    if (!q) list.push({ id: 'inherit', value: null, label: t('orch.inherit') });
    for (const m of load.models) if (m.toLowerCase().includes(q)) list.push({ id: `m-${list.length}`, value: m, label: m });
    if (typed && !load.models.includes(typed)) list.push({ id: 'custom', value: typed, label: t('orch.picker.use', { model: typed }) });
    return list;
  }, [load, typed]);

  useEffect(() => setActive(0), [typed, load.state]);

  const save = (value: string | null) => {
    if (status.kind === 'saving') return;
    setStatus({ kind: 'saving' });
    saveSlotModel(slot, value).then(
      () => {
        if (!alive.current) return;
        setStatus({ kind: 'saved' });
        closeTimer.current = setTimeout(onClose, SAVED_MS);
      },
      (err: unknown) => {
        if (!alive.current) return;
        setStatus({ kind: 'error', message: err instanceof Error ? err.message : String(err) });
        inputRef.current?.focus();
      },
    );
  };

  const onKeyDown = (e: React.KeyboardEvent) => {
    if (e.nativeEvent.isComposing || e.keyCode === 229) return; // IME composition: Enter/Escape belong to the IME
    if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      onClose();
    } else if (e.key === 'Enter') {
      if (e.target !== inputRef.current) return; // buttons keep their own Enter/click behaviour
      e.preventDefault();
      if (load.state === 'error') save(typed || null);
      else if (options[active]) save(options[active].value);
    } else if ((e.key === 'ArrowDown' || e.key === 'ArrowUp') && options.length > 0) {
      e.preventDefault();
      setActive((i) => (e.key === 'ArrowDown' ? (i + 1) % options.length : (i - 1 + options.length) % options.length));
    }
  };

  const busy = status.kind === 'saving';
  return (
    <div className="w-full rounded-md bg-[#f7f7f5] px-2 py-1.5 text-[11px] text-[#57534e]" data-testid="orch-model-picker" onKeyDown={onKeyDown}>
      <div className="mb-1 flex items-center justify-between gap-2">
        <span className="min-w-0 truncate font-semibold text-[#2f251a]" title={name}>
          {t('orch.picker.title', { name: truncate(name, 24) })}
        </span>
        <button type="button" onClick={onClose} aria-label={t('orch.picker.close')} className="shrink-0 px-1 text-[#8a8178] hover:text-[#2f251a]">
          ✕
        </button>
      </div>
      <input
        ref={inputRef}
        value={query}
        readOnly={busy}
        onChange={(e) => setQuery(e.target.value)}
        placeholder={t(load.state === 'error' ? 'orch.picker.typeId' : 'orch.picker.filter')}
        aria-label={t(load.state === 'error' ? 'orch.picker.typeId' : 'orch.picker.filter')}
        role={load.state === 'ready' ? 'combobox' : undefined}
        aria-expanded={load.state === 'ready' ? true : undefined}
        aria-controls={load.state === 'ready' ? 'orch-model-list' : undefined}
        aria-activedescendant={load.state === 'ready' && options[active] ? `orch-opt-${options[active].id}` : undefined}
        className="h-6 w-full rounded-md bg-white px-1.5 text-[11px] text-[#2f251a] ring-1 ring-[#e9e9e7] outline-none focus:ring-[#c9c4bb]"
      />
      {load.state === 'loading' && (
        <p className="mt-1 text-[#8a8178]" role="status" data-testid="orch-picker-loading">
          {t('orch.picker.loading')}
        </p>
      )}
      {load.state === 'error' && (
        <div className="mt-1" data-testid="orch-picker-error">
          <p className="break-words text-[#b45309]" role="alert">
            {t('orch.picker.listFailed', { error: truncate(load.message, 200) })}
          </p>
          <div className="mt-1 flex gap-1.5">
            <button type="button" disabled={busy || !typed} onClick={() => save(typed)} className="rounded-md bg-[#2f251a] px-2 py-0.5 text-white disabled:opacity-40">
              {t('orch.picker.save')}
            </button>
            <button type="button" disabled={busy} onClick={() => save(null)} className="rounded-md bg-white px-2 py-0.5 ring-1 ring-[#e9e9e7]">
              {t('orch.inherit')}
            </button>
          </div>
        </div>
      )}
      {load.state === 'ready' && (
        <ul id="orch-model-list" role="listbox" aria-label={name} className="mt-1 max-h-40 overflow-y-auto">
          {options.length === 0 && <li className="px-1.5 py-0.5 text-[#8a8178]">{t('orch.picker.none')}</li>}
          {options.map((o, i) => {
            const selected = o.value === current || (o.value === null && !current);
            return (
              <li
                key={o.id}
                id={`orch-opt-${o.id}`}
                role="option"
                aria-selected={selected}
                title={o.value ?? undefined}
                data-testid={`orch-opt-${o.id}`}
                onMouseEnter={() => setActive(i)}
                onClick={() => save(o.value)}
                className={`flex cursor-pointer items-center gap-1 rounded px-1.5 py-0.5 ${i === active ? 'bg-white ring-1 ring-[#c9c4bb]' : ''}`}
              >
                <span aria-hidden className="w-3 shrink-0">{selected ? '✓' : ''}</span>
                <span className="min-w-0 truncate">{o.id.startsWith('m-') ? truncate(o.label, 40) : o.label}</span>
              </li>
            );
          })}
        </ul>
      )}
      <div className="min-h-[1rem]" aria-live="polite">
        {status.kind === 'saving' && <p className="mt-1 text-[#8a8178]">{t('orch.picker.saving')}</p>}
        {status.kind === 'saved' && <p className="mt-1 text-emerald-700" data-testid="orch-picker-saved">{t('orch.picker.saved')}</p>}
        {status.kind === 'error' && (
          <p className="mt-1 break-words text-red-700" role="alert" data-testid="orch-picker-save-error">
            {t('orch.picker.saveFailed', { error: truncate(status.message, 200) })}
          </p>
        )}
      </div>
    </div>
  );
}
