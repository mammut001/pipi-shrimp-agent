/**
 * @jest-environment jsdom
 */

import React from 'react';
import { describe, it, expect, jest, beforeEach } from '@jest/globals';
import { render, screen, fireEvent, act } from '@testing-library/react';

const mockRefresh = jest.fn(async () => undefined);

jest.mock('@/i18n', () => ({
  ...(jest.requireActual('@/i18n') as object),
  t: (key: string) => key,
}));
jest.mock('@/services/core/cliProvider', () => ({
  refreshCliProvider: () => mockRefresh(),
}));

import { CliProviderBanner } from '../CliProviderBanner';
import { useSettingsStore } from '@/store/settingsStore';

describe('CliProviderBanner', () => {
  beforeEach(() => {
    mockRefresh.mockClear();
    act(() => useSettingsStore.getState().setCliConfig(null, null));
  });

  it('shows the neutral hint when nothing was read yet', () => {
    render(<CliProviderBanner />);
    expect(screen.getByText('cliProvider.notRead')).toBeTruthy();
  });

  it('shows why the CLI config could not be read', () => {
    act(() => useSettingsStore.getState().setCliConfig(null, 'no installed pipishrimp found'));
    render(<CliProviderBanner />);
    expect(screen.getByText('no installed pipishrimp found')).toBeTruthy();
    expect(screen.queryByText('cliProvider.notRead')).toBeNull();
  });

  it('shows the provider name and model once read', () => {
    act(() =>
      useSettingsStore.getState().setCliConfig({
        id: 'anthropic',
        name: 'Anthropic',
        model: 'claude-sonnet-5-5',
        apiKey: 'k',
      } as never),
    );
    render(<CliProviderBanner />);
    expect(screen.getByText('Anthropic')).toBeTruthy();
    expect(screen.getByText(/claude-sonnet-5-5/)).toBeTruthy();
  });

  it('refresh button re-reads the CLI config', () => {
    render(<CliProviderBanner />);
    fireEvent.click(screen.getByText('cliProvider.refresh'));
    expect(mockRefresh).toHaveBeenCalledTimes(1);
  });
});
