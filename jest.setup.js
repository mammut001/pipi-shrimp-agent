// Jest setup - provides browser globals and module mocks missing in Node.js test environment
(function() {
  if (typeof globalThis.localStorage === 'undefined') {
    var store = {};
    globalThis.localStorage = {
      getItem: function(key) { return key in store ? store[key] : null; },
      setItem: function(key, value) { store[key] = String(value); },
      removeItem: function(key) { delete store[key]; },
      clear: function() { Object.keys(store).forEach(function(k) { delete store[k]; }); },
      get length() { return Object.keys(store).length; },
      key: function(i) { var keys = Object.keys(store); return i < keys.length ? keys[i] : null; }
    };
  }
  if (typeof globalThis.sessionStorage === 'undefined') {
    var sstore = {};
    globalThis.sessionStorage = {
      getItem: function(key) { return key in sstore ? sstore[key] : null; },
      setItem: function(key, value) { sstore[key] = String(value); },
      removeItem: function(key) { delete sstore[key]; },
      clear: function() { Object.keys(sstore).forEach(function(k) { delete sstore[k]; }); },
      get length() { return Object.keys(sstore).length; },
      key: function(i) { var keys = Object.keys(sstore); return i < keys.length ? keys[i] : null; }
    };
  }
})();

// Global Tauri API mocks
jest.mock('@tauri-apps/api/core', () => ({
  invoke: jest.fn().mockResolvedValue(undefined),
  transformCallback: jest.fn(() => 'cb-0'),
}));

jest.mock('@tauri-apps/api/event', () => ({
  listen: jest.fn().mockResolvedValue(jest.fn()),
  once: jest.fn().mockResolvedValue(jest.fn()),
  emit: jest.fn().mockResolvedValue(undefined),
}));

// Global ESM package mocks (react-markdown and remark-gfm are ESM-only and break under CJS)
jest.mock('react-markdown', () => {
  const React = require('react');
  return {
    __esModule: true,
    default: function ReactMarkdown(props) {
      return React.createElement('div', { 'data-testid': 'react-markdown' }, props.children || '');
    },
  };
});

jest.mock('remark-gfm', () => ({
  __esModule: true,
  default: function remarkGfm() { return function noop() {}; },
}));
