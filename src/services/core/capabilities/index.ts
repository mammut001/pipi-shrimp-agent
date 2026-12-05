import { createBrowserCapability } from './browser';
import { CapabilityRegistry } from './registry';

export { CapabilityRegistry, CapabilityError, type CapabilityHandler } from './registry';
export { createBrowserCapability, type BrowserToolExecutor } from './browser';

/** Everything the Tauri desktop app offers to the core. Only call inside Tauri. */
export function createDesktopCapabilityRegistry(): CapabilityRegistry {
  return new CapabilityRegistry().register(createBrowserCapability());
}
