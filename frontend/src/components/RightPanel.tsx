import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Bot,
  ChevronRight,
  GitFork,
  Loader2,
  Maximize2,
  MessageSquare,
  MessageSquarePlus,
  Minimize2,
  PanelRightClose,
  Plus,
  Search,
  Square,
  Trash2,
  X,
} from 'lucide-react';
import type {
  AgentMessage,
  ChatSummary,
  Compaction,
  ComposerImage,
  ComposerSegment,
  LightboxImage,
  LiveStreamState,
  Message,
  Provider,
  QueuedSteerMessage,
  ReasoningLevel,
  RightPanelTab,
} from '../types';
import { readImageFilesToComposerImages } from '../utils/images';
import { extractBtwCommandSegments, hasSendableDraftContent } from '../utils/segments';
import { Composer, type ComposerHandle } from './Composer';
import { MessageList } from './MessageList';
import { SubagentGraph } from './SubagentGraph';

export interface RightPanelProps {
  open: boolean;
  expanded: boolean;
  rootChat: ChatSummary | null;
  sideChats: ChatSummary[];
  subagents: ChatSummary[];
  agentMessages: AgentMessage[];
  tabs: RightPanelTab[];
  activeTabId: string | null;
  focusSeq: number;
  activeTabMessages: Message[];
  activeTabCompactions?: Compaction[];
  activeTabContextTokens?: number;
  activeTabQueuedMessages?: QueuedSteerMessage[];
  activeTabLiveStream: LiveStreamState | null;
  loadingSubagentMessages: boolean;
  liveStreamsByChat: Record<string, LiveStreamState>;
  providers: Provider[];
  draft: ComposerSegment[];
  draftImages: ComposerImage[];
  onClosePanel: () => void;
  onToggleExpand: () => void;
  onOpenLauncher: () => void;
  onSelectTab: (tabId: string) => void;
  onCloseTab: (tabId: string) => void;
  onCreateSideChat: (
    sendSegments?: ComposerSegment[],
    sendImages?: ComposerImage[],
  ) => Promise<boolean>;
  onOpenSideChat: (sideChatId: string) => void;
  onOpenSubagentGraph: () => void;
  onOpenSubagent: (subagentId: string) => void;
  onAskBtw: (text: string) => void;
  onFocusMainChat: () => void;
  onDraftChange: (chatId: string, segments: ComposerSegment[]) => void;
  onAddDraftImages: (chatId: string, images: ComposerImage[]) => void;
  onRemoveDraftImage: (chatId: string, imageId: string) => void;
  onRestoreDraftIfEmpty: (
    chatId: string,
    segments: ComposerSegment[],
    images: ComposerImage[],
  ) => void;
  onSendMessage: (
    chatId: string,
    segments: ComposerSegment[],
    images: ComposerImage[],
  ) => void;
  onStopChat: (chatId: string) => void;
  onRewindChat: (chatId: string, seq: number) => Promise<boolean>;
  onDeleteItem: (chatId: string) => void;
  onUpdateChatConfig: (
    chatId: string,
    patch: { title?: string; provider_id?: string | null; model?: string; reasoning?: ReasoningLevel },
  ) => void;
  onCopy: (text: string) => void;
  onPreviewImages: (images: LightboxImage[], index: number) => void;
  onOpenSettings: () => void;
  onError: (msg: string) => void;
}

const MIN_PANEL_WIDTH = 340;
const MAX_PANEL_WIDTH = 860;
const DEFAULT_PANEL_WIDTH = 430;
const EXPANDED_PANEL_WIDTH = 640;
const WIDTH_STORAGE_KEY = 'harness2000.rightPanelWidth';
const EMPTY_COMPACTIONS: Compaction[] = [];

function readSavedWidth(): number {
  try {
    const raw = Number(window.localStorage.getItem(WIDTH_STORAGE_KEY));
    if (Number.isFinite(raw) && raw >= MIN_PANEL_WIDTH && raw <= MAX_PANEL_WIDTH) {
      return raw;
    }
  } catch {
    // Ignore storage errors
  }
  return DEFAULT_PANEL_WIDTH;
}

function getHandle(chat: ChatSummary): string {
  return chat.agent_name?.trim() || chat.title.replace(/^@/, '').trim() || chat.id.slice(0, 8);
}

function getSideChatDisplayTitle(chat: ChatSummary): string {
  const trimmed = chat.title.trim();
  if (trimmed) return trimmed;
  return 'Side Chat';
}

export const RightPanel = memo(function RightPanel({
  open,
  expanded,
  rootChat,
  sideChats,
  subagents,
  agentMessages,
  tabs,
  activeTabId,
  focusSeq,
  activeTabMessages,
  activeTabCompactions = EMPTY_COMPACTIONS,
  activeTabContextTokens,
  activeTabQueuedMessages,
  activeTabLiveStream,
  loadingSubagentMessages,
  liveStreamsByChat,
  providers,
  draft,
  draftImages,
  onClosePanel,
  onToggleExpand,
  onOpenLauncher,
  onSelectTab,
  onCloseTab,
  onCreateSideChat,
  onOpenSideChat,
  onOpenSubagentGraph,
  onOpenSubagent,
  onAskBtw,
  onFocusMainChat,
  onDraftChange,
  onAddDraftImages,
  onRemoveDraftImage,
  onRestoreDraftIfEmpty,
  onSendMessage,
  onStopChat,
  onRewindChat,
  onDeleteItem,
  onUpdateChatConfig,
  onCopy,
  onPreviewImages,
  onOpenSettings,
  onError,
}: RightPanelProps) {
  const [customWidth, setCustomWidth] = useState<number>(readSavedWidth);
  const [searchQuery, setSearchQuery] = useState('');
  const [focusTrigger, setFocusTrigger] = useState(0);
  const sideComposerRef = useRef<ComposerHandle | null>(null);
  const resizingRef = useRef<{ startX: number; startWidth: number } | null>(null);

  const activeTab = useMemo(
    () => (activeTabId ? (tabs.find((t) => t.id === activeTabId) ?? null) : null),
    [tabs, activeTabId],
  );

  const activeChatItem = useMemo(() => {
    if (!activeTab || activeTab.kind === 'graph') return null;
    if (activeTab.kind === 'side_chat') {
      return sideChats.find((s) => s.id === activeTab.chatId) ?? null;
    }
    return subagents.find((s) => s.id === activeTab.chatId) ?? null;
  }, [activeTab, sideChats, subagents]);

  const runningSubagentCount = useMemo(
    () =>
      subagents.filter((s) => Boolean(liveStreamsByChat[s.id]) || s.status === 'generating')
        .length,
    [subagents, liveStreamsByChat],
  );

  const runningSideChatCount = useMemo(
    () =>
      sideChats.filter((s) => Boolean(liveStreamsByChat[s.id]) || s.status === 'generating')
        .length,
    [sideChats, liveStreamsByChat],
  );

  const filteredSideChats = useMemo(() => {
    const q = searchQuery.trim().toLowerCase();
    if (!q) return sideChats;
    return sideChats.filter((sc) => {
      const title = getSideChatDisplayTitle(sc).toLowerCase();
      const handle = getHandle(sc).toLowerCase();
      const model = sc.model.toLowerCase();
      return title.includes(q) || handle.includes(q) || model.includes(q);
    });
  }, [sideChats, searchQuery]);

  const filteredSubagents = useMemo(() => {
    const q = searchQuery.trim().toLowerCase();
    if (!q) return subagents;
    return subagents.filter((sub) => {
      const h = getHandle(sub).toLowerCase();
      const role = (sub.agent_role ?? '').toLowerCase();
      const model = sub.model.toLowerCase();
      return h.includes(q) || role.includes(q) || model.includes(q);
    });
  }, [subagents, searchQuery]);

  const showSideChatLauncherItem = useMemo(() => {
    const q = searchQuery.trim().toLowerCase();
    if (!q) return true;
    return 'side chat'.includes(q) || 'btw'.includes(q) || '/btw'.includes(q);
  }, [searchQuery]);

  const showSubagentsLauncherItem = useMemo(() => {
    const q = searchQuery.trim().toLowerCase();
    if (!q) return true;
    return 'subagents'.includes(q) || 'graph'.includes(q) || 'agents'.includes(q);
  }, [searchQuery]);

  useEffect(() => {
    if (activeChatItem?.id) {
      setFocusTrigger((n) => n + 1);
    }
  }, [activeChatItem?.id, focusSeq]);

  const handleResizeMouseDown = (e: React.MouseEvent<HTMLDivElement>) => {
    e.preventDefault();
    const currentEffective = expanded
      ? Math.max(customWidth, EXPANDED_PANEL_WIDTH)
      : customWidth;
    resizingRef.current = { startX: e.clientX, startWidth: currentEffective };
    document.body.style.cursor = 'col-resize';
    document.body.style.userSelect = 'none';
  };

  useEffect(() => {
    const handleMouseMove = (e: MouseEvent) => {
      if (!resizingRef.current) return;
      const delta = resizingRef.current.startX - e.clientX;
      const next = Math.max(
        MIN_PANEL_WIDTH,
        Math.min(MAX_PANEL_WIDTH, Math.round(resizingRef.current.startWidth + delta)),
      );
      setCustomWidth(next);
      try {
        window.localStorage.setItem(WIDTH_STORAGE_KEY, String(next));
      } catch {
        // Ignore storage errors
      }
    };

    const handleMouseUp = () => {
      if (!resizingRef.current) return;
      resizingRef.current = null;
      document.body.style.cursor = '';
      document.body.style.userSelect = '';
    };

    window.addEventListener('mousemove', handleMouseMove);
    window.addEventListener('mouseup', handleMouseUp);
    return () => {
      window.removeEventListener('mousemove', handleMouseMove);
      window.removeEventListener('mouseup', handleMouseUp);
    };
  }, []);

  const handleQuoteInSideChat = useCallback((text: string) => {
    sideComposerRef.current?.insertQuote(text);
  }, []);

  const handleOpenAgentByHandle = useCallback(
    (handle: string) => {
      const clean = handle.replace(/^@/, '').trim().toLowerCase();
      if (clean === 'main' || clean === 'root') {
        onFocusMainChat();
        return;
      }
      const sideMatch = sideChats.find((s) => getHandle(s).toLowerCase() === clean);
      if (sideMatch) {
        onOpenSideChat(sideMatch.id);
        return;
      }
      const subMatch = subagents.find((s) => getHandle(s).toLowerCase() === clean);
      if (subMatch) {
        onOpenSubagent(subMatch.id);
      }
    },
    [sideChats, subagents, onFocusMainChat, onOpenSideChat, onOpenSubagent],
  );

  const handleSideAddImages = useCallback(
    (files: File[], totalDroppedCount?: number) => {
      if (!activeChatItem) return;
      if (files.length === 0) {
        if ((totalDroppedCount ?? 0) > 0) {
          onError('Only image files can be attached');
        }
        return;
      }
      const cid = activeChatItem.id;
      void readImageFilesToComposerImages(files)
        .then((converted) => onAddDraftImages(cid, converted))
        .catch((err: unknown) =>
          onError(err instanceof Error ? err.message : 'Failed to read attached image'),
        );
    },
    [activeChatItem, onAddDraftImages, onError],
  );

  const handleSideSend = useCallback(
    (overrideSegments?: ComposerSegment[]) => {
      if (!activeChatItem) return;
      const contentSegments = Array.isArray(overrideSegments) ? overrideSegments : draft;
      if (!hasSendableDraftContent(contentSegments) && draftImages.length === 0) return;

      const btw = extractBtwCommandSegments(contentSegments);
      if (btw.matched) {
        const chatKey = activeChatItem.id;
        const imagesToSend = draftImages;
        onDraftChange(chatKey, []);
        for (const img of imagesToSend) {
          onRemoveDraftImage(chatKey, img.id);
        }
        void onCreateSideChat(btw.remaining, imagesToSend).then((created) => {
          if (!created) {
            onRestoreDraftIfEmpty(chatKey, contentSegments, imagesToSend);
          }
        });
        return;
      }

      onSendMessage(activeChatItem.id, contentSegments, draftImages);
    },
    [
    activeChatItem,
    draft,
    draftImages,
    onCreateSideChat,
    onDraftChange,
    onRemoveDraftImage,
    onRestoreDraftIfEmpty,
    onSendMessage,
  ]);

  const handleSideRewind = useCallback(
    (seq: number) => {
      if (!activeChatItem || !activeChatItem.is_side_chat) return;
      void onRewindChat(activeChatItem.id, seq).then((ok) => {
        if (ok) {
          setFocusTrigger((n) => n + 1);
          sideComposerRef.current?.focus();
        }
      });
    },
    [activeChatItem, onRewindChat],
  );

  const effectiveWidth = expanded
    ? Math.max(customWidth, EXPANDED_PANEL_WIDTH)
    : customWidth;

  if (!open) {
    return null;
  }

  const isSideGenerating = Boolean(
    activeChatItem &&
      (Boolean(activeTabLiveStream) || activeChatItem.status === 'generating'),
  );

  const showLauncher = tabs.length === 0 || activeTab === null;

  return (
    <aside
      className="right-panel"
      style={{ width: effectiveWidth, minWidth: effectiveWidth }}
      aria-label="Side workspace panel"
    >
      <div
        className="right-panel-resizer"
        onMouseDown={handleResizeMouseDown}
        role="separator"
        aria-orientation="vertical"
      />

      <div className="right-panel-topbar">
        {tabs.length === 0 ? (
          <div className="right-panel-nav">
            <span className="right-panel-crumb-muted">Workspace</span>
          </div>
        ) : (
          <div className="right-panel-tabs-bar" role="tablist" aria-label="Workspace tabs">
            {tabs.map((tab) => {
              const isActive = activeTab?.id === tab.id;
              let label = 'Subagents';
              let busy = false;
              let kindIcon = <GitFork size={12} className="right-panel-tab-icon" />;

              if (tab.kind === 'graph') {
                busy = runningSubagentCount > 0;
                label = subagents.length > 0 ? `Subagents (${subagents.length})` : 'Subagents';
              } else if (tab.kind === 'side_chat') {
                const sc = sideChats.find((s) => s.id === tab.chatId);
                label = sc ? getSideChatDisplayTitle(sc) : 'Side Chat';
                busy = Boolean(
                  sc && (Boolean(liveStreamsByChat[sc.id]) || sc.status === 'generating'),
                );
                kindIcon = <MessageSquare size={12} className="right-panel-tab-icon" />;
              } else {
                const sub = subagents.find((s) => s.id === tab.chatId);
                label = sub ? `@${getHandle(sub)}` : '@agent';
                busy = Boolean(
                  sub && (Boolean(liveStreamsByChat[sub.id]) || sub.status === 'generating'),
                );
                kindIcon = <Bot size={12} className="right-panel-tab-icon" />;
              }

              return (
                <div
                  key={tab.id}
                  role="tab"
                  aria-selected={isActive}
                  className={`right-panel-tab${isActive ? ' active' : ''}${busy ? ' busy' : ''}`}
                >
                  <button
                    type="button"
                    className="right-panel-tab-main"
                    onClick={() => onSelectTab(tab.id)}
                    title={label}
                  >
                    {busy ? (
                      <Loader2 size={11} className="spin right-panel-live-icon" />
                    ) : (
                      kindIcon
                    )}
                    <span className="right-panel-tab-label">{label}</span>
                  </button>
                  <button
                    type="button"
                    className="right-panel-tab-close"
                    onClick={(e) => {
                      e.stopPropagation();
                      onCloseTab(tab.id);
                    }}
                    title="Close tab"
                    aria-label={`Close ${label} tab`}
                  >
                    <X size={11} />
                  </button>
                </div>
              );
            })}
          </div>
        )}

        <div className="right-panel-window-actions">
          {!showLauncher && activeChatItem && isSideGenerating && (
            <button
              type="button"
              className="right-panel-stop-pill"
              onClick={() => onStopChat(activeChatItem.id)}
              title="Stop generation"
            >
              <Square size={10} fill="currentColor" />
              <span>Stop</span>
            </button>
          )}
          {tabs.length > 0 && (
            <button
              type="button"
              className={`icon-btn${activeTab === null ? ' active' : ''}`}
              onClick={onOpenLauncher}
              title="Open Workspace menu"
              aria-label="Open Workspace menu"
            >
              <Plus size={15} />
            </button>
          )}
          <button
            type="button"
            className="icon-btn"
            onClick={onToggleExpand}
            title={expanded ? 'Restore panel width' : 'Expand panel'}
            aria-label={expanded ? 'Restore panel width' : 'Expand panel'}
          >
            {expanded ? <Minimize2 size={14} /> : <Maximize2 size={14} />}
          </button>
          <button
            type="button"
            className="icon-btn"
            onClick={onClosePanel}
            title="Close side panel"
            aria-label="Close side panel"
          >
            <PanelRightClose size={15} />
          </button>
        </div>
      </div>

      {showLauncher && (
        <div className="right-panel-home">
          <div className="right-panel-search-wrap">
            <Search size={14} className="right-panel-search-icon" aria-hidden="true" />
            <input
              type="text"
              name="right-panel-search"
              aria-label="Search side chats or subagents"
              className="right-panel-search-input"
              placeholder="Search side chats or subagents..."
              value={searchQuery}
              onChange={(e) => setSearchQuery(e.target.value)}
            />
          </div>

          <div className="right-panel-menu-list">
            {showSideChatLauncherItem && (
              <button
                type="button"
                className="right-panel-menu-item"
                onClick={() => void onCreateSideChat()}
              >
                <MessageSquarePlus size={15} className="right-panel-menu-icon" />
                <span className="right-panel-menu-label">Side Chat</span>
                {sideChats.length > 0 && (
                  <span className="right-panel-count-pill tabular-nums">
                    {runningSideChatCount > 0
                      ? `${runningSideChatCount} active`
                      : sideChats.length}
                  </span>
                )}
                <ChevronRight size={14} className="right-panel-menu-chevron" />
              </button>
            )}

            {showSubagentsLauncherItem && (
              <button
                type="button"
                className="right-panel-menu-item"
                onClick={onOpenSubagentGraph}
              >
                <GitFork size={15} className="right-panel-menu-icon" />
                <span className="right-panel-menu-label">Subagents</span>
                {subagents.length > 0 && (
                  <span className="right-panel-count-pill tabular-nums">
                    {runningSubagentCount > 0
                      ? `${runningSubagentCount} active`
                      : subagents.length}
                  </span>
                )}
                <ChevronRight size={14} className="right-panel-menu-chevron" />
              </button>
            )}
          </div>

          <div className="right-panel-section">
            <div className="right-panel-section-header">
              <span>Side Chats</span>
              {sideChats.length > 0 && (
                <span className="right-panel-badge-count tabular-nums">
                  {sideChats.length}
                </span>
              )}
            </div>

            {filteredSideChats.length === 0 ? (
              <div className="right-panel-muted-hint">
                {sideChats.length === 0
                  ? 'No side chats yet. Type /btw or click Side Chat above.'
                  : 'No matching side chats.'}
              </div>
            ) : (
              <div className="right-panel-task-list">
                {filteredSideChats.map((sc) => {
                  const busy =
                    Boolean(liveStreamsByChat[sc.id]) || sc.status === 'generating';
                  const displayTitle = getSideChatDisplayTitle(sc);
                  return (
                    <div key={sc.id} className="right-panel-task-row">
                      <button
                        type="button"
                        className="right-panel-task-main"
                        onClick={() => onOpenSideChat(sc.id)}
                      >
                        {busy ? (
                          <Loader2 size={13} className="spin task-status-busy" />
                        ) : (
                          <MessageSquare size={13} className="task-status-idle" />
                        )}
                        <span className="right-panel-task-name">{displayTitle}</span>
                        <span className="right-panel-task-model">{sc.model}</span>
                      </button>
                      <button
                        type="button"
                        className="right-panel-task-del"
                        onClick={() => onDeleteItem(sc.id)}
                        title={`Delete ${displayTitle}`}
                        aria-label={`Delete ${displayTitle}`}
                      >
                        <Trash2 size={12} />
                      </button>
                    </div>
                  );
                })}
              </div>
            )}
          </div>

          <div className="right-panel-section">
            <div className="right-panel-section-header">
              <span>Chat Subagents</span>
              {subagents.length > 0 && (
                <span className="right-panel-badge-count tabular-nums">
                  {subagents.length}
                </span>
              )}
            </div>

            {filteredSubagents.length === 0 ? (
              <div className="right-panel-muted-hint">
                {subagents.length === 0
                  ? 'No subagents spawned in this chat yet.'
                  : 'No matching subagents.'}
              </div>
            ) : (
              <div className="right-panel-task-list">
                {filteredSubagents.map((sub) => {
                  const busy =
                    Boolean(liveStreamsByChat[sub.id]) || sub.status === 'generating';
                  const handle = getHandle(sub);
                  return (
                    <div key={sub.id} className="right-panel-task-row">
                      <button
                        type="button"
                        className="right-panel-task-main"
                        onClick={() => onOpenSubagent(sub.id)}
                      >
                        {busy ? (
                          <Loader2 size={13} className="spin task-status-busy" />
                        ) : (
                          <Bot size={13} className="task-status-idle" />
                        )}
                        <span className="right-panel-task-name">@{handle}</span>
                        <span className="right-panel-task-model">{sub.model}</span>
                      </button>
                      <button
                        type="button"
                        className="right-panel-task-del"
                        onClick={() => onDeleteItem(sub.id)}
                        title={`Delete @${handle}`}
                        aria-label={`Delete @${handle}`}
                      >
                        <Trash2 size={12} />
                      </button>
                    </div>
                  );
                })}
              </div>
            )}
          </div>
        </div>
      )}

      {!showLauncher && activeTab?.kind === 'graph' && (
        <div className="right-panel-graph-container">
          {subagents.length > 0 && (
            <div className="right-panel-agent-strip">
              {subagents.map((sub) => {
                const busy =
                  Boolean(liveStreamsByChat[sub.id]) || sub.status === 'generating';
                const handle = getHandle(sub);
                return (
                  <button
                    key={sub.id}
                    type="button"
                    className={`agent-strip-pill${busy ? ' busy' : ''}`}
                    onClick={() => onOpenSubagent(sub.id)}
                    title={`Open @${handle} tab`}
                  >
                    {busy && <Loader2 size={10} className="spin" />}
                    <span>@{handle}</span>
                  </button>
                );
              })}
            </div>
          )}

          <SubagentGraph
            rootChat={rootChat}
            subagents={subagents}
            agentMessages={agentMessages}
            liveStreamsByChat={liveStreamsByChat}
            selectedSubagentId={null}
            onSelectSubagent={onOpenSubagent}
            onFocusMainChat={onFocusMainChat}
          />
        </div>
      )}

      {!showLauncher && activeChatItem && (
        <div className="right-panel-sidechat">
          {!activeChatItem.is_side_chat && activeChatItem.agent_role && (
            <div className="sidechat-role-banner" title={activeChatItem.agent_role}>
              {activeChatItem.agent_role}
            </div>
          )}

          <MessageList
            chatId={activeChatItem.id}
            messages={activeTabMessages}
            compactions={activeTabCompactions}
            queuedMessages={activeTabQueuedMessages}
            liveStream={activeTabLiveStream}
            isGenerating={isSideGenerating}
            disableRewind={isSideGenerating}
            loading={loadingSubagentMessages}
            hideRewind={!activeChatItem.is_side_chat}
            emptyTitle={
              activeChatItem.is_side_chat
                ? getSideChatDisplayTitle(activeChatItem)
                : `@${getHandle(activeChatItem)}`
            }
            emptySubtitle={
              activeChatItem.is_side_chat
                ? 'Snapshot of @main context · Full tools enabled.'
                : 'Write directly to this subagent or watch its autonomous work.'
            }
            onCopy={onCopy}
            onRewind={handleSideRewind}
            onQuoteText={handleQuoteInSideChat}
            onAskBtw={onAskBtw}
            onPreviewImages={onPreviewImages}
            onOpenAgentByHandle={handleOpenAgentByHandle}
            hasProviders={providers.length > 0}
            onOpenSettings={onOpenSettings}
          />

          <div className="sidechat-composer-shell">
            <Composer
              ref={sideComposerRef}
              draftKey={activeChatItem.id}
              draft={draft}
              images={draftImages}
              onDraftChange={(segs) => onDraftChange(activeChatItem.id, segs)}
              onAddImages={handleSideAddImages}
              onRemoveImage={(imgId) => onRemoveDraftImage(activeChatItem.id, imgId)}
              onPreviewImage={(idx) => {
                if (draftImages.length === 0) return;
                onPreviewImages(
                  draftImages.map((img) => ({ src: img.previewUrl, alt: img.filename })),
                  idx,
                );
              }}
              onSend={handleSideSend}
              onStop={() => onStopChat(activeChatItem.id)}
              isGenerating={isSideGenerating}
              providers={providers}
              selectedProviderId={activeChatItem.provider_id}
              selectedModel={activeChatItem.model}
              selectedReasoning={activeChatItem.reasoning}
              onSelectProvider={(pid) => {
                const prov = providers.find((p) => p.id === pid);
                const keepModel = prov?.selected_models.includes(activeChatItem.model);
                onUpdateChatConfig(activeChatItem.id, {
                  provider_id: pid,
                  model: keepModel ? activeChatItem.model : (prov?.selected_models[0] ?? ''),
                });
              }}
              onSelectModel={(model) =>
                onUpdateChatConfig(activeChatItem.id, { model })
              }
              onSelectReasoning={(reasoning) =>
                onUpdateChatConfig(activeChatItem.id, { reasoning })
              }
              onOpenSettings={onOpenSettings}
              focusTrigger={focusTrigger}
              contextTokens={activeTabContextTokens ?? activeChatItem.context_tokens ?? 0}
            />
          </div>
        </div>
      )}
    </aside>
  );
});
