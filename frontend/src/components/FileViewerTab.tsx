import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
  AlertCircle,
  Check,
  Copy,
  ExternalLink,
  FileArchive,
  FileX2,
  Folder,
  FolderOpen,
  Loader2,
  RotateCw,
} from 'lucide-react';
import type { FileReadResponse, LightboxImage, OpenFileRequest } from '../types';
import { api } from '../api/client';
import {
  formatByteSize,
  isHtmlFilePath,
  normalizeFilePathKey,
  splitFilePath,
} from '../utils/filePaths';
import { highlightCodeLines } from '../utils/syntaxHighlight';
import { FileTypeIcon } from './FileTypeIcon';
import { MarkdownRenderer } from './MarkdownRenderer';

export interface FileViewerTabProps {
  path: string;
  chatId: string | null;
  projectPath?: string | null;
  lineStart?: number | null;
  lineEnd?: number | null;
  focusSeq?: number;
  revision: number;
  assetRevision?: number;
  isRemote?: boolean;
  onOpenFile: (req: OpenFileRequest) => void;
  onPreviewImages?: (images: LightboxImage[], index: number) => void;
}

const SPINNER_DELAY_MS = 300;
const COPY_RESET_MS = 1500;

export const FileViewerTab = memo(function FileViewerTab({
  path,
  chatId,
  projectPath,
  lineStart,
  lineEnd,
  focusSeq,
  revision,
  assetRevision = 0,
  isRemote = false,
  onOpenFile,
  onPreviewImages,
}: FileViewerTabProps) {
  const [data, setData] = useState<FileReadResponse | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [showSpinner, setShowSpinner] = useState(false);
  const [viewMode, setViewMode] = useState<'preview' | 'raw'>(lineStart != null ? 'raw' : 'preview');
  const [iframeReloadNonce, setIframeReloadNonce] = useState(0);
  const [copied, setCopied] = useState(false);
  const [revealing, setRevealing] = useState(false);
  const [retryCounter, setRetryCounter] = useState(0);

  const bodyRef = useRef<HTMLDivElement | null>(null);
  const requestIdRef = useRef(0);
  const loadedKeyRef = useRef<string | null>(null);
  const hasDataRef = useRef(false);
  const pendingScrollRestoreRef = useRef<{ top: number; left: number } | null>(null);
  const copyTimerRef = useRef<number | null>(null);
  const prevPathRef = useRef(path);

  hasDataRef.current = data !== null;

  useEffect(() => {
    return () => {
      if (copyTimerRef.current !== null) {
        window.clearTimeout(copyTimerRef.current);
      }
    };
  }, []);

  useEffect(() => {
    if (prevPathRef.current !== path) {
      prevPathRef.current = path;
      setViewMode(lineStart != null ? 'raw' : 'preview');
      setIframeReloadNonce(0);
    } else if (lineStart != null) {
      setViewMode('raw');
    }
  }, [path, lineStart, focusSeq]);

  useEffect(() => {
    const fileKey = `${chatId ?? ''}::${path}`;
    const isSilentRefresh = loadedKeyRef.current === fileKey && hasDataRef.current;
    const reqId = ++requestIdRef.current;
    let spinnerTimer: number | null = null;

    if (!isSilentRefresh) {
      loadedKeyRef.current = fileKey;
      pendingScrollRestoreRef.current = null;
      setData(null);
      setLoadError(null);
      setShowSpinner(false);
      spinnerTimer = window.setTimeout(() => {
        if (requestIdRef.current === reqId) {
          setShowSpinner(true);
        }
      }, SPINNER_DELAY_MS);
    }

    api
      .readFile(path, chatId)
      .then((res) => {
        if (requestIdRef.current !== reqId) return;
        if (spinnerTimer !== null) {
          window.clearTimeout(spinnerTimer);
          spinnerTimer = null;
        }
        if (isSilentRefresh && bodyRef.current) {
          pendingScrollRestoreRef.current = {
            top: bodyRef.current.scrollTop,
            left: bodyRef.current.scrollLeft,
          };
        }
        setShowSpinner(false);
        setLoadError(null);
        setData(res);
      })
      .catch((err: unknown) => {
        if (requestIdRef.current !== reqId) return;
        if (spinnerTimer !== null) {
          window.clearTimeout(spinnerTimer);
          spinnerTimer = null;
        }
        setShowSpinner(false);
        if (!isSilentRefresh) {
          setData(null);
          setLoadError(err instanceof Error ? err.message : String(err));
        }
      });

    return () => {
      if (spinnerTimer !== null) {
        window.clearTimeout(spinnerTimer);
      }
    };
  }, [path, chatId, revision, retryCounter]);

  useLayoutEffect(() => {
    const pending = pendingScrollRestoreRef.current;
    const el = bodyRef.current;
    if (pending && el) {
      el.scrollTop = pending.top;
      el.scrollLeft = pending.left;
      pendingScrollRestoreRef.current = null;
    }
  }, [data]);

  const isMarkdownDoc = Boolean(data?.status === 'ok' && data.is_markdown);
  const isHtmlDoc = Boolean(
    data?.status === 'ok' && (data.is_html ?? isHtmlFilePath(data.path)),
  );
  const hasPreviewMode = isMarkdownDoc || isHtmlDoc;
  const isMarkdownPreview = isMarkdownDoc && viewMode === 'preview';
  const isHtmlPreview = isHtmlDoc && viewMode === 'preview';
  const isPlaintext =
    data?.status === 'ok' &&
    !isMarkdownPreview &&
    !isHtmlPreview &&
    data.language === 'plaintext';
  const isCodeView =
    data?.status === 'ok' &&
    !isMarkdownPreview &&
    !isHtmlPreview &&
    data.language !== 'plaintext';

  const previewRoot = useMemo(() => {
    if (!isHtmlDoc || !data || !projectPath || !projectPath.trim()) {
      return null;
    }
    const fileKey = normalizeFilePathKey(data.path);
    const projKey = normalizeFilePathKey(projectPath);
    if (!projKey) {
      return null;
    }
    const projPrefix = projKey.endsWith('/') ? projKey : `${projKey}/`;
    return fileKey.startsWith(projPrefix) ? projectPath.trim() : null;
  }, [isHtmlDoc, data, projectPath]);

  const previewBaseUrl = useMemo(() => {
    if (!isHtmlDoc || !data) {
      return null;
    }
    return api.filePreviewUrl(data.path, { root: previewRoot });
  }, [isHtmlDoc, data, previewRoot]);

  const effectivePreviewRev = revision + assetRevision + iframeReloadNonce;

  const iframeSrc = useMemo(() => {
    if (!isHtmlDoc || !data) {
      return null;
    }
    return api.filePreviewUrl(data.path, {
      root: previewRoot,
      rev: effectivePreviewRev > 0 ? effectivePreviewRev : null,
    });
  }, [isHtmlDoc, data, previewRoot, effectivePreviewRev]);

  const highlightedLines = useMemo(() => {
    if (!isCodeView || !data) return null;
    return highlightCodeLines(data.content ?? '', data.language);
  }, [isCodeView, data]);

  const plainLines = useMemo(() => {
    if (!isPlaintext || !data || lineStart == null) return null;
    const raw = (data.content ?? '').replace(/\r\n/g, '\n').replace(/\r/g, '\n');
    if (raw.length === 0) return [];
    const trimmed = raw.endsWith('\n') ? raw.slice(0, -1) : raw;
    return trimmed.split('\n');
  }, [isPlaintext, data, lineStart]);

  useEffect(() => {
    if (lineStart == null || data?.status !== 'ok') return;
    if (isMarkdownPreview || isHtmlPreview) return;
    const container = bodyRef.current;
    if (!container) return;
    const target = container.querySelector<HTMLElement>(`[data-line="${lineStart}"]`);
    if (target) {
      target.scrollIntoView({ block: 'center', behavior: 'smooth' });
    }
  }, [
    data?.path,
    data?.status,
    isMarkdownPreview,
    isHtmlPreview,
    lineStart,
    lineEnd,
    focusSeq,
  ]);

  const handleCopy = useCallback(() => {
    if (data?.status !== 'ok' || data.content == null) return;
    void navigator.clipboard.writeText(data.content).then(() => {
      setCopied(true);
      if (copyTimerRef.current !== null) {
        window.clearTimeout(copyTimerRef.current);
      }
      copyTimerRef.current = window.setTimeout(() => {
        setCopied(false);
        copyTimerRef.current = null;
      }, COPY_RESET_MS);
    });
  }, [data]);

  const handleRetry = useCallback(() => {
    loadedKeyRef.current = null;
    setRetryCounter((c) => c + 1);
  }, []);

  const handleReloadPreview = useCallback(() => {
    setIframeReloadNonce((n) => n + 1);
    setRetryCounter((c) => c + 1);
  }, []);

  const handleRevealInExplorer = useCallback(() => {
    const targetPath = data?.path ?? path;
    if (!targetPath || revealing) return;
    setRevealing(true);
    void api
      .revealFileInExplorer(targetPath, chatId)
      .catch((err) => {
        console.error('Failed to open file in Explorer:', err);
      })
      .finally(() => {
        setRevealing(false);
      });
  }, [data?.path, path, chatId, revealing]);

  const { fileName, directory, displayPath } = splitFilePath(data?.path ?? path, projectPath);
  const highlightStart = lineStart ?? null;
  const highlightEnd =
    lineStart != null ? Math.max(lineStart, lineEnd ?? lineStart) : null;

  return (
    <div className="file-viewer-tab">
      <div className="file-viewer-header">
        <div className="file-viewer-header-path" title={displayPath}>
          <FileTypeIcon fileName={fileName} size={14} />
          <span className="file-viewer-path-text">
            {directory && <span className="file-viewer-dir">{directory}/</span>}
            <span className="file-viewer-name">{fileName}</span>
          </span>
          {data?.status === 'ok' && (
            <span className="file-viewer-meta tabular-nums">
              {data.line_count} {data.line_count === 1 ? 'line' : 'lines'}
            </span>
          )}
        </div>

        <div className="file-viewer-header-actions">
          {hasPreviewMode && (
            <div
              className="file-viewer-mode-toggle"
              role="tablist"
              aria-label={isHtmlDoc ? 'HTML view mode' : 'Markdown view mode'}
            >
              <button
                type="button"
                role="tab"
                aria-selected={viewMode === 'preview'}
                className={`file-viewer-mode-btn${viewMode === 'preview' ? ' active' : ''}`}
                onClick={() => setViewMode('preview')}
              >
                Preview
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={viewMode === 'raw'}
                className={`file-viewer-mode-btn${viewMode === 'raw' ? ' active' : ''}`}
                onClick={() => setViewMode('raw')}
              >
                Raw
              </button>
            </div>
          )}

          {isHtmlPreview && (
            <button
              type="button"
              className="icon-btn"
              onClick={handleReloadPreview}
              title="Reload preview"
              aria-label="Reload preview"
            >
              <RotateCw size={13} />
            </button>
          )}

          {isHtmlDoc && previewBaseUrl && (
            <a
              href={previewBaseUrl}
              target="_blank"
              rel="noopener noreferrer"
              className="icon-btn file-viewer-open-link"
              title="Open in new tab"
              aria-label="Open in new tab"
            >
              <ExternalLink size={13} />
            </a>
          )}

          {!isRemote && (
            <button
              type="button"
              className="icon-btn"
              onClick={handleRevealInExplorer}
              disabled={revealing}
              title={data?.status === 'directory' ? 'Open folder in Explorer' : 'Show in Explorer'}
              aria-label={
                data?.status === 'directory' ? 'Open folder in Explorer' : 'Show in Explorer'
              }
            >
              <FolderOpen size={13} />
            </button>
          )}

          {data?.status === 'ok' && data.content != null && (
            <button
              type="button"
              className="icon-btn"
              onClick={handleCopy}
              title={copied ? 'Copied' : 'Copy file contents'}
              aria-label={copied ? 'Copied' : 'Copy file contents'}
            >
              {copied ? <Check size={13} /> : <Copy size={13} />}
            </button>
          )}
        </div>
      </div>

      <div
        className={`file-viewer-body${isHtmlPreview ? ' file-viewer-body-iframe' : ''}`}
        ref={bodyRef}
      >
        {showSpinner && !data && !loadError && (
          <div className="file-viewer-state">
            <Loader2 size={20} className="spin" />
            <span className="file-viewer-state-sub">Loading file...</span>
          </div>
        )}

        {(loadError || data?.status === 'error') && (
          <div className="file-viewer-state">
            <AlertCircle size={24} />
            <div className="file-viewer-state-title">Could not load file</div>
            <div className="file-viewer-state-sub">
              {loadError || data?.error || 'Unknown error'}
            </div>
            <button type="button" className="file-viewer-retry-btn" onClick={handleRetry}>
              Retry
            </button>
          </div>
        )}

        {data?.status === 'deleted' && (
          <div className="file-viewer-state">
            <FileX2 size={24} />
            <div className="file-viewer-state-title">File deleted</div>
            <div className="file-viewer-state-sub">{displayPath}</div>
          </div>
        )}

        {data?.status === 'binary' && (
          <div className="file-viewer-state">
            <FileArchive size={24} />
            <div className="file-viewer-state-title">Binary file</div>
            <div className="file-viewer-state-sub">
              <span className="tabular-nums">{formatByteSize(data.size_bytes)}</span>
              {' · '}
              {displayPath}
            </div>
          </div>
        )}

        {data?.status === 'too_large' && (
          <div className="file-viewer-state">
            <AlertCircle size={24} />
            <div className="file-viewer-state-title">File too large</div>
            <div className="file-viewer-state-sub">
              <span className="tabular-nums">{formatByteSize(data.size_bytes)}</span> exceeds 2 MB
              preview limit
            </div>
          </div>
        )}

        {data?.status === 'directory' && (
          <div className="file-viewer-state">
            <Folder size={24} />
            <div className="file-viewer-state-title">Directory</div>
            <div className="file-viewer-state-sub">{displayPath}</div>
          </div>
        )}

        {data?.status === 'ok' && isMarkdownPreview && (
          <div className="file-viewer-markdown">
            <MarkdownRenderer
              content={data.content ?? ''}
              onOpenFile={onOpenFile}
              onPreviewImages={onPreviewImages}
            />
          </div>
        )}

        {isHtmlPreview && iframeSrc && (
          <iframe
            src={iframeSrc}
            title={fileName}
            className="file-viewer-html-frame"
            allow="fullscreen; clipboard-read; clipboard-write"
          />
        )}

        {isPlaintext && data && plainLines === null && (
          <pre className="file-viewer-plaintext">{data.content ?? ''}</pre>
        )}

        {isPlaintext && plainLines !== null && (
          <div className="file-viewer-plain-lines">
            {plainLines.map((line, idx) => {
              const lineNo = idx + 1;
              const isHighlighted =
                highlightStart !== null &&
                highlightEnd !== null &&
                lineNo >= highlightStart &&
                lineNo <= highlightEnd;
              return (
                <div
                  key={lineNo}
                  data-line={lineNo}
                  className={`file-viewer-plain-line${
                    isHighlighted ? ' file-viewer-line-highlight' : ''
                  }`}
                >
                  {line || ' '}
                </div>
              );
            })}
          </div>
        )}

        {isCodeView && highlightedLines !== null && (
          <div className="file-viewer-code">
            <table className="file-viewer-code-table">
              <tbody>
                {highlightedLines.map((html, idx) => {
                  const lineNo = idx + 1;
                  const isHighlighted =
                    highlightStart !== null &&
                    highlightEnd !== null &&
                    lineNo >= highlightStart &&
                    lineNo <= highlightEnd;
                  return (
                    <tr
                      key={lineNo}
                      data-line={lineNo}
                      className={isHighlighted ? 'file-viewer-line-highlight' : undefined}
                    >
                      <td className="file-viewer-ln tabular-nums">{lineNo}</td>
                      <td className="file-viewer-lc">
                        <code dangerouslySetInnerHTML={{ __html: html || ' ' }} />
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        )}
      </div>
    </div>
  );
});
