/** @jest-environment jsdom */

/**
 * How ChatMessage feeds markdown to react-markdown (which is ESM-only and stubbed in jest):
 * the SOURCE must reach it untouched (pre-escaping `<`, `>`, `&` is what made code show `&lt;=`),
 * and the tree sanitizer must run after raw HTML is parsed. The sanitizer itself is covered in
 * src/utils/__tests__/rehypeSanitizeLite.test.ts.
 */

import React from 'react';
import { beforeEach, describe, expect, it, jest } from '@jest/globals';
import { render } from '@testing-library/react';
import type { Message } from '@/types/chat';

const seen: Array<{ children: unknown; rehypePlugins: unknown[]; remarkPlugins: unknown[] }> = [];

jest.mock('@/store', () => ({
  useUIStore: Object.assign(jest.fn(), {
    getState: () => ({ setArtifactId: jest.fn(), setAgentPanelTab: jest.fn() }),
  }),
}));
jest.mock('@/i18n', () => ({ t: (key: string) => key }));
jest.mock('@/services/vision/imageAttachments', () => ({ buildImageDataUrl: () => '' }));
jest.mock('@/skills/resume/resumeFlow', () => ({
  normalizeResumeTemplateMarkdown: (content: string) => content,
  shouldRenderResumeTemplateCarousel: () => false,
}));
jest.mock('react-markdown', () => ({
  __esModule: true,
  default: (props: { children?: unknown; rehypePlugins?: unknown[]; remarkPlugins?: unknown[] }) => {
    seen.push({
      children: props.children,
      rehypePlugins: props.rehypePlugins ?? [],
      remarkPlugins: props.remarkPlugins ?? [],
    });
    return null;
  },
}));
jest.mock('../ChatImage', () => ({ ChatImage: () => null }));
jest.mock('../ArtifactsBadge', () => ({ ArtifactsBadge: () => null }));

import rehypeRaw from 'rehype-raw';
import { ChatMessage } from '../ChatMessage';
import { rehypeSanitizeLite } from '@/utils/rehypeSanitizeLite';

function assistant(content: string): Message {
  return { id: 'm1', role: 'assistant', content, timestamp: 1 };
}

describe('ChatMessage markdown pipeline', () => {
  beforeEach(() => {
    seen.length = 0;
  });

  it('hands the markdown source over unchanged (no pre-escaping of <, > and &)', () => {
    const source = 'raises `ValueError` when `n <= 0 && x > 1`; `Vec<String>` and AT&T\n\n```rust\nif a < b { x & y }\n```';
    render(<ChatMessage message={assistant(source)} />);
    expect(seen).toHaveLength(1);
    expect(seen[0].children).toBe(source);
  });

  it('sanitizes the parsed tree, after raw HTML has been parsed', () => {
    render(<ChatMessage message={assistant('hi <img src=x onerror=alert(1)>')} />);
    const plugins = seen[0].rehypePlugins;
    expect(plugins).toEqual([rehypeRaw, rehypeSanitizeLite]);
  });

  it('does not run a string-level sanitizer over the source', () => {
    // a payload that DOMPurify would have stripped now reaches the parser verbatim; it is the
    // tree sanitizer's job (tested separately) to remove it
    const payload = 'x <script>alert(1)</script>';
    render(<ChatMessage message={assistant(payload)} />);
    expect(seen[0].children).toBe(payload);
  });
});
