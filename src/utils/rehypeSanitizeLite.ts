/**
 * Allow-list sanitizer for rendered markdown, run on the syntax tree AFTER `rehype-raw`.
 *
 * Why not sanitize the markdown source with DOMPurify (what the chat used to do): DOMPurify returns
 * an HTML string, so every `<`, `>` and `&` of plain text comes back as `&lt;`, `&gt;`, `&amp;`.
 * The markdown parser decodes those entities in prose but NOT inside code spans and code blocks,
 * so code showed `n &lt;= 0`, `Vec&lt;String&gt;`, `&amp;&amp;`. Sanitizing the tree instead keeps
 * every text node exactly as written (React escapes it on output) and still removes anything an
 * author could use to run script: unknown/dangerous elements, event handlers, `style`, unsafe URLs.
 */
import { isSafeMarkdownHref } from '@/utils/markdownSafety';

/** The few fields of a hast node used here (the full types are not a direct dependency). */
export interface HastNode {
  type: string;
  tagName?: string;
  properties?: Record<string, unknown>;
  children?: HastNode[];
  value?: string;
}

const ALLOWED_TAGS = new Set([
  'a', 'abbr', 'b', 'blockquote', 'br', 'caption', 'code', 'col', 'colgroup', 'dd', 'del',
  'details', 'div', 'dl', 'dt', 'em', 'figcaption', 'figure', 'h1', 'h2', 'h3', 'h4', 'h5', 'h6',
  'hr', 'i', 'img', 'input', 'ins', 'kbd', 'li', 'mark', 'ol', 'p', 'pre', 'q', 's', 'samp',
  'section', 'small', 'span', 'strike', 'strong', 'sub', 'summary', 'sup', 'table', 'tbody', 'td',
  'tfoot', 'th', 'thead', 'tr', 'u', 'ul', 'var', 'wbr',
]);

/** Removed together with everything inside them (their content is code or markup, not prose). */
const DROP_WITH_CONTENT = new Set([
  'script', 'style', 'iframe', 'object', 'embed', 'applet', 'noscript', 'template', 'title',
  'textarea', 'select', 'option', 'svg', 'math', 'frame', 'frameset', 'head', 'xmp', 'plaintext',
]);

/** Attributes allowed per tag (hast property names, camelCase). */
const TAG_ATTRS: Record<string, string[]> = {
  a: ['href', 'title'],
  img: ['src', 'alt', 'title', 'width', 'height'],
  td: ['align', 'colSpan', 'rowSpan'],
  th: ['align', 'colSpan', 'rowSpan'],
  ol: ['start'],
  details: ['open'],
  input: ['type', 'checked', 'disabled'],
};

/** Classes markdown itself produces (`language-*` on code, GFM task lists, footnotes). */
const ALLOWED_CLASS = /^(language-[\w+#.-]+|task-list-item|contains-task-list|footnotes|sr-only)$/;

const URL_ATTRS = new Set(['href', 'src']);

/** Produced by remark-gfm footnotes (`id` is only accepted with the `user-content-` prefix). */
const FOOTNOTE_ATTRS = new Set(['dataFootnoteRef', 'dataFootnoteBackref', 'ariaDescribedBy', 'ariaLabel']);

function cleanProperties(tag: string, props: Record<string, unknown> | undefined): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  if (!props) return out;
  const allowed = TAG_ATTRS[tag] ?? [];
  for (const [name, value] of Object.entries(props)) {
    if (name === 'className') {
      const classes = (Array.isArray(value) ? value : [value]).filter(
        (c): c is string => typeof c === 'string' && ALLOWED_CLASS.test(c),
      );
      if (classes.length > 0) out.className = classes;
      continue;
    }
    if (name === 'id') {
      if (typeof value === 'string' && value.startsWith('user-content-')) out.id = value;
      continue;
    }
    if (FOOTNOTE_ATTRS.has(name)) {
      if (typeof value === 'string' || typeof value === 'boolean') out[name] = value;
      continue;
    }
    if (!allowed.includes(name)) continue;
    if (URL_ATTRS.has(name) && !(typeof value === 'string' && isSafeMarkdownHref(value))) continue;
    out[name] = value;
  }
  // Only GFM task-list checkboxes may be inputs.
  if (tag === 'input' && out.type !== 'checkbox') return { type: 'invalid' };
  return out;
}

/** Sanitized children of `node`: drops disallowed nodes, unwraps unknown elements. */
function cleanChildren(children: HastNode[]): HastNode[] {
  const out: HastNode[] = [];
  for (const child of children) {
    if (child.type === 'text') {
      out.push(child);
      continue;
    }
    if (child.type !== 'element' || typeof child.tagName !== 'string') {
      continue; // comments, doctypes, raw nodes, anything unexpected
    }
    const tag = child.tagName.toLowerCase();
    if (DROP_WITH_CONTENT.has(tag)) continue;
    const inner = cleanChildren(child.children ?? []);
    if (!ALLOWED_TAGS.has(tag)) {
      out.push(...inner); // unknown element: keep its text, lose the wrapper
      continue;
    }
    const properties = cleanProperties(tag, child.properties);
    if (tag === 'input' && properties.type === 'invalid') continue;
    out.push({ ...child, tagName: tag, properties, children: inner });
  }
  return out;
}

/** Sanitize a whole tree (pure: returns a new tree). Exported for tests. */
export function sanitizeHast<T extends HastNode>(tree: T): T {
  return { ...tree, children: cleanChildren(tree.children ?? []) };
}

/** unified/rehype plugin: put it AFTER `rehype-raw`. */
export function rehypeSanitizeLite() {
  return (tree: HastNode) => sanitizeHast(tree);
}
