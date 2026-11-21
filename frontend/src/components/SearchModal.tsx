import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { CornerDownRight, Folder, Loader2, MessageSquare, Search, X } from 'lucide-react';
import { ChatSearchApiError, searchChats, type ChatSearchResult } from '../api/search';
import { shallowEqual, useStoreSelector, type HarnessState } from '../state/store';
import './SearchModal.css';

export interface SearchModalProps {
  open: boolean;
  onClose: () => void;
  onSelectResult: (result: ChatSearchResult) => void;
}

const SEARCH_DEBOUNCE_MS = 90;
const SEARCH_SPINNER_DELAY_MS = 300;
const SEARCH_RESULT_LIMIT = 60;

function formatRelativeAge(isoTimestamp: string, nowMs: number): string {
  const parsedMs = Date.parse(isoTimestamp);
  if (Number.isNaN(parsedMs)) {
    return '';
  }

  const diffSeconds = Math.max(0, Math.floor((nowMs - parsedMs) / 1000));
  if (diffSeconds < 60) {
    return 'now';
  }

  const diffMinutes = Math.floor(diffSeconds / 60);
  if (diffMinutes < 60) {
    return `${diffMinutes}m`;
  }

  const diffHours = Math.floor(diffMinutes / 60);
  if (diffHours < 24) {
    return `${diffHours}h`;
  }

  const diffDays = Math.floor(diffHours / 24);
  return `${diffDays}d`;
}

function escapeRegExp(value: string): string {
  return value.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

function renderHighlightedText(text: string, tokens: string[]) {
  if (!text || tokens.length === 0) {
    return text;
  }

  const uniqueTokens = Array.from(new Set(tokens.filter((t) => t.length > 0))).sort(
    (a, b) => b.length - a.length,
  );
  if (uniqueTokens.length === 0) {
    return text;
  }

  const pattern = new RegExp(`(${uniqueTokens.map(escapeRegExp).join('|')})`, 'giu');
  const parts = text.split(pattern);
  if (parts.length <= 1) {
    return text;
  }

  return parts.map((part, idx) =>
    idx % 2 === 1 ? (
      <mark key={idx} className="search-modal-highlight">
        {part}
      </mark>
    ) : (
      part
    ),
  );
}

function selectSearchStoreSlice(s: HarnessState) {
  return {
    chats: s.chats,
    projects: s.projects,
    sideChatsByRoot: s.sideChatsByRoot,
    liveStreamsByChat: s.liveStreamsByChat,
    unreadCompletedChatIds: s.unreadCompletedChatIds,
    activeChatId: s.activeChatId,
  };
}

interface SearchDialogProps {
  onClose: () => void;
  onSelectResult: (result: ChatSearchResult) => void;
}

const SearchDialog = memo(function SearchDialog({
  onClose,
  onSelectResult,
}: SearchDialogProps) {
  const {
    chats,
    projects,
    sideChatsByRoot,
    liveStreamsByChat,
    unreadCompletedChatIds,
    activeChatId,
  } = useStoreSelector(selectSearchStoreSlice, shallowEqual);

  const [query, setQuery] = useState('');
  const [selectedIndex, setSelectedIndex] = useState(0);
  const [nowMs] = useState(() => Date.now());
  const [remoteState, setRemoteState] = useState<{
    queryKey: string;
    items: ChatSearchResult[];
  } | null>(null);
  const [showSpinner, setShowSpinner] = useState(false);

  const inputRef = useRef<HTMLInputElement | null>(null);
  const listRef = useRef<HTMLDivElement | null>(null);
  const requestSeqRef = useRef(0);

  const trimmedQuery = query.trim();
  const queryTokens = useMemo(
    () =>
      trimmedQuery
        .toLowerCase()
        .split(/\s+/)
        .filter((t) => t.length > 0),
    [trimmedQuery],
  );

  const projectNameById = useMemo(() => {
    const map = new Map<string, string>();
    for (const p of projects) {
      map.set(p.id, p.name);
    }
    return map;
  }, [projects]);

  const localResults = useMemo<ChatSearchResult[]>(() => {
    const items: ChatSearchResult[] = [];
    const rootById = new Map<string, (typeof chats)[number]>();

    for (const c of chats) {
      rootById.set(c.id, c);
      items.push({
        id: c.id,
        title: c.title,
        project_id: c.project_id ?? null,
        project_name: c.project_id ? (projectNameById.get(c.project_id) ?? null) : null,
        is_side_chat: false,
        root_chat_id: null,
        root_chat_title: null,
        status: liveStreamsByChat[c.id] || c.status === 'generating' ? 'generating' : 'idle',
        updated_at: c.updated_at,
        created_at: c.created_at,
        match_source: trimmedQuery ? 'title' : 'recent',
        matched_snippet: null,
      });
    }

    for (const [rootId, sideList] of Object.entries(sideChatsByRoot)) {
      const rootChat = rootById.get(rootId);
      for (const sc of sideList) {
        const effProjectId = sc.project_id ?? rootChat?.project_id ?? null;
        items.push({
          id: sc.id,
          title: sc.title,
          project_id: effProjectId,
          project_name: effProjectId ? (projectNameById.get(effProjectId) ?? null) : null,
          is_side_chat: true,
          root_chat_id: sc.root_chat_id ?? rootId,
          root_chat_title: rootChat?.title ?? null,
          status: liveStreamsByChat[sc.id] || sc.status === 'generating' ? 'generating' : 'idle',
          updated_at: sc.updated_at,
          created_at: sc.created_at,
          match_source: trimmedQuery ? 'title' : 'recent',
          matched_snippet: null,
        });
      }
    }

    items.sort((a, b) => {
      const aTime = a.updated_at || a.created_at;
      const bTime = b.updated_at || b.created_at;
      return bTime.localeCompare(aTime);
    });

    if (queryTokens.length === 0) {
      return items.slice(0, SEARCH_RESULT_LIMIT);
    }

    const qLower = trimmedQuery.toLowerCase();
    const matched: Array<{ tier: number; idx: number; item: ChatSearchResult }> = [];
    for (let i = 0; i < items.length; i++) {
      const item = items[i];
      const displayTitle = item.title.trim() || (item.is_side_chat ? 'Side Chat' : 'New Chat');
      const titleLower = displayTitle.toLowerCase();
      if (!queryTokens.every((t) => titleLower.includes(t))) {
        continue;
      }
      const isPrefix = titleLower.startsWith(qLower);
      matched.push({ tier: isPrefix ? 0 : 1, idx: i, item });
    }
    matched.sort((a, b) => a.tier - b.tier || a.idx - b.idx);
    return matched.slice(0, SEARCH_RESULT_LIMIT).map((m) => m.item);
  }, [chats, sideChatsByRoot, projectNameById, liveStreamsByChat, trimmedQuery, queryTokens]);

  useEffect(() => {
    const frame = window.requestAnimationFrame(() => {
      inputRef.current?.focus();
    });
    return () => window.cancelAnimationFrame(frame);
  }, []);

  useEffect(() => {
    const seq = ++requestSeqRef.current;
    const controller = new AbortController();
    const timers: { spinner: number | null } = { spinner: null };

    const run = async () => {
      timers.spinner = window.setTimeout(() => {
        if (requestSeqRef.current === seq) {
          setShowSpinner(true);
        }
      }, SEARCH_SPINNER_DELAY_MS);

      try {
        const items = await searchChats(trimmedQuery, {
          limit: SEARCH_RESULT_LIMIT,
          signal: controller.signal,
        });
        if (requestSeqRef.current !== seq) return;
        setRemoteState({ queryKey: trimmedQuery, items });
      } catch (err) {
        if (controller.signal.aborted || requestSeqRef.current !== seq) return;
        if (err instanceof ChatSearchApiError && err.status === 404) {
          return;
        }
      } finally {
        if (timers.spinner !== null) {
          window.clearTimeout(timers.spinner);
          timers.spinner = null;
        }
        if (requestSeqRef.current === seq) {
          setShowSpinner(false);
        }
      }
    };

    const delay = trimmedQuery.length === 0 ? 0 : SEARCH_DEBOUNCE_MS;
    const debounceTimer = window.setTimeout(() => {
      void run();
    }, delay);

    return () => {
      window.clearTimeout(debounceTimer);
      if (timers.spinner !== null) {
        window.clearTimeout(timers.spinner);
        timers.spinner = null;
      }
      controller.abort();
    };
  }, [trimmedQuery]);

  const displayedResults = useMemo(() => {
    if (remoteState && remoteState.queryKey === trimmedQuery) {
      return remoteState.items;
    }
    return localResults;
  }, [remoteState, trimmedQuery, localResults]);

  const clampedSelectedIndex =
    displayedResults.length === 0
      ? 0
      : Math.min(selectedIndex, displayedResults.length - 1);

  const handleChoose = useCallback(
    (item: ChatSearchResult) => {
      onSelectResult(item);
      onClose();
    },
    [onSelectResult, onClose],
  );

  useEffect(() => {
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        event.preventDefault();
        event.stopPropagation();
        onClose();
        return;
      }

      if ((event.ctrlKey || event.metaKey) && !event.altKey && event.code === 'KeyK') {
        event.preventDefault();
        event.stopPropagation();
        onClose();
        return;
      }

      if (displayedResults.length === 0) return;

      if (event.key === 'ArrowDown') {
        event.preventDefault();
        setSelectedIndex((prev) => (prev + 1) % displayedResults.length);
      } else if (event.key === 'ArrowUp') {
        event.preventDefault();
        setSelectedIndex(
          (prev) => (prev - 1 + displayedResults.length) % displayedResults.length,
        );
      } else if (event.key === 'Enter' && !event.isComposing) {
        const target = displayedResults[clampedSelectedIndex];
        if (target) {
          event.preventDefault();
          handleChoose(target);
        }
      }
    };

    window.addEventListener('keydown', handleKeyDown, true);
    return () => window.removeEventListener('keydown', handleKeyDown, true);
  }, [displayedResults, clampedSelectedIndex, handleChoose, onClose]);

  useEffect(() => {
    const container = listRef.current;
    if (!container) return;
    const activeEl = container.querySelector<HTMLElement>(
      `[data-search-index="${clampedSelectedIndex}"]`,
    );
    activeEl?.scrollIntoView({ block: 'nearest' });
  }, [clampedSelectedIndex]);

  return createPortal(
    <div
      className="search-modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="Search chats"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) {
          onClose();
        }
      }}
    >
      <div
        className="search-modal-card"
        onMouseDown={(event) => event.stopPropagation()}
      >
        <div className="search-modal-header">
          <Search size={15} className="search-modal-input-icon" aria-hidden="true" />
          <input
            ref={inputRef}
            id="chat-search-input"
            name="chat-search"
            type="text"
            className="search-modal-input"
            placeholder="Search chats..."
            aria-label="Search chats"
            value={query}
            autoComplete="off"
            spellCheck={false}
            onChange={(event) => {
              setQuery(event.target.value);
              setSelectedIndex(0);
            }}
          />
          {showSpinner && (
            <Loader2
              size={14}
              className="search-modal-header-spinner spin"
              aria-label="Searching"
            />
          )}
          {query.length > 0 && (
            <button
              type="button"
              className="search-modal-clear-btn"
              onClick={() => {
                setQuery('');
                setSelectedIndex(0);
                inputRef.current?.focus();
              }}
              aria-label="Clear search"
            >
              <X size={14} aria-hidden="true" />
            </button>
          )}
        </div>

        <div ref={listRef} className="search-modal-list" role="listbox" aria-label="Search results">
          {displayedResults.length === 0 ? (
            <div className="search-modal-empty">
              {trimmedQuery.length === 0 ? 'No chats yet' : 'No matching chats'}
            </div>
          ) : (
            displayedResults.map((item, index) => {
              const displayTitle =
                item.title.trim() || (item.is_side_chat ? 'Side Chat' : 'New Chat');
              const isSelected = index === clampedSelectedIndex;
              const isGenerating =
                Boolean(liveStreamsByChat[item.id]) || item.status === 'generating';
              const isUnread =
                !item.is_side_chat &&
                !isGenerating &&
                item.id !== activeChatId &&
                Boolean(unreadCompletedChatIds[item.id]);
              const relativeAge = formatRelativeAge(item.updated_at || item.created_at, nowMs);

              return (
                <button
                  key={item.id}
                  type="button"
                  role="option"
                  aria-selected={isSelected}
                  data-search-index={index}
                  className={`search-modal-row${isSelected ? ' selected' : ''}${item.matched_snippet ? ' has-snippet' : ''}`}
                  onMouseEnter={() => setSelectedIndex(index)}
                  onClick={() => handleChoose(item)}
                >
                  <div className="search-modal-row-top">
                    <span className="search-modal-row-icon" aria-hidden="true">
                      {item.is_side_chat ? (
                        <CornerDownRight size={14} strokeWidth={1.75} />
                      ) : (
                        <MessageSquare size={14} strokeWidth={1.75} />
                      )}
                    </span>

                    <div className="search-modal-row-main">
                      <span className="search-modal-row-title">
                        {renderHighlightedText(displayTitle, queryTokens)}
                      </span>

                      {item.is_side_chat && (
                        <span className="search-modal-side-tag">/btw</span>
                      )}

                      {item.project_name && (
                        <span className="search-modal-project">
                          <Folder size={12} strokeWidth={1.75} aria-hidden="true" />
                          <span>{item.project_name}</span>
                        </span>
                      )}
                    </div>

                    <span className="search-modal-row-meta">
                      {isGenerating ? (
                        <Loader2
                          size={12}
                          className="search-modal-row-spinner spin"
                          aria-label="Generating"
                        />
                      ) : (
                        <>
                          {isUnread && (
                            <span
                              className="search-modal-unread-dot"
                              aria-label="Completed unread"
                            />
                          )}
                          <span className="search-modal-row-age tabular-nums">
                            {relativeAge}
                          </span>
                        </>
                      )}
                    </span>
                  </div>

                  {item.matched_snippet && (
                    <div className="search-modal-row-snippet">
                      {renderHighlightedText(item.matched_snippet, queryTokens)}
                    </div>
                  )}
                </button>
              );
            })
          )}
        </div>
      </div>
    </div>,
    document.body,
  );
});

export function SearchModal({ open, onClose, onSelectResult }: SearchModalProps) {
  if (!open) return null;
  return <SearchDialog onClose={onClose} onSelectResult={onSelectResult} />;
}
