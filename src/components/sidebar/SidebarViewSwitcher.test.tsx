/**
 * @jest-environment jsdom
 */

import React from 'react';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, jest } from '@jest/globals';
import { t } from '@/i18n';
import { SidebarViewSwitcher } from './SidebarViewSwitcher';

afterEach(() => {
  cleanup();
});

function renderSwitcher(overrides: Partial<React.ComponentProps<typeof SidebarViewSwitcher>> = {}) {
  const props = {
    currentView: 'chat' as const,
    setCurrentView: jest.fn(),
    sessionCount: 1,
    workflowCount: 1,
    isMultiSelectMode: false,
    setIsMultiSelectMode: jest.fn(),
    setSelectedSessions: jest.fn(),
    isWorkflowMultiSelectMode: false,
    setIsWorkflowMultiSelectMode: jest.fn(),
    setSelectedWorkflows: jest.fn(),
    ...overrides,
  };
  render(<SidebarViewSwitcher {...props} />);
  return props;
}

describe('SidebarViewSwitcher', () => {
  it('renders translated view labels without ReferenceError on missing t', () => {
    render(
      <SidebarViewSwitcher
        currentView="chat"
        setCurrentView={jest.fn()}
        sessionCount={1}
        workflowCount={0}
        isMultiSelectMode={false}
        setIsMultiSelectMode={jest.fn()}
        setSelectedSessions={jest.fn()}
        isWorkflowMultiSelectMode={false}
        setIsWorkflowMultiSelectMode={jest.fn()}
        setSelectedWorkflows={jest.fn()}
      />,
    );

    expect(screen.getByRole('button', { name: t('nav.chat') })).toBeDefined();
    expect(screen.getByRole('button', { name: t('nav.workflow') })).toBeDefined();
    // Diagnostics moved to Settings > Optional features.
    expect(screen.queryByRole('button', { name: t('nav.diagnostics') })).toBeNull();
    expect(screen.getByRole('button', { name: t('sidebar.select') })).toBeDefined();
  });

  it('keeps the select toggle out of the segmented pill so the pill holds only the two tabs', () => {
    renderSwitcher();

    const pill = screen.getByRole('button', { name: t('nav.chat') }).parentElement as HTMLElement;
    expect(pill.querySelectorAll('button')).toHaveLength(2);
    expect(pill.contains(screen.getByRole('button', { name: t('sidebar.select') }))).toBe(false);
  });

  it('toggles chat multi-select and clears the selection when leaving it', () => {
    const on = renderSwitcher();
    fireEvent.click(screen.getByRole('button', { name: t('sidebar.select') }));
    expect(on.setIsMultiSelectMode).toHaveBeenCalledWith(true);
    expect(on.setSelectedSessions).not.toHaveBeenCalled();
    cleanup();

    const off = renderSwitcher({ isMultiSelectMode: true });
    fireEvent.click(screen.getByRole('button', { name: t('sidebar.selecting') }));
    expect(off.setIsMultiSelectMode).toHaveBeenCalledWith(false);
    expect(off.setSelectedSessions).toHaveBeenCalledWith(new Set());
    expect(off.setIsWorkflowMultiSelectMode).not.toHaveBeenCalled();
  });

  it('toggles workflow multi-select in the workflow view and is disabled when empty', () => {
    const on = renderSwitcher({ currentView: 'workflow', isWorkflowMultiSelectMode: true });
    fireEvent.click(screen.getByRole('button', { name: t('sidebar.selecting') }));
    expect(on.setIsWorkflowMultiSelectMode).toHaveBeenCalledWith(false);
    expect(on.setSelectedWorkflows).toHaveBeenCalledWith(new Set());
    expect(on.setIsMultiSelectMode).not.toHaveBeenCalled();
    cleanup();

    cleanup();

    // selection mode on and the list emptied (e.g. after a batch delete): still able to leave it
    const empty = renderSwitcher({ currentView: 'chat', sessionCount: 0, isMultiSelectMode: true });
    const leave = screen.getByRole('button', { name: t('sidebar.selecting') }) as HTMLButtonElement;
    expect(leave.disabled).toBe(false);
    expect(leave.getAttribute('aria-pressed')).toBe('true');
    fireEvent.click(leave);
    expect(empty.setIsMultiSelectMode).toHaveBeenCalledWith(false);
    cleanup();

    renderSwitcher({ currentView: 'workflow', workflowCount: 0 });
    expect(
      (screen.getByRole('button', { name: t('sidebar.select') }) as HTMLButtonElement).disabled,
    ).toBe(true);
  });
});
