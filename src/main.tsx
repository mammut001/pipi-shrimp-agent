import React from 'react'
import ReactDOM from 'react-dom/client'
import App from './App'
import { AppErrorBoundary } from './components/AppErrorBoundary'
import './index.css'

const root = document.getElementById('root')!

// Dev-only visual harness (no Tauri); the DEV guard lets production builds drop the import.
if (import.meta.env.DEV && new URLSearchParams(location.search).get('orchestratorDemo') === '1') {
  void import('./dev/orchestratorDemo').then((m) => m.mountOrchestratorDemo(root))
} else {
  ReactDOM.createRoot(root).render(
    <React.StrictMode>
      <AppErrorBoundary>
        <App />
      </AppErrorBoundary>
    </React.StrictMode>,
  )
}
