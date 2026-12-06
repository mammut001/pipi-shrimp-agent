import { useEffect, useRef, useState } from 'react';

import { toolResultText, toolSummary, truncate } from '@/lib/format';
import type { Block } from '@/lib/transcript';
import { Markdown } from './Markdown';

/** A screenshot a tool returned: small until clicked. */
function Shot({ src }: { src: string }) {
  const [big, setBig] = useState(false);
  return (
    <img
      src={src}
      alt="tool screenshot"
      onClick={() => setBig(!big)}
      className={`rounded-md border border-stone-200 ${big ? 'w-full cursor-zoom-out' : 'max-h-40 cursor-zoom-in'}`}
      data-testid="tool-image"
    />
  );
}

function ToolBlock({ b }: { b: Extract<Block, { kind: 'tool' }> }) {
  const state = b.result === null ? 'running' : b.isError ? 'error' : 'ok';
  const dot = state === 'running' ? 'bg-amber-400 animate-pulse' : state === 'error' ? 'bg-red-500' : 'bg-emerald-500';
  const shots = b.images.filter((img) => img.mimeType.startsWith('image/'));
  return (
    <div className="space-y-1">
      <details className="group rounded-md border border-stone-200 bg-stone-50 text-xs" data-testid="tool-block">
        <summary className="flex cursor-pointer list-none items-center gap-2 px-2 py-1 font-mono text-stone-700">
          <span className={`h-1.5 w-1.5 shrink-0 rounded-full ${dot}`} />
          <span className="truncate">{truncate(toolSummary(b.name, b.args), 160)}</span>
        </summary>
        <div className="space-y-1 border-t border-stone-200 px-2 py-1.5">
          <pre className="max-h-40 overflow-auto whitespace-pre-wrap font-mono text-[11px] text-stone-500">{b.args}</pre>
          {b.result !== null && (
            <pre className={`max-h-72 overflow-auto whitespace-pre-wrap font-mono text-[11px] ${b.isError ? 'text-red-700' : 'text-stone-700'}`}>
              {toolResultText(b.result) || '(no output)'}
            </pre>
          )}
        </div>
      </details>
      {shots.map((img, i) => (
        <Shot key={i} src={`data:${img.mimeType};base64,${img.data}`} />
      ))}
    </div>
  );
}

function BlockView({ b }: { b: Block }) {
  switch (b.kind) {
    case 'user':
      return (
        <div className="ml-auto max-w-[85%] whitespace-pre-wrap rounded-2xl bg-stone-100 px-3.5 py-2 text-sm text-stone-900" data-testid="user-block">
          {b.text}
        </div>
      );
    case 'assistant':
      return <Markdown text={b.text} />;
    case 'reasoning':
      return (
        <details className="text-xs text-stone-500">
          <summary className="cursor-pointer select-none">thinking</summary>
          <p className="mt-1 whitespace-pre-wrap border-l-2 border-stone-200 pl-2">{b.text}</p>
        </details>
      );
    case 'tool':
      return <ToolBlock b={b} />;
    case 'notice':
      return <pre className="whitespace-pre-wrap font-mono text-xs text-stone-500" data-testid="notice-block">{b.text}</pre>;
    case 'error':
      return <p className="whitespace-pre-wrap rounded-md bg-red-50 px-2 py-1 text-sm text-red-700">{b.text}</p>;
    case 'agent':
      return (
        <p className="font-mono text-xs text-violet-700">
          {b.status === null ? '↳ spawned ' : '↳ '}
          {b.text}
        </p>
      );
  }
}

/** The conversation, newest at the bottom; follows the tail unless the user scrolled up. */
export function Transcript({ blocks, empty }: { blocks: Block[]; empty: React.ReactNode }) {
  const ref = useRef<HTMLDivElement>(null);
  const pinned = useRef(true);
  useEffect(() => {
    const el = ref.current;
    if (el && pinned.current) el.scrollTop = el.scrollHeight;
  }, [blocks]);
  return (
    <div
      ref={ref}
      className="min-h-0 flex-1 overflow-y-auto"
      onScroll={(e) => {
        const el = e.currentTarget;
        pinned.current = el.scrollHeight - el.scrollTop - el.clientHeight < 40;
      }}
    >
      <div className="mx-auto flex max-w-3xl flex-col gap-3 px-6 py-6">
        {blocks.length === 0 ? empty : blocks.map((b, i) => <BlockView key={i} b={b} />)}
      </div>
    </div>
  );
}
