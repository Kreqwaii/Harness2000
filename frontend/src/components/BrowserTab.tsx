import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import type { ChangeEvent, FormEvent, KeyboardEvent } from 'react';
import {
  AlertCircle,
  ArrowLeft,
  ArrowRight,
  ExternalLink,
  Globe,
  Loader2,
  Monitor,
  Radio,
  RefreshCw,
  RotateCw,
  Smartphone,
  X,
} from 'lucide-react';
import { api } from '../api/client';
import type { LocalPortInfo } from '../types';
import { buildBrowserFrameUrl, parseLocalhostUrl } from '../utils/browserUrls';

export interface BrowserTabProps {
  tabId: string;
  url: string;
  viewport: 'desktop' | 'mobile';
  isRemote: boolean;
  onUpdateTab: (patch: { url?: string; viewport?: 'desktop' | 'mobile' }) => void;
}

interface HistoryState {
  entries: string[];
  index: number;
}

const INVALID_URL_ERROR =
  'Only localhost or 127.0.0.1 URLs are supported (e.g. http://localhost:3000)';

export const BrowserTab = memo(function BrowserTab({
  tabId,
  url,
  viewport,
  isRemote,
  onUpdateTab,
}: BrowserTabProps) {
  const [historyState, setHistoryState] = useState<HistoryState>(() =>
    url ? { entries: [url], index: 0 } : { entries: [], index: -1 },
  );
  const [inputValue, setInputValue] = useState(url);
  const [urlError, setUrlError] = useState<string | null>(null);
  const [reloadNonce, setReloadNonce] = useState(0);

  const [portsOpen, setPortsOpen] = useState(false);
  const [ports, setPorts] = useState<LocalPortInfo[]>([]);
  const [portsLoading, setPortsLoading] = useState(false);
  const [portsLoaded, setPortsLoaded] = useState(false);
  const [portsError, setPortsError] = useState<string | null>(null);

  const prevTabIdRef = useRef(tabId);
  const portsWrapRef = useRef<HTMLDivElement | null>(null);
  const portsReqIdRef = useRef(0);

  useEffect(() => {
    if (prevTabIdRef.current !== tabId) {
      prevTabIdRef.current = tabId;
      setHistoryState(url ? { entries: [url], index: 0 } : { entries: [], index: -1 });
      setInputValue(url);
      setUrlError(null);
      setReloadNonce(0);
      setPortsOpen(false);
      return;
    }

    setInputValue(url);
    setUrlError(null);
    setHistoryState((prev) => {
      if (!url) {
        if (prev.entries.length === 0 && prev.index === -1) return prev;
        return { entries: [], index: -1 };
      }
      const current = prev.index >= 0 ? prev.entries[prev.index] : undefined;
      if (current === url) return prev;
      const nextEntries = [...prev.entries.slice(0, prev.index + 1), url];
      return { entries: nextEntries, index: nextEntries.length - 1 };
    });
  }, [tabId, url]);

  const fetchPorts = useCallback(() => {
    const reqId = ++portsReqIdRef.current;
    setPortsLoading(true);
    setPortsError(null);

    api
      .listLocalPorts()
      .then((list) => {
        if (portsReqIdRef.current !== reqId) return;
        setPorts(list);
        setPortsLoaded(true);
        setPortsLoading(false);
      })
      .catch((err: unknown) => {
        if (portsReqIdRef.current !== reqId) return;
        setPortsError(err instanceof Error ? err.message : 'Failed to list local ports');
        setPortsLoading(false);
      });
  }, []);

  useEffect(() => {
    if (!url) {
      fetchPorts();
    }
  }, [url, fetchPorts]);

  useEffect(() => {
    if (!portsOpen) return;
    fetchPorts();
  }, [portsOpen, fetchPorts]);

  useEffect(() => {
    if (!portsOpen) return;

    const handleMouseDown = (event: MouseEvent) => {
      const target = event.target;
      if (target instanceof Node && portsWrapRef.current?.contains(target)) {
        return;
      }
      setPortsOpen(false);
    };

    const handleKeyDown = (event: globalThis.KeyboardEvent) => {
      if (event.key === 'Escape') {
        setPortsOpen(false);
      }
    };

    document.addEventListener('mousedown', handleMouseDown);
    document.addEventListener('keydown', handleKeyDown);
    return () => {
      document.removeEventListener('mousedown', handleMouseDown);
      document.removeEventListener('keydown', handleKeyDown);
    };
  }, [portsOpen]);

  const navigateTo = useCallback(
    (targetUrl: string) => {
      const parsed = parseLocalhostUrl(targetUrl);
      if (!parsed) {
        setUrlError(INVALID_URL_ERROR);
        return;
      }

      setUrlError(null);
      setInputValue(parsed);

      if (parsed === url) {
        setReloadNonce((n) => n + 1);
        return;
      }

      setHistoryState((prev) => {
        const current = prev.index >= 0 ? prev.entries[prev.index] : undefined;
        if (current === parsed) return prev;
        const nextEntries = [...prev.entries.slice(0, prev.index + 1), parsed];
        return { entries: nextEntries, index: nextEntries.length - 1 };
      });
      onUpdateTab({ url: parsed });
    },
    [url, onUpdateTab],
  );

  const canGoBack = historyState.index > 0;
  const canGoForward =
    historyState.index >= 0 && historyState.index < historyState.entries.length - 1;

  const handleBack = useCallback(() => {
    if (historyState.index <= 0) return;
    const nextIndex = historyState.index - 1;
    const prevUrl = historyState.entries[nextIndex];
    if (!prevUrl) return;
    setHistoryState({ entries: historyState.entries, index: nextIndex });
    setInputValue(prevUrl);
    setUrlError(null);
    onUpdateTab({ url: prevUrl });
  }, [historyState, onUpdateTab]);

  const handleForward = useCallback(() => {
    if (historyState.index < 0 || historyState.index >= historyState.entries.length - 1) return;
    const nextIndex = historyState.index + 1;
    const nextUrl = historyState.entries[nextIndex];
    if (!nextUrl) return;
    setHistoryState({ entries: historyState.entries, index: nextIndex });
    setInputValue(nextUrl);
    setUrlError(null);
    onUpdateTab({ url: nextUrl });
  }, [historyState, onUpdateTab]);

  const handleReload = useCallback(() => {
    if (!url) return;
    setReloadNonce((n) => n + 1);
  }, [url]);

  const handleSubmit = useCallback(
    (event: FormEvent<HTMLFormElement>) => {
      event.preventDefault();
      navigateTo(inputValue);
    },
    [inputValue, navigateTo],
  );

  const handleInputChange = useCallback((event: ChangeEvent<HTMLInputElement>) => {
    setInputValue(event.target.value);
    setUrlError(null);
  }, []);

  const handleInputKeyDown = useCallback(
    (event: KeyboardEvent<HTMLInputElement>) => {
      if (event.key === 'Escape') {
        event.preventDefault();
        setInputValue(url);
        setUrlError(null);
      }
    },
    [url],
  );

  const handleSelectPort = useCallback(
    (item: LocalPortInfo) => {
      setPortsOpen(false);
      navigateTo(item.url);
    },
    [navigateTo],
  );

  const frameUrl = useMemo(
    () => (url ? buildBrowserFrameUrl(url, isRemote) : ''),
    [url, isRemote],
  );

  return (
    <div className="browser-tab" data-tab-id={tabId}>
      <div className="browser-tab-toolbar">
        <div className="browser-tab-nav">
          <button
            type="button"
            className="icon-btn"
            onClick={handleBack}
            disabled={!canGoBack}
            title="Back"
            aria-label="Back"
          >
            <ArrowLeft size={14} />
          </button>
          <button
            type="button"
            className="icon-btn"
            onClick={handleForward}
            disabled={!canGoForward}
            title="Forward"
            aria-label="Forward"
          >
            <ArrowRight size={14} />
          </button>
          <button
            type="button"
            className="icon-btn"
            onClick={handleReload}
            disabled={!url}
            title="Reload"
            aria-label="Reload"
          >
            <RotateCw size={14} />
          </button>
        </div>

        <form className="browser-tab-url-form" onSubmit={handleSubmit}>
          <div className={`browser-tab-url-wrap${urlError ? ' has-error' : ''}`}>
            <input
              type="text"
              name="localhost-url"
              className="browser-tab-url-input"
              value={inputValue}
              onChange={handleInputChange}
              onKeyDown={handleInputKeyDown}
              placeholder="http://localhost:3000"
              aria-label="Localhost URL"
              aria-invalid={Boolean(urlError)}
              spellCheck={false}
              autoComplete="off"
            />
            {isRemote && url && (
              <span
                className="browser-proxy-badge"
                title="Traffic is routed through the Harness2000 tunnel proxy"
              >
                Proxied
              </span>
            )}
          </div>
        </form>

        <div className="browser-tab-actions">
          <div className="browser-ports-wrap" ref={portsWrapRef}>
            <button
              type="button"
              className={`icon-btn browser-ports-trigger${portsOpen ? ' active' : ''}`}
              onClick={() => setPortsOpen((open) => !open)}
              title="Local ports"
              aria-label="Local ports"
              aria-expanded={portsOpen}
              aria-haspopup="dialog"
            >
              <Radio size={14} />
            </button>

            {portsOpen && (
              <div className="browser-ports-popover" role="dialog" aria-label="Local ports">
                <div className="browser-ports-popover-header">
                  <span className="browser-ports-popover-title">Local ports</span>
                  <button
                    type="button"
                    className="icon-btn browser-ports-refresh"
                    onClick={fetchPorts}
                    disabled={portsLoading}
                    title="Refresh local ports"
                    aria-label="Refresh local ports"
                  >
                    <RefreshCw size={13} className={portsLoading ? 'spin' : undefined} />
                  </button>
                </div>

                <div className="browser-ports-popover-body">
                  {portsLoading && !portsLoaded && (
                    <div className="browser-ports-state">
                      <Loader2 size={14} className="spin" />
                      <span>Scanning local ports...</span>
                    </div>
                  )}

                  {portsError && (
                    <div className="browser-ports-state browser-ports-state-error">
                      <span>{portsError}</span>
                      <button
                        type="button"
                        className="browser-ports-retry-btn"
                        onClick={fetchPorts}
                      >
                        Retry
                      </button>
                    </div>
                  )}

                  {!portsError && (!portsLoading || portsLoaded) && ports.length === 0 && (
                    <div className="browser-ports-state">
                      <span>No running local servers detected</span>
                    </div>
                  )}

                  {!portsError && ports.length > 0 && (
                    <div className="browser-ports-list">
                      {ports.map((item) => {
                        const isActive = Boolean(url) && parseLocalhostUrl(item.url) === url;
                        return (
                          <button
                            key={`${item.host}:${item.port}:${item.pid}`}
                            type="button"
                            className={`browser-port-row${isActive ? ' active' : ''}`}
                            onClick={() => handleSelectPort(item)}
                          >
                            <span className="browser-port-number tabular-nums">:{item.port}</span>
                            <span className="browser-port-process">{item.process_name}</span>
                            <span className="browser-port-url tabular-nums">{`${item.host}:${item.port}`}</span>
                          </button>
                        );
                      })}
                    </div>
                  )}
                </div>
              </div>
            )}
          </div>

          <div className="browser-viewport-toggle" role="group" aria-label="Viewport size">
            <button
              type="button"
              className={`browser-viewport-btn${viewport === 'desktop' ? ' active' : ''}`}
              onClick={() => onUpdateTab({ viewport: 'desktop' })}
              title="Desktop viewport"
              aria-label="Desktop viewport"
              aria-pressed={viewport === 'desktop'}
            >
              <Monitor size={13} />
            </button>
            <button
              type="button"
              className={`browser-viewport-btn${viewport === 'mobile' ? ' active' : ''}`}
              onClick={() => onUpdateTab({ viewport: 'mobile' })}
              title="Mobile viewport (390px)"
              aria-label="Mobile viewport"
              aria-pressed={viewport === 'mobile'}
            >
              <Smartphone size={13} />
            </button>
          </div>

          {frameUrl ? (
            <a
              className="icon-btn browser-open-external"
              href={frameUrl}
              target="_blank"
              rel="noopener noreferrer"
              title="Open in new tab"
              aria-label="Open in new tab"
            >
              <ExternalLink size={14} />
            </a>
          ) : (
            <button
              type="button"
              className="icon-btn browser-open-external"
              disabled
              title="Open in new tab"
              aria-label="Open in new tab"
            >
              <ExternalLink size={14} />
            </button>
          )}
        </div>
      </div>

      {urlError && (
        <div className="browser-tab-error-banner" role="alert">
          <AlertCircle size={14} className="browser-tab-error-icon" />
          <span className="browser-tab-error-text">{urlError}</span>
          <button
            type="button"
            className="icon-btn browser-tab-error-dismiss"
            onClick={() => setUrlError(null)}
            title="Dismiss error"
            aria-label="Dismiss error"
          >
            <X size={13} />
          </button>
        </div>
      )}

      {!url ? (
        <div className="browser-tab-empty">
          <div className="browser-tab-empty-card">
            <div className="browser-tab-empty-head">
              <Globe size={16} className="browser-tab-empty-icon" />
              <div className="browser-tab-empty-title">Localhost Browser</div>
            </div>
            <div className="browser-tab-empty-sub">
              Enter a localhost or 127.0.0.1 URL above, or pick an active local port below
            </div>

            <div className="browser-empty-ports">
              <div className="browser-empty-ports-header">
                <span className="browser-empty-ports-title">Active local ports</span>
                <button
                  type="button"
                  className="browser-empty-ports-refresh"
                  onClick={fetchPorts}
                  disabled={portsLoading}
                >
                  <RefreshCw size={12} className={portsLoading ? 'spin' : undefined} />
                  <span>Refresh</span>
                </button>
              </div>

              {portsLoading && !portsLoaded && (
                <div className="browser-ports-state">
                  <Loader2 size={14} className="spin" />
                  <span>Scanning local ports...</span>
                </div>
              )}

              {portsError && (
                <div className="browser-ports-state browser-ports-state-error">
                  <span>{portsError}</span>
                  <button
                    type="button"
                    className="browser-ports-retry-btn"
                    onClick={fetchPorts}
                  >
                    Retry
                  </button>
                </div>
              )}

              {!portsError && (!portsLoading || portsLoaded) && ports.length === 0 && (
                <div className="browser-ports-state">
                  <span>No running local servers detected</span>
                </div>
              )}

              {!portsError && ports.length > 0 && (
                <div className="browser-empty-ports-list">
                  {ports.map((item) => (
                    <button
                      key={`${item.host}:${item.port}:${item.pid}`}
                      type="button"
                      className="browser-port-row"
                      onClick={() => handleSelectPort(item)}
                    >
                      <span className="browser-port-number tabular-nums">:{item.port}</span>
                      <span className="browser-port-process">{item.process_name}</span>
                      <span className="browser-port-url tabular-nums">{`${item.host}:${item.port}`}</span>
                    </button>
                  ))}
                </div>
              )}
            </div>
          </div>
        </div>
      ) : (
        <div className={`browser-tab-stage${viewport === 'mobile' ? ' mobile' : ''}`}>
          <div className="browser-tab-frame-shell">
            <iframe
              key={`${frameUrl}::${reloadNonce}`}
              className="browser-tab-frame"
              src={frameUrl}
              title={`Localhost preview: ${url}`}
              allow="fullscreen; clipboard-read; clipboard-write; microphone; camera; geolocation"
              referrerPolicy={isRemote ? 'same-origin' : 'no-referrer-when-downgrade'}
            />
          </div>
        </div>
      )}
    </div>
  );
});
