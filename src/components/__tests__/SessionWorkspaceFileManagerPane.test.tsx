/**
 * @jest-environment jsdom
 *
 * The compact workspace file list: docs vs files, openable vs reveal-in-Finder.
 */

import React from 'react';
import { afterEach, describe, expect, it, jest } from '@jest/globals';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';

jest.mock('@tauri-apps/api/core', () => ({ invoke: jest.fn() }));
jest.mock('@/hooks/usePolling', () => ({ usePolling: jest.fn() }));
jest.mock('react-markdown', () => ({ __esModule: true, default: () => null }));
jest.mock('remark-gfm', () => ({ __esModule: true, default: () => null }));
jest.mock('react-syntax-highlighter', () => ({ Prism: () => null }));
jest.mock('react-syntax-highlighter/dist/esm/styles/prism', () => ({ oneDark: {} }));
jest.mock('@/services/workflow', () => ({ workflowService: {} }));
jest.mock('../ui/FileIcon', () => ({ FileIcon: () => null }));

import { SessionWorkspaceFileManagerPane } from '../SessionWorkspacePreview';

type Entry = React.ComponentProps<typeof SessionWorkspaceFileManagerPane>['entries'][number];

function entry(over: Partial<Entry> & Pick<Entry, 'name' | 'path'>): Entry {
  return {
    is_directory: false,
    size: 1,
    modified: 0,
    depth: 0,
    displayName: over.name,
    isPreviewable: true,
    section: 'workspace',
    ...over,
  } as Entry;
}

function setup(entries: Entry[], extra: Partial<React.ComponentProps<typeof SessionWorkspaceFileManagerPane>> = {}) {
  const onSelectFile = jest.fn();
  const onRevealPath = jest.fn(async () => undefined);
  const onRefresh = jest.fn();
  render(
    <SessionWorkspaceFileManagerPane
      workDir="/home/me/project"
      entries={entries}
      selectedFilePath={null}
      onSelectFile={onSelectFile}
      onRevealPath={onRevealPath}
      onRefresh={onRefresh}
      isRefreshing={false}
      isTruncated={false}
      {...extra}
    />,
  );
  return { onSelectFile, onRevealPath, onRefresh };
}

describe('SessionWorkspaceFileManagerPane', () => {
  afterEach(cleanup);

  it('explains itself without a working folder', () => {
    setup([], { workDir: null });
    expect(screen.getByText(/working folder/)).toBeTruthy();
  });

  it('says so when the folder is empty', () => {
    setup([]);
    expect(screen.getByText('No files yet.')).toBeTruthy();
    expect(screen.getByText('project')).toBeTruthy();
  });

  it('groups generated files under Docs and the rest under Files', () => {
    setup([
      entry({ name: 'report.md', path: '/home/me/project/report.md', section: 'generated' }),
      entry({ name: 'main.rs', path: '/home/me/project/main.rs' }),
    ]);
    expect(screen.getByText('Docs')).toBeTruthy();
    expect(screen.getByText('Files')).toBeTruthy();
  });

  it('opens previewable files and reveals everything else', () => {
    const { onSelectFile, onRevealPath } = setup([
      entry({ name: 'main.rs', path: '/home/me/project/main.rs' }),
      entry({ name: 'data.bin', path: '/home/me/project/data.bin', isPreviewable: false }),
      entry({ name: 'src', path: '/home/me/project/src', is_directory: true }),
    ]);
    fireEvent.click(screen.getByText('main.rs'));
    expect(onSelectFile).toHaveBeenCalledWith('/home/me/project/main.rs');
    fireEvent.click(screen.getByText('data.bin'));
    fireEvent.click(screen.getByText('src'));
    expect(onRevealPath).toHaveBeenCalledWith('/home/me/project/data.bin');
    expect(onRevealPath).toHaveBeenCalledWith('/home/me/project/src');
    expect(onSelectFile).toHaveBeenCalledTimes(1);
  });

  it('header reveals the folder, refresh refreshes, truncation is noted', () => {
    const { onRevealPath, onRefresh } = setup(
      [entry({ name: 'a.txt', path: '/home/me/project/a.txt' })],
      { isTruncated: true },
    );
    fireEvent.click(screen.getByText('project'));
    expect(onRevealPath).toHaveBeenCalledWith('/home/me/project');
    fireEvent.click(screen.getByText('Refresh'));
    expect(onRefresh).toHaveBeenCalledTimes(1);
    expect(screen.getByText(/Showing the first 200 entries/)).toBeTruthy();
  });
});
