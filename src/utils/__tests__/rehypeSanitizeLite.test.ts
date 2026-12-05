import { describe, expect, it } from '@jest/globals';
import { rehypeSanitizeLite, sanitizeHast, type HastNode } from '../rehypeSanitizeLite';

const text = (value: string): HastNode => ({ type: 'text', value });
const el = (tagName: string, properties: Record<string, unknown> = {}, ...children: HastNode[]): HastNode => ({
  type: 'element',
  tagName,
  properties,
  children,
});
const root = (...children: HastNode[]): HastNode => ({ type: 'root', children });

/** Every element in the tree, depth first. */
function elements(node: HastNode): HastNode[] {
  return (node.children ?? []).flatMap((c) => (c.type === 'element' ? [c, ...elements(c)] : []));
}
function textOf(node: HastNode): string {
  return (node.children ?? []).map((c) => (c.type === 'text' ? c.value : textOf(c))).join('');
}

describe('text is never rewritten (the `&lt;=` bug)', () => {
  it('keeps <, > and & inside code exactly as written', () => {
    const src = 'n <= 0 && Vec<String> > 1 &amp; "q"';
    const out = sanitizeHast(root(el('p', {}, el('code', {}, text(src)))));
    expect(textOf(out)).toBe(src);
  });

  it('keeps code blocks and their language class', () => {
    const out = sanitizeHast(
      root(el('pre', {}, el('code', { className: ['language-rust'] }, text('if a < b { x & y }')))),
    );
    const code = elements(out).find((e) => e.tagName === 'code')!;
    expect(code.properties?.className).toEqual(['language-rust']);
    expect(textOf(code)).toBe('if a < b { x & y }');
  });
});

describe('dangerous markup is removed', () => {
  it('drops script, style, iframe, object, embed and svg with their content', () => {
    for (const tag of ['script', 'style', 'iframe', 'object', 'embed', 'svg', 'math', 'template']) {
      const out = sanitizeHast(root(el('p', {}, text('hi'), el(tag, {}, text('evil()')))));
      expect(elements(out).map((e) => e.tagName)).toEqual(['p']);
      expect(textOf(out)).toBe('hi');
    }
  });

  it('removes event handlers, style and unknown attributes but keeps safe ones', () => {
    const out = sanitizeHast(
      root(el('img', { src: 'https://x/y.png', alt: 'a', onerror: 'pwn()', onClick: 'pwn()', style: 'x', id: 'dom-clobber' })),
    );
    const img = elements(out)[0];
    expect(img.properties).toEqual({ src: 'https://x/y.png', alt: 'a' });
  });

  it('removes javascript:, data: and vbscript: URLs (also with tricks) but keeps the element', () => {
    for (const href of ['javascript:alert(1)', ' JavaScript:alert(1)', 'java\tscript:alert(1)', 'data:text/html;base64,AAAA', 'vbscript:x']) {
      const out = sanitizeHast(root(el('a', { href, title: 't' }, text('x'))));
      const a = elements(out)[0];
      expect(a.properties).toEqual({ title: 't' });
      expect(textOf(a)).toBe('x');
    }
    const ok = elements(sanitizeHast(root(el('a', { href: 'https://example.com' }, text('x')))))[0];
    expect(ok.properties?.href).toBe('https://example.com');
    for (const href of ['mailto:a@b.c', '/relative', '#anchor']) {
      expect(elements(sanitizeHast(root(el('a', { href }))))[0].properties?.href).toBe(href);
    }
  });

  it('unwraps unknown elements but keeps their text', () => {
    const out = sanitizeHast(root(el('p', {}, el('blink', {}, text('look')), text(' here'))));
    expect(elements(out).map((e) => e.tagName)).toEqual(['p']);
    expect(textOf(out)).toBe('look here');
  });

  it('removes comments, doctypes and raw nodes', () => {
    const out = sanitizeHast(
      root({ type: 'comment', value: 'x' }, { type: 'doctype' }, { type: 'raw', value: '<script>' }, text('kept')),
    );
    expect(out.children).toEqual([text('kept')]);
  });

  it('only lets markdown-produced classes through', () => {
    const out = sanitizeHast(root(el('div', { className: ['language-js', 'fixed', 'inset-0', 'task-list-item'] })));
    expect(elements(out)[0].properties?.className).toEqual(['language-js', 'task-list-item']);
    const none = sanitizeHast(root(el('div', { className: ['fixed', 'z-50'] })));
    expect(elements(none)[0].properties).toEqual({});
  });

  it('only keeps checkbox inputs (GFM task lists)', () => {
    const out = sanitizeHast(
      root(
        el('input', { type: 'checkbox', checked: true, disabled: true, name: 'x' }),
        el('input', { type: 'text', value: 'x' }),
        el('input', { type: 'password' }),
      ),
    );
    const inputs = elements(out);
    expect(inputs).toHaveLength(1);
    expect(inputs[0].properties).toEqual({ type: 'checkbox', checked: true, disabled: true });
  });
});

describe('benign markup survives', () => {
  it('keeps tables, lists, details and emphasis', () => {
    const tree = root(
      el('table', {}, el('thead', {}, el('tr', {}, el('th', { align: 'left' }, text('h')))), el('tbody', {}, el('tr', {}, el('td', { colSpan: 2 }, text('c'))))),
      el('ol', { start: 3 }, el('li', {}, el('strong', {}, text('b')))),
      el('details', { open: true }, el('summary', {}, text('s')), el('p', {}, text('body'))),
    );
    const out = sanitizeHast(tree);
    expect(elements(out).map((e) => e.tagName)).toEqual(elements(tree).map((e) => e.tagName));
    expect(elements(out).find((e) => e.tagName === 'td')?.properties).toEqual({ colSpan: 2 });
    expect(elements(out).find((e) => e.tagName === 'ol')?.properties).toEqual({ start: 3 });
  });

  it('keeps footnote ids only with the markdown prefix', () => {
    const out = sanitizeHast(
      root(el('a', { href: '#user-content-fn-1', id: 'user-content-fnref-1', dataFootnoteRef: true }, text('1')), el('p', { id: 'main-app-root' })),
    );
    const [a, p] = elements(out);
    expect(a.properties).toEqual({ href: '#user-content-fn-1', id: 'user-content-fnref-1', dataFootnoteRef: true });
    expect(p.properties).toEqual({});
  });
});

describe('rehypeSanitizeLite plugin', () => {
  it('returns a sanitized tree and leaves the input untouched', () => {
    const input = root(el('p', {}, el('script', {}, text('x'))));
    const out = rehypeSanitizeLite()(input);
    expect(elements(out as HastNode).map((e) => e.tagName)).toEqual(['p']);
    expect(elements(input).map((e) => e.tagName)).toEqual(['p', 'script']);
  });
});
