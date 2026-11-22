import {
  createContext,
  isValidElement,
  memo,
  useCallback,
  useContext,
  useEffect,
  useId,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from 'react';
import type { AnchorHTMLAttributes, ReactNode } from 'react';
import ReactMarkdown from 'react-markdown';
import type { Components } from 'react-markdown';
import remarkGfm from 'remark-gfm';
import remarkMath from 'remark-math';
import rehypeKatex from 'rehype-katex';
import { Check, Copy, Globe, ZoomIn } from 'lucide-react';
import type { LightboxImage, OpenFileRequest } from '../types';
import { isLocalhostUrl } from '../utils/browserUrls';
import { parseFileLinkHref, splitFilePath } from '../utils/filePaths';
import { highlightCodeBlockHtml } from '../utils/syntaxHighlight';
import { FileTypeIcon } from './FileTypeIcon';

export interface MarkdownRendererProps {
  content: string;
  streaming?: boolean;
  onPreviewImages?: (images: LightboxImage[], index: number) => void;
  onOpenFile?: (req: OpenFileRequest) => void;
  onOpenBrowserUrl?: (url: string) => void;
}

interface MarkdownRenderContextValue {
  onOpenFile?: (req: OpenFileRequest) => void;
  onOpenBrowserUrl?: (url: string) => void;
  streaming: boolean;
}

const MarkdownRenderContext = createContext<MarkdownRenderContextValue>({ streaming: false });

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
  const { streaming } = useContext(MarkdownRenderContext);
  const [copied, setCopied] = useState(false);
  const resetTimerRef = useRef<number | null>(null);

  const highlighted = useMemo(
    () => (!streaming && language ? highlightCodeBlockHtml(code, language) : null),
    [code, language, streaming],
  );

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
        {highlighted !== null ? (
          <code
            className={language ? `language-${language} hljs` : 'hljs'}
            dangerouslySetInnerHTML={{ __html: highlighted }}
          />
        ) : (
          <code className={language ? `language-${language}` : undefined}>{code}</code>
        )}
      </pre>
    </div>
  );
}

const SAFE_DATA_IMAGE_RE = /^data:image\/(?:png|jpe?g|webp|gif|bmp|avif)(?:[;,]|$)/i;
const FILE_SCHEME_RE = /^file:/i;
const WINDOWS_ABS_PATH_RE = /^[A-Za-z]:[\\/]/;

function safeMarkdownUrlTransform(url: string): string {
  const trimmed = url.trim();
  if (!trimmed) return '';

  if (FILE_SCHEME_RE.test(trimmed) || WINDOWS_ABS_PATH_RE.test(trimmed)) {
    return trimmed;
  }

  const colon = trimmed.indexOf(':');
  if (colon === -1) return trimmed;

  const firstDelimiter = trimmed.search(/[/?#]/);
  if (firstDelimiter !== -1 && colon > firstDelimiter) {
    return trimmed;
  }

  const scheme = trimmed.slice(0, colon + 1).toLowerCase();
  if (scheme === 'http:' || scheme === 'https:' || scheme === 'mailto:') {
    return trimmed;
  }
  if (scheme === 'data:' && SAFE_DATA_IMAGE_RE.test(trimmed)) {
    return trimmed;
  }
  return '';
}

type MarkdownImageClickHandler = (
  src: string,
  alt: string,
  cardEl: HTMLElement,
) => void;

const MarkdownImagePreviewContext = createContext<MarkdownImageClickHandler | null>(null);

interface MarkdownImageProps {
  src?: string;
  alt?: string;
}

function MarkdownImage({ src, alt }: MarkdownImageProps) {
  const onImageClick = useContext(MarkdownImagePreviewContext);
  if (typeof src !== 'string' || src.trim().length === 0) {
    return null;
  }

  const resolvedAlt =
    typeof alt === 'string' && alt.trim().length > 0 ? alt : 'Generated image';

  if (!onImageClick) {
    return (
      <span className="markdown-image-card markdown-image-card-static">
        <img src={src} alt={resolvedAlt} loading="lazy" decoding="async" />
      </span>
    );
  }

  return (
    <button
      type="button"
      className="markdown-image-card"
      onClick={(event) => onImageClick(src, resolvedAlt, event.currentTarget)}
      aria-label={`Preview ${resolvedAlt}`}
      title={resolvedAlt}
    >
      <img src={src} alt={resolvedAlt} loading="lazy" decoding="async" />
      <span className="markdown-image-zoom-badge" aria-hidden="true">
        <ZoomIn size={15} />
      </span>
    </button>
  );
}

function MarkdownLink({
  href,
  children,
  ...rest
}: AnchorHTMLAttributes<HTMLAnchorElement>) {
  const { onOpenFile, onOpenBrowserUrl } = useContext(MarkdownRenderContext);

  if (href && onOpenFile) {
    const parsed = parseFileLinkHref(href);
    if (parsed !== null) {
      const { fileName } = splitFilePath(parsed.path);
      const lineSuffix =
        parsed.lineStart != null
          ? parsed.lineEnd && parsed.lineEnd !== parsed.lineStart
            ? `:${parsed.lineStart}-${parsed.lineEnd}`
            : `:${parsed.lineStart}`
          : '';
      const tooltipPath = `${parsed.path}${lineSuffix}`;

      return (
        <a
          href={href}
          className="md-file-link"
          title={tooltipPath}
          onClick={(e) => {
            e.preventDefault();
            e.stopPropagation();
            onOpenFile(parsed);
          }}
        >
          <FileTypeIcon fileName={fileName} size={13} className="md-file-link-icon" />
          <span className="md-file-link-label">{children}</span>
        </a>
      );
    }
  }

  if (href && onOpenBrowserUrl && isLocalhostUrl(href)) {
    return (
      <a
        href={href}
        className="md-browser-link"
        title={`Open in Browser (${href})`}
        onClick={(e) => {
          if (e.metaKey || e.ctrlKey || e.shiftKey || e.altKey || e.button !== 0) {
            return;
          }
          e.preventDefault();
          e.stopPropagation();
          onOpenBrowserUrl(href);
        }}
      >
        <Globe size={13} className="md-browser-link-icon" />
        <span className="md-browser-link-label">{children}</span>
      </a>
    );
  }

  return (
    <a href={href} target="_blank" rel="noopener noreferrer" {...rest}>
      {children}
    </a>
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
  a({ node: _node, ...rest }) {
    return <MarkdownLink {...rest} />;
  },
  img({ src, alt }) {
    return <MarkdownImage src={src} alt={alt} />;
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
      urlTransform={safeMarkdownUrlTransform}
    >
      {content}
    </ReactMarkdown>
  );
});

export const MarkdownRenderer = memo(function MarkdownRenderer({
  content,
  streaming = false,
  onPreviewImages,
  onOpenFile,
  onOpenBrowserUrl,
}: MarkdownRendererProps) {
  const instanceId = useId();
  const bodyRef = useRef<HTMLDivElement | null>(null);
  const onPreviewImagesRef = useRef(onPreviewImages);
  useLayoutEffect(() => {
    onPreviewImagesRef.current = onPreviewImages;
  }, [onPreviewImages]);

  const renderContextValue = useMemo<MarkdownRenderContextValue>(
    () => ({ onOpenFile, onOpenBrowserUrl, streaming }),
    [onOpenFile, onOpenBrowserUrl, streaming],
  );

  const handleImageClick = useCallback(
    (src: string, alt: string, cardEl: HTMLElement) => {
      const preview = onPreviewImagesRef.current;
      if (!preview) return;
      const bodyEl = bodyRef.current;
      if (bodyEl) {
        const clickedImg = cardEl.querySelector('img');
        const allImgs = Array.from(
          bodyEl.querySelectorAll<HTMLImageElement>('.markdown-image-card img'),
        );
        const gallery: LightboxImage[] = [];
        let clickedIndex = -1;
        for (const imgEl of allImgs) {
          const imgSrc = imgEl.getAttribute('src') || imgEl.src;
          if (!imgSrc) continue;
          if (imgEl === clickedImg) {
            clickedIndex = gallery.length;
          }
          gallery.push({
            src: imgSrc,
            alt: imgEl.alt || 'Generated image',
          });
        }
        if (gallery.length > 0 && clickedIndex >= 0) {
          preview(gallery, clickedIndex);
          return;
        }
      }
      preview([{ src, alt: alt || 'Generated image' }], 0);
    },
    [],
  );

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

  const previewContextValue = onPreviewImages ? handleImageClick : null;

  if (!streaming) {
    return (
      <MarkdownRenderContext.Provider value={renderContextValue}>
        <MarkdownImagePreviewContext.Provider value={previewContextValue}>
          <div className="markdown-body" ref={bodyRef}>
            <MarkdownChunk content={content} />
          </div>
        </MarkdownImagePreviewContext.Provider>
      </MarkdownRenderContext.Provider>
    );
  }

  const { frozen, tail } = resolveStreamingMarkdownChunks(instanceId, content);

  return (
    <MarkdownRenderContext.Provider value={renderContextValue}>
      <MarkdownImagePreviewContext.Provider value={previewContextValue}>
        <div className="markdown-body" ref={bodyRef}>
          {frozen.map((block, idx) => (
            <MarkdownChunk key={idx} content={block} />
          ))}
          {tail.length > 0 && <MarkdownChunk content={tail} />}
        </div>
      </MarkdownImagePreviewContext.Provider>
    </MarkdownRenderContext.Provider>
  );
});
