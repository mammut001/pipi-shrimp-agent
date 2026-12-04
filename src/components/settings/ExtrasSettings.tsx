import { useExtrasStore, type ExtraId } from '@/store/extrasStore';
import { useUIStore } from '@/store';
import { t } from '@/i18n';

const ITEMS: { id: ExtraId; label: 'extras.autoresearch' | 'extras.resume'; hint: 'extras.autoresearchHint' | 'extras.resumeHint' }[] = [
  { id: 'autoresearch', label: 'extras.autoresearch', hint: 'extras.autoresearchHint' },
  { id: 'resume', label: 'extras.resume', hint: 'extras.resumeHint' },
];

export function ExtrasSettings() {
  const extras = useExtrasStore((s) => s.extras);
  const setExtra = useExtrasStore((s) => s.setExtra);
  const setCurrentView = useUIStore((s) => s.setCurrentView);
  const toggleSettings = useUIStore((s) => s.toggleSettings);

  return (
    <div className="border-t border-gray-200 pt-6 px-4">
      <h3 className="text-sm font-semibold text-gray-900">{t('extras.title')}</h3>
      <p className="mt-1 text-xs text-gray-500">{t('extras.hint')}</p>
      <div className="mt-3 space-y-2">
        {ITEMS.map((item) => (
          <label key={item.id} className="flex items-start gap-3 rounded-lg border border-gray-200 bg-white p-3">
            <input
              type="checkbox"
              className="mt-1"
              checked={extras[item.id]}
              onChange={(e) => setExtra(item.id, e.target.checked)}
            />
            <span>
              <span className="block text-sm font-medium text-gray-900">{t(item.label)}</span>
              <span className="block text-xs text-gray-500">{t(item.hint)}</span>
            </span>
          </label>
        ))}
        <button
          type="button"
          onClick={() => {
            setCurrentView('diagnostics');
            toggleSettings();
          }}
          className="text-xs font-medium text-gray-600 underline underline-offset-2 hover:text-gray-900"
        >
          {t('extras.openDiagnostics')}
        </button>
      </div>
    </div>
  );
}
