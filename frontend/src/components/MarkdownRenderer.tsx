import { isValidElement, memo, useEffect, useId, useRef, useState } from 'react';
import type { ReactNode } from 'react';
import ReactMarkdown from 'react-markdown';
import type { Components } from 'react-markdown';
import remarkGfm from 'remark-gfm';
import remarkMath from 'remark-math';
import rehypeKatex from 'rehype-katex';
import { Check, Copy } from 'lucide-react';

export interface MarkdownRendererProps {
  content: string;
  streaming?: boolean;
}

const REMARK_PLUGINS = [remarkGfm, remarkMath];
const REHYPE_PLUGINS = [rehypeKatex];
const COPY_RESET_MS = 1800;
const MIN_FROZEN_CHUNK_CHARS = 240;
const MIN_TAIL_LOOKAHEAD_CHARS = 12;

const FENCE_OPEN_RE = /^ {0,3}(`{3,}|~{3,})(.*)$/;
const LIST_ITEM_RE = /^ {0,3}(?:[-*+]|\d{1,9}[.)])\s/;
const INDENTED_LINE_RE = /^(?: {2,}|\t)/;
const LINK_DEF_RE = /^ {0,3}\[\^?[^\]]+\]:/;
const MATH_OPEN_RE = /^ {0,3}(\${2,})(.*)$/;

function extractNodeText(node: ReactNode): string {
  if (typeof node === 'string') return node;
  if (typeof node === 'number') return String(node);
  if (Array.isArray(node)) return node.map(extractNodeText).join('');
  if (isValidElement<{ children?: ReactNode }>(node)) {
    return extractNodeText(node.props.children);
  }
  return '';
}

interface CodeBlockProps {
  language: string;
  code: string;
}

function CodeBlock({ language, code }: CodeBlockProps) {
  const [copied, setCopied] = useState(false);
  const resetTimerRef = useRef<number | null>(null);

  useEffect(() => {
    return () => {
      if (resetTimerRef.current !== null) {
        window.clearTimeout(resetTimerRef.current);
      }
    };
  }, []);

  const handleCopy = () => {
    if (navigator.clipboard) {
      navigator.clipboard.writeText(code).catch(() => {});
    }
    setCopied(true);
    if (resetTimerRef.current !== null) {
      window.clearTimeout(resetTimerRef.current);
    }
    resetTimerRef.current = window.setTimeout(() => {
      setCopied(false);
      resetTimerRef.current = null;
    }, COPY_RESET_MS);
  };

  return (
    <div className="code-block">
      <div className="code-block-header">
        <span className="code-block-lang">{language || 'text'}</span>
        <button
          type="button"
          className={copied ? 'code-copy-btn copied' : 'code-copy-btn'}
          onClick={handleCopy}
          aria-label="Copy code"
        >
          {copied ? <Check size={13} /> : <Copy size={13} />}
          <span>{copied ? 'Copied' : 'Copy'}</span>
        </button>
      </div>
      <pre className="code-block-pre">
        <code className={language ? `language-${language}` : undefined}>{code}</code>
      </pre>
    </div>
  );
}

const MARKDOWN_COMPONENTS: Components = {
  pre({ children }) {
    if (isValidElement<{ className?: string; children?: ReactNode }>(children)) {
      const className = children.props.className ?? '';
      const language = /language-([^\s]+)/.exec(className)?.[1] ?? '';
      const code = extractNodeText(children.props.children).replace(/\n$/, '');
      return <CodeBlock language={language} code={code} />;
    }
    return <pre>{children}</pre>;
  },
  code({ className, children, node: _node, ...rest }) {
    const mergedClass = className ? `${className} inline-code` : 'inline-code';
    return (
      <code className={mergedClass} {...rest}>
        {children}
      </code>
    );
  },
  a({ node: _node, children, ...rest }) {
    return (
      <a target="_blank" rel="noopener noreferrer" {...rest}>
        {children}
      </a>
    );
  },
  table({ node: _node, children, ...rest }) {
    return (
      <div className="markdown-table-wrap">
        <table {...rest}>{children}</table>
      </div>
    );
  },
};

function isFenceClosingLine(line: string, fenceMarker: string): boolean {
  const trimmedStart = line.replace(/^ {0,3}/, '');
  const trimmedEnd = trimmedStart.trimEnd();
  if (trimmedEnd.length < fenceMarker.length) return false;
  const fenceChar = fenceMarker[0];
  for (let i = 0; i < trimmedEnd.length; i++) {
    if (trimmedEnd[i] !== fenceChar) return false;
  }
  return true;
}

const MAX_STREAMING_CACHE_ENTRIES = 64;

interface StreamingMarkdownCache {
  lastContent: string;
  frozenPrefix: string;
  frozen: string[];
  scannedOffset: number;
  tail: string;
}

const streamingMarkdownCacheMap = new Map<string, StreamingMarkdownCache>();

function setStreamingMarkdownCache(
  instanceId: string,
  entry: StreamingMarkdownCache,
): void {
  if (streamingMarkdownCacheMap.has(instanceId)) {
    streamingMarkdownCacheMap.delete(instanceId);
  }
  streamingMarkdownCacheMap.set(instanceId, entry);
  while (streamingMarkdownCacheMap.size > MAX_STREAMING_CACHE_ENTRIES) {
    const oldestKey = streamingMarkdownCacheMap.keys().next().value;
    if (oldestKey === undefined) break;
    streamingMarkdownCacheMap.delete(oldestKey);
  }
}

function resolveStreamingMarkdownChunks(
  instanceId: string,
  content: string,
): { frozen: string[]; tail: string } {
  const prevCache = streamingMarkdownCacheMap.get(instanceId) ?? null;

  if (prevCache !== null && prevCache.lastContent === content) {
    return { frozen: prevCache.frozen, tail: prevCache.tail };
  }

  const canResume =
    prevCache !== null &&
    prevCache.scannedOffset > 0 &&
    content.length >= prevCache.scannedOffset &&
    content.startsWith(prevCache.frozenPrefix);

  const baseFrozen = canResume ? prevCache.frozen : [];
  const startOffset = canResume ? prevCache.scannedOffset : 0;

  const { newFrozen, nextOffset, tail } = scanStreamingMarkdownTail(
    content,
    startOffset,
  );

  const frozen =
    newFrozen.length > 0
      ? baseFrozen.length > 0
        ? [...baseFrozen, ...newFrozen]
        : newFrozen
      : baseFrozen;

  setStreamingMarkdownCache(instanceId, {
    lastContent: content,
    frozenPrefix:
      nextOffset === startOffset && canResume
        ? prevCache.frozenPrefix
        : nextOffset > 0
          ? content.slice(0, nextOffset)
          : '',
    frozen,
    scannedOffset: nextOffset,
    tail,
  });

  return { frozen, tail };
}

// Splits a growing Markdown tail from `startOffset` into newly frozen top-level
// chunks so finished paragraphs, lists, math, and code blocks are never re-parsed.
function scanStreamingMarkdownTail(
  content: string,
  startOffset: number,
): {
  newFrozen: string[];
  nextOffset: number;
  tail: string;
} {
  if (content.length < MIN_FROZEN_CHUNK_CHARS + MIN_TAIL_LOOKAHEAD_CHARS) {
    return {
      newFrozen: [],
      nextOffset: startOffset,
      tail: startOffset === 0 ? content : content.slice(startOffset),
    };
  }

  const newFrozen: string[] = [];
  let chunkStart = startOffset;
  let blankRunStart = startOffset;
  let prevLineBlank = false;
  let lastBlockIsList = false;
  let fenceMarker: string | null = null;
  let mathMarker: string | null = null;

  let cursor = startOffset;
  const totalLen = content.length;

  while (cursor < totalLen) {
    const nlIdx = content.indexOf('\n', cursor);
    const hasNewline = nlIdx !== -1;
    const rawEnd = hasNewline ? nlIdx : totalLen;
    const lineEnd = rawEnd > cursor && content[rawEnd - 1] === '\r' ? rawEnd - 1 : rawEnd;
    const line = content.slice(cursor, lineEnd);
    const lineStart = cursor;
    cursor = hasNewline ? nlIdx + 1 : totalLen;

    if (fenceMarker !== null) {
      if (isFenceClosingLine(line, fenceMarker)) {
        fenceMarker = null;
      }
      prevLineBlank = false;
      continue;
    }

    if (mathMarker !== null) {
      if (line.trimEnd().endsWith(mathMarker)) {
        mathMarker = null;
      }
      prevLineBlank = false;
      continue;
    }

    if (line.trim().length === 0) {
      if (!prevLineBlank) {
        blankRunStart = lineStart;
      }
      prevLineBlank = true;
      continue;
    }

    const canFreezeBeforeLine =
      prevLineBlank &&
      blankRunStart - chunkStart >= MIN_FROZEN_CHUNK_CHARS &&
      (hasNewline || line.length >= MIN_TAIL_LOOKAHEAD_CHARS) &&
      !INDENTED_LINE_RE.test(line) &&
      !LINK_DEF_RE.test(line) &&
      !(lastBlockIsList && LIST_ITEM_RE.test(line));

    if (canFreezeBeforeLine) {
      newFrozen.push(content.slice(chunkStart, blankRunStart));
      chunkStart = lineStart;
      lastBlockIsList = false;
    }

    const fenceMatch = FENCE_OPEN_RE.exec(line);
    if (fenceMatch && (fenceMatch[1][0] === '~' || !fenceMatch[2].includes('`'))) {
      fenceMarker = fenceMatch[1];
      lastBlockIsList = false;
      prevLineBlank = false;
      continue;
    }

    const mathMatch = MATH_OPEN_RE.exec(line);
    if (mathMatch && !mathMatch[2].trimEnd().endsWith(mathMatch[1])) {
      mathMarker = mathMatch[1];
      lastBlockIsList = false;
      prevLineBlank = false;
      continue;
    }

    if (prevLineBlank || lineStart === chunkStart) {
      if (LIST_ITEM_RE.test(line)) {
        lastBlockIsList = true;
      } else if (!INDENTED_LINE_RE.test(line)) {
        lastBlockIsList = false;
      }
    } else if (LIST_ITEM_RE.test(line)) {
      lastBlockIsList = true;
    }

    prevLineBlank = false;
  }

  return {
    newFrozen,
    nextOffset: chunkStart,
    tail: content.slice(chunkStart),
  };
}

const MarkdownChunk = memo(function MarkdownChunk({ content }: { content: string }) {
  return (
    <ReactMarkdown
      remarkPlugins={REMARK_PLUGINS}
      rehypePlugins={REHYPE_PLUGINS}
      components={MARKDOWN_COMPONENTS}
    >
      {content}
    </ReactMarkdown>
  );
});

export const MarkdownRenderer = memo(function MarkdownRenderer({
  content,
  streaming = false,
}: MarkdownRendererProps) {
  const instanceId = useId();

  useEffect(() => {
    if (!streaming) {
      streamingMarkdownCacheMap.delete(instanceId);
    }
  }, [instanceId, streaming]);

  useEffect(() => {
    return () => {
      streamingMarkdownCacheMap.delete(instanceId);
    };
  }, [instanceId]);

  if (!streaming) {
    return (
      <div className="markdown-body">
        <MarkdownChunk content={content} />
      </div>
    );
  }

  const { frozen, tail } = resolveStreamingMarkdownChunks(instanceId, content);

  return (
    <div className="markdown-body">
      {frozen.map((block, idx) => (
        <MarkdownChunk key={idx} content={block} />
      ))}
      {tail.length > 0 && <MarkdownChunk content={tail} />}
    </div>
  );
});
