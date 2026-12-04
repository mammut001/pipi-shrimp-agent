/**
 * App - Main application component
 *
 * Handles routing between Chat and Workflow (plus optional extras) via uiStore.currentView.
 * Browser is no longer a full-page route - it's now a dockable workspace surface.
 * See browser-docked-layout-design.md for details.
 *
 * Layout model:
 * - 'workflow' -> renders Workflow page
 * - 'chat' -> renders ChatBrowserWorkspaceShell (handles split layout)
 * - 'browser' -> DEPRECATED, redirects to 'chat' with dock mode
 */

import { useEffect, lazy, Suspense } from 'react';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { useSettingsStore, useChatStore, useUIStore } from '@/store';
import { setupBrowserObservabilityWiring } from '@/store/browserObservabilityWiring';
import { initializeTelegramStore } from '@/store/telegramStore';
import { initModelPricingTable } from '@/services/modelPricingTable';
import { refreshCliProvider, refreshCliProviderOnFocus } from '@/services/core/cliProvider';
import { ChatBrowserWorkspaceShell } from '@/components/ChatBrowserWorkspaceShell';
import { useKeyboardShortcuts, KeyboardShortcutsModal } from '@/components/KeyboardShortcutsModal';
import { NewChatProjectPickerModal } from '@/components/NewChatProjectPickerModal';

// Lazy-load heavy pages so they don't bloat the initial bundle
const Settings = lazy(() => import('@/pages/Settings'));
const Workflow = lazy(() => import('@/pages/Workflow'));
const Diagnostics = lazy(() => import('@/pages/Diagnostics'));

function AppLoadingShell() {
  return (
    <div className="min-h-screen bg-gray-50 flex items-center justify-center">
      <div className="text-center">
        <div className="mb-6">
          <img
            src="/shrimp-avatar.png"
            alt="PiPi Shrimp"
            className="h-24 w-24 mx-auto rounded-full shadow-lg object-cover"
          />
        </div>
        <h1 className="text-2xl font-bold text-gray-800 mb-2">
          PiPi Shrimp Agent
        </h1>
        <p className="text-sm text-gray-500">
          Loading workspace...
        </p>
      </div>
    </div>
  );
}

function DeprecatedBrowserViewFallback() {
  const setCurrentView = useUIStore((state) => state.setCurrentView);
  const setBrowserDockMode = useUIStore((state) => state.setBrowserDockMode);
  const focusChatPane = useUIStore((state) => state.focusChatPane);

  useEffect(() => {
    console.warn('Deprecated browser view requested. Redirecting to chat workspace.');
    setBrowserDockMode('split');
    focusChatPane();
    setCurrentView('chat');
  }, [focusChatPane, setBrowserDockMode, setCurrentView]);

  return <ChatBrowserWorkspaceShell />;
}

/**
 * Main application component
 */
export default function App() {
  const { getApiConfig } = useSettingsStore();
  const { init: initChat } = useChatStore();
  const settingsOpen = useUIStore((state) => state.settingsOpen);
  const currentView = useUIStore((state) => state.currentView);

  // Keyboard shortcuts handler
  const { showShortcuts, setShowShortcuts } = useKeyboardShortcuts();

  // Load critical state first, then kick off background initialization.
  // The window is now visible by default; we prefer showing a loading shell
  // over risking a hidden or unreachable app window during development.
  useEffect(() => {
    let disposed = false;
    let cleanupBrowserObservability: (() => void) | null = null;

    const startBackgroundInitialization = () => {
      // Wrap in Promise.resolve().then() to safely handle functions that may
      // return void, throw synchronously, or return a rejected Promise.
      // Direct `fn().catch()` would throw if fn returns void (not a Promise).
      Promise.resolve().then(() => initializeTelegramStore()).catch((error) => {
        console.warn('Telegram background initialization failed:', error);
      });

      Promise.resolve().then(() => initModelPricingTable()).catch((error) => {
        console.warn('Model pricing initialization failed:', error);
      });

      try {
        const cleanup = setupBrowserObservabilityWiring();
        if (disposed) {
          cleanup();
          return;
        }
        cleanupBrowserObservability = cleanup;
      } catch (error) {
        console.error('Browser observability wiring failed:', error);
      }
    };

    // Use the provider saved by the pipishrimp CLI; re-read (gently) when the window regains
    // focus, since the user may have run `pipishrimp login` in a terminal meanwhile.
    void refreshCliProvider();
    const onFocus = () => void refreshCliProviderOnFocus();
    window.addEventListener('focus', onFocus);

    const init = async () => {
      try {
        await getApiConfig();
        await initChat();
      } catch (error) {
        console.error('Failed to initialize critical app state:', error);
      } finally {
        if (disposed) {
          return;
        }

        try {
          await getCurrentWindow().show();
        } catch (error) {
          console.error('Failed to confirm main window visibility after initialization:', error);
        }

        if (!disposed) {
          startBackgroundInitialization();
        }
      }
    };

    void init();

    return () => {
      window.removeEventListener('focus', onFocus);
      disposed = true;
      cleanupBrowserObservability?.();
    };
  }, [getApiConfig, initChat]);

  // Render active page based on currentView
  // Note: 'browser' view is deprecated - browser is now a dock mode in chat view
  const renderMainContent = () => {
    switch (currentView) {
      case 'workflow':
        return <Workflow />;
      case 'diagnostics':
        return <Diagnostics />;
      case 'browser':
        return <DeprecatedBrowserViewFallback />;
      case 'chat':
      default:
        return <ChatBrowserWorkspaceShell />;
    }
  };

  return (
    <>
      <Suspense fallback={<AppLoadingShell />}>{renderMainContent()}</Suspense>
      {/* Own boundary: loading the Settings chunk must not blank the whole window. */}
      {settingsOpen && (
        <Suspense fallback={null}>
          <Settings />
        </Suspense>
      )}

      {/* Keyboard shortcuts modal */}
      <KeyboardShortcutsModal
        isOpen={showShortcuts}
        onClose={() => setShowShortcuts(false)}
      />

      {/* New chat project picker */}
      <NewChatProjectPickerModal />
    </>
  );
}
