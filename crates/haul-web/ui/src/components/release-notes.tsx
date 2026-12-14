import type { ReactNode } from 'react';

const SAFE_LINK = /^https?:\/\//i;

// Inline Markdown subset used in release notes: `code`, **bold**, *italic*,
// and [label](https://...) links. Everything else renders as plain text.
function inline(text: string): ReactNode[] {
  const out: ReactNode[] = [];
  const token = /`([^`]+)`|\*\*([^*]+)\*\*|\*([^*]+)\*|\[([^\]]+)\]\(([^)\s]+)\)/g;
  let at = 0;
  let key = 0;
  for (const m of text.matchAll(token)) {
    const start = m.index ?? 0;
    if (start > at) out.push(text.slice(at, start));
    const [, code, bold, italic, label, href] = m;
    if (code !== undefined) {
      out.push(
        <code key={key++} className="rounded bg-muted px-1 font-mono text-[0.9em]">
          {code}
        </code>,
      );
    } else if (bold !== undefined) {
      out.push(<strong key={key++}>{bold}</strong>);
    } else if (italic !== undefined) {
      out.push(<em key={key++}>{italic}</em>);
    } else if (label !== undefined && href !== undefined) {
      out.push(
        SAFE_LINK.test(href) ? (
          <a key={key++} href={href} target="_blank" rel="noreferrer" className="underline underline-offset-2">
            {label}
          </a>
        ) : (
          label
        ),
      );
    }
    at = start + m[0].length;
  }
  if (at < text.length) out.push(text.slice(at));
  return out;
}

type Block =
  | { kind: 'heading'; text: string }
  | { kind: 'ul'; items: string[] }
  | { kind: 'ol'; items: string[] }
  | { kind: 'p'; text: string };

export function parseReleaseNotes(markdown: string): Block[] {
  const blocks: Block[] = [];
  const lines = markdown.replace(/\r\n?/g, '\n').split('\n');
  let i = 0;
  while (i < lines.length) {
    const line = (lines[i] ?? '').trim();
    if (!line) {
      i++;
      continue;
    }
    const heading = line.match(/^#{1,3}\s+(.*)$/);
    if (heading) {
      blocks.push({ kind: 'heading', text: (heading[1] ?? '').trim() });
      i++;
      continue;
    }
    if (/^[-*+]\s+/.test(line)) {
      const items: string[] = [];
      while (i < lines.length && /^[-*+]\s+/.test((lines[i] ?? '').trim())) {
        items.push((lines[i] ?? '').trim().replace(/^[-*+]\s+/, ''));
        i++;
      }
      blocks.push({ kind: 'ul', items });
      continue;
    }
    if (/^\d+\.\s+/.test(line)) {
      const items: string[] = [];
      while (i < lines.length && /^\d+\.\s+/.test((lines[i] ?? '').trim())) {
        items.push((lines[i] ?? '').trim().replace(/^\d+\.\s+/, ''));
        i++;
      }
      blocks.push({ kind: 'ol', items });
      continue;
    }
    const para: string[] = [];
    while (i < lines.length) {
      const cur = (lines[i] ?? '').trim();
      if (!cur || /^#{1,3}\s+/.test(cur) || /^[-*+]\s+/.test(cur) || /^\d+\.\s+/.test(cur)) break;
      para.push(cur);
      i++;
    }
    blocks.push({ kind: 'p', text: para.join(' ') });
  }
  return blocks;
}

export function ReleaseNotes({ notes }: { notes: string }) {
  const blocks = parseReleaseNotes(notes);
  let blockId = 0;
  return (
    <>
      {blocks.map((b) => {
        const k = `${b.kind}-${blockId++}`;
        if (b.kind === 'heading') {
          return (
            <h3 key={k} className="mt-3 mb-1 font-semibold first:mt-0">
              {inline(b.text)}
            </h3>
          );
        }
        if (b.kind === 'ul') {
          let itemId = 0;
          return (
            <ul key={k} className="my-1.5 list-disc space-y-1 pl-5">
              {b.items.map((item) => (
                <li key={`${k}-${itemId++}`}>{inline(item)}</li>
              ))}
            </ul>
          );
        }
        if (b.kind === 'ol') {
          let itemId = 0;
          return (
            <ol key={k} className="my-1.5 list-decimal space-y-1 pl-5">
              {b.items.map((item) => (
                <li key={`${k}-${itemId++}`}>{inline(item)}</li>
              ))}
            </ol>
          );
        }
        return (
          <p key={k} className="my-1.5">
            {inline(b.text)}
          </p>
        );
      })}
    </>
  );
}
