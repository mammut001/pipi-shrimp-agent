/**
 * @jest-environment jsdom
 *
 * Height chain of the workspace preview pane. jsdom cannot measure layout, so
 * this pins the class contract: a pure flex chain with min-h-0 at every level
 * and no percentage heights, so each preview kind fills the pane and scrolls
 * inside it from the top of the file (WKWebView resolves percentages strictly).
 */

import React from 'react';
import { afterEach, describe, expect, it, jest } from '@jest/globals';
import { cleanup, render } from '@testing-library/react';

jest.mock('@tauri-apps/api/core', () => ({ invoke: jest.fn() }));
jest.mock('@/hooks/usePolling', () => ({ usePolling: jest.fn() }));
jest.mock('react-markdown', () => ({
  __esModule: true,
  default: ({ children }: { children: string }) => <p>{children}</p>,
}));
jest.mock('remark-gfm', () => ({ __esModule: true, default: () => null }));
jest.mock('react-syntax-highlighter', () => ({
  Prism: ({ children, customStyle }: { children: string; customStyle: Record<string, unknown> }) => (
    <pre data-testid="highlighter" data-custom-style={JSON.stringify(customStyle)}>
      {children}
    </pre>
  ),
}));
jest.mock('react-syntax-highlighter/dist/esm/styles/prism', () => ({ oneDark: {} }));
jest.mock('@/services/workflow', () => ({ workflowService: {} }));
jest.mock('../ui/FileIcon', () => ({ FileIcon: () => null }));

import { SessionWorkspacePreviewPane } from '../SessionWorkspacePreview';

function renderPane(selectedFilePath: string, selectedContent: string) {
  return render(
    <SessionWorkspacePreviewPane
      workDir="/home/me/project"
      selectedFilePath={selectedFilePath}
      selectedContent={selectedContent}
      fileLoading={false}
      fileError={null}
      onRevealPath={async () => undefined}
    />,
  );
}

function classes(el: Element | null): string[] {
  return (el?.getAttribute('class') ?? '').split(/\s+/).filter(Boolean);
}

/** Every element from `el` up to (and including) the render root. */
function chainOf(el: Element, root: Element): Element[] {
  const chain: Element[] = [];
  for (let cur: Element | null = el; cur && root.contains(cur); cur = cur.parentElement) {
    chain.push(cur);
  }
  return chain;
}

function expectNoPercentageHeights(el: Element, root: Element) {
  for (const node of chainOf(el, root)) {
    const cls = classes(node);
    expect(cls).not.toContain('h-full');
    expect(cls).not.toContain('min-h-full');
    expect((node as HTMLElement).style.minHeight).not.toBe('100%');
    expect((node as HTMLElement).style.height).not.toBe('100%');
  }
}

describe('SessionWorkspacePreviewPane height chain', () => {
  afterEach(cleanup);

  it('code view: pane, scroll container, card and wrapper are a flex chain; no minHeight 100%', () => {
    const { container, getByTestId } = renderPane('/home/me/project/a.py', 'print(1)');
    const pre = getByTestId('highlighter');
    const wrapper = pre.parentElement as Element;
    const card = wrapper.parentElement as Element;
    const scroller = card.parentElement as Element;
    const pane = scroller.parentElement as Element;

    expect(classes(wrapper)).toEqual(expect.arrayContaining(['min-h-0', 'flex-1', 'overflow-auto']));
    expect(classes(card)).toEqual(expect.arrayContaining(['flex', 'flex-col', 'min-h-0', 'flex-1', 'overflow-hidden']));
    expect(classes(scroller)).toEqual(expect.arrayContaining(['flex', 'flex-col', 'min-h-0', 'flex-1', 'overflow-hidden']));
    expect(classes(pane)).toEqual(expect.arrayContaining(['flex', 'flex-col', 'min-h-0', 'flex-1']));
    expect(JSON.parse(pre.getAttribute('data-custom-style') ?? '{}')).not.toHaveProperty('minHeight');
    expectNoPercentageHeights(pre, container);
  });

  it('plain text view: the pre itself scrolls inside the card', () => {
    const { container } = renderPane('/home/me/project/notes.txt', 'line 1\nline 2');
    const pre = container.querySelector('pre') as Element;
    expect(pre.textContent).toContain('line 1');
    expect(classes(pre)).toEqual(expect.arrayContaining(['min-h-0', 'flex-1', 'overflow-auto']));
    const card = pre.parentElement as Element;
    expect(classes(card)).toEqual(expect.arrayContaining(['min-h-0', 'flex-1', 'overflow-hidden']));
    expectNoPercentageHeights(pre, container);
  });

  it('markdown preview: the article wrapper scrolls inside the card', () => {
    const { container } = renderPane('/home/me/project/README.md', '# Title');
    const article = container.querySelector('article') as Element;
    const wrapper = article.parentElement as Element;
    expect(classes(wrapper)).toEqual(expect.arrayContaining(['min-h-0', 'flex-1', 'overflow-auto']));
    expectNoPercentageHeights(article, container);
  });

  it('html preview: the iframe is a flex child, not h-full / min-h-[720px]', () => {
    const { container } = renderPane('/home/me/project/index.html', '<p>hi</p>');
    const iframe = container.querySelector('iframe') as Element;
    expect(classes(iframe)).toEqual(expect.arrayContaining(['min-h-0', 'flex-1']));
    expect(classes(iframe)).not.toContain('min-h-[720px]');
    expectNoPercentageHeights(iframe, container);
  });
});
