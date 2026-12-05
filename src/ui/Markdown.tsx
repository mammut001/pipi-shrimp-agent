import { memo } from 'react';
import ReactMarkdown from 'react-markdown';
import remarkGfm from 'remark-gfm';

/** Only web links are clickable; anything else (javascript:, file:, data:) renders as text. */
const safeHref = (href?: string) => (href && /^(https?:|mailto:)/i.test(href) ? href : undefined);

/** Assistant text as GitHub-flavoured markdown. Raw HTML is not rendered. */
export const Markdown = memo(function Markdown({ text }: { text: string }) {
  return (
    <div className="prose prose-sm prose-stone max-w-none break-words prose-pre:bg-stone-900 prose-pre:text-stone-100">
      <ReactMarkdown
        remarkPlugins={[remarkGfm]}
        components={{
          a: ({ href, children }) => (
            <a href={safeHref(href)} target="_blank" rel="noreferrer">
              {children}
            </a>
          ),
        }}
      >
        {text}
      </ReactMarkdown>
    </div>
  );
});
