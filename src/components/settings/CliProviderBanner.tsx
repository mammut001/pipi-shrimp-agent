import { useSettingsStore } from '@/store/settingsStore';
import { refreshCliProvider } from '@/services/core/cliProvider';
import { t } from '@/i18n';

/** Which provider the app talks to: the one saved by the pipishrimp CLI, or why not. */
export function CliProviderBanner() {
  const cli = useSettingsStore((s) => s.cliConfig);
  const error = useSettingsStore((s) => s.cliConfigError);

  return (
    <div className="rounded-xl border border-slate-200 bg-slate-50 p-4">
      <div className="flex items-start justify-between gap-3">
        <div className="min-w-0">
          <h3 className="text-sm font-semibold text-slate-900">{t('cliProvider.title')}</h3>
          {cli ? (
            <p className="mt-1 text-sm text-slate-700">
              <span className="font-medium">{cli.name}</span>
              <span className="text-slate-500"> · {cli.model}</span>
            </p>
          ) : (
            <p className="mt-1 text-xs text-amber-700">{error || t('cliProvider.notRead')}</p>
          )}
          <p className="mt-1 text-xs text-slate-500">{t('cliProvider.hint')}</p>
        </div>
        <button
          type="button"
          onClick={() => void refreshCliProvider()}
          className="shrink-0 rounded-lg border border-slate-200 bg-white px-2.5 py-1 text-xs text-slate-600 hover:bg-slate-100"
        >
          {t('cliProvider.refresh')}
        </button>
      </div>
    </div>
  );
}
