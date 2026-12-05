/**
 * @jest-environment jsdom
 */

import React from 'react';
import { describe, it, expect, jest, beforeEach } from '@jest/globals';
import { render, screen, fireEvent, act } from '@testing-library/react';

jest.mock('@/i18n', () => ({
  ...(jest.requireActual('@/i18n') as object),
  t: (key: string) => key,
}));

import { ExtrasSettings } from '../ExtrasSettings';
import { useExtrasStore, isExtraEnabled } from '@/store/extrasStore';
import { useUIStore } from '@/store';

describe('ExtrasSettings', () => {
  beforeEach(() => {
    localStorage.clear();
    act(() => {
      useExtrasStore.getState().setExtra('resume', false);
      useUIStore.setState({ settingsOpen: true, currentView: 'chat' });
    });
  });

  it('lists the resume extra, off by default', () => {
    render(<ExtrasSettings />);
    const box = screen.getByRole('checkbox') as HTMLInputElement;
    expect(box.checked).toBe(false);
    expect(screen.getByText('extras.resume')).toBeTruthy();
  });

  it('toggling the checkbox enables the extra and persists the choice', () => {
    render(<ExtrasSettings />);
    fireEvent.click(screen.getByRole('checkbox'));
    expect(isExtraEnabled('resume')).toBe(true);
    expect(JSON.parse(localStorage.getItem('pipishrimp-extras') ?? '{}')).toEqual({ resume: true });
    expect((screen.getByRole('checkbox') as HTMLInputElement).checked).toBe(true);
  });

  it('the diagnostics link switches view and closes Settings', () => {
    render(<ExtrasSettings />);
    fireEvent.click(screen.getByText('extras.openDiagnostics'));
    expect(useUIStore.getState().currentView).toBe('diagnostics');
    expect(useUIStore.getState().settingsOpen).toBe(false);
  });
});
