import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  ArrowLeft,
  Bot,
  ChevronRight,
  GitFork,
  Loader2,
  Maximize2,
  Minimize2,
  PanelRightClose,
  Search,
  Square,
  Trash2,
} from 'lucide-react';
import type {
  AgentMessage,
  ChatSummary,
  ComposerImage,
  ComposerSegment,
  LightboxImage,
  LiveStreamState,
  Message,
  Provider,
  QueuedSteerMessage,
  ReasoningLevel,
  RightPanelView,
} from '../types';
import { readImageFilesToComposerImages } from '../utils/images';
import { hasSendableDraftContent } from '../utils/segments';
import { Composer, type ComposerHandle } from './Composer';
import { MessageList } from './MessageList';
import { SubagentGraph } from './SubagentGraph';

export interface RightPanelProps {
  open: boolean;
  expanded: boolean;
  view: RightPanelView;
  rootChat: ChatSummary | null;
  subagents: ChatSummary[];
  agentMessages: AgentMessage[];
  activeSubagentId: string | null;
  subagentMessages: Message[];
  subagentQueuedMessages?: QueuedSteerMessage[];
  subagentLiveStream: LiveStreamState | null;
  loadingSubagentMessages: boolean;
  liveStreamsByChat: Record<string, LiveStreamState>;
  providers: Provider[];
  draft: ComposerSegment[];
  draftImages: ComposerImage[];
  onClosePanel: () => void;
  onToggleExpand: () => void;
  onSetView: (view: RightPanelView) => void;
  onOpenSubagent: (subagentId: string) => void;
  onBackToGraph: () => void;
  onFocusMainChat: () => void;
  onDraftChange: (chatId: string, segments: ComposerSegment[]) => void;
  onAddDraftImages: (chatId: string, images: ComposerImage[]) => void;
  onRemoveDraftImage: (chatId: string, imageId: string) => void;
  onSendMessage: (
    chatId: string,
    segments: ComposerSegment[],
    images: ComposerImage[],
  ) => void;
  onStopChat: (chatId: string) => void;
  onDeleteSubagent: (subagentId: string) => void;
  onUpdateSubagentConfig: (
    subagentId: string,
    patch: { provider_id?: string | null; model?: string; reasoning?: ReasoningLevel },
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

export const RightPanel = memo(function RightPanel({
  open,
  expanded,
  view,
  rootChat,
  subagents,
  agentMessages,
  activeSubagentId,
  subagentMessages,
  subagentQueuedMessages,
  subagentLiveStream,
  loadingSubagentMessages,
  liveStreamsByChat,
  providers,
  draft,
  draftImages,
  onClosePanel,
  onToggleExpand,
  onSetView,
  onOpenSubagent,
  onBackToGraph,
  onFocusMainChat,
  onDraftChange,
  onAddDraftImages,
  onRemoveDraftImage,
  onSendMessage,
  onStopChat,
  onDeleteSubagent,
  onUpdateSubagentConfig,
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

  const activeSubagent = useMemo(
    () =>
      activeSubagentId ? (subagents.find((s) => s.id === activeSubagentId) ?? null) : null,
    [subagents, activeSubagentId],
  );

  const runningCount = useMemo(
    () =>
      subagents.filter((s) => Boolean(liveStreamsByChat[s.id]) || s.status === 'generating')
        .length,
    [subagents, liveStreamsByChat],
  );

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

  const showSubagentsLauncherItem = useMemo(() => {
    const q = searchQuery.trim().toLowerCase();
    if (!q) return true;
    return 'subagents'.includes(q) || 'graph'.includes(q) || 'agents'.includes(q);
  }, [searchQuery]);

  useEffect(() => {
    if (activeSubagentId) {
      setFocusTrigger((n) => n + 1);
    }
  }, [activeSubagentId]);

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
      const matched = subagents.find((s) => getHandle(s).toLowerCase() === clean);
      if (matched) {
        onOpenSubagent(matched.id);
      }
    },
    [subagents, onFocusMainChat, onOpenSubagent],
  );

  const handleSideAddImages = useCallback(
    (files: File[], totalDroppedCount?: number) => {
      if (!activeSubagent) return;
      if (files.length === 0) {
        if ((totalDroppedCount ?? 0) > 0) {
          onError('Only image files can be attached');
        }
        return;
      }
      const sid = activeSubagent.id;
      void readImageFilesToComposerImages(files)
        .then((converted) => onAddDraftImages(sid, converted))
        .catch((err: unknown) =>
          onError(err instanceof Error ? err.message : 'Failed to read attached image'),
        );
    },
    [activeSubagent, onAddDraftImages, onError],
  );

  const handleSideSend = useCallback(() => {
    if (!activeSubagent) return;
    if (!hasSendableDraftContent(draft) && draftImages.length === 0) return;
    onSendMessage(activeSubagent.id, draft, draftImages);
  }, [activeSubagent, draft, draftImages, onSendMessage]);

  const effectiveWidth = expanded
    ? Math.max(customWidth, EXPANDED_PANEL_WIDTH)
    : customWidth;

  if (!open) {
    return null;
  }

  const isSideGenerating = Boolean(
    activeSubagent &&
      (Boolean(subagentLiveStream) || activeSubagent.status === 'generating'),
  );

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
        <div className="right-panel-nav">
          {view === 'subagents' && activeSubagent ? (
            <>
              <button
                type="button"
                className="right-panel-back-btn"
                onClick={onBackToGraph}
                title="Back to Subagent Graph"
              >
                <ArrowLeft size={14} />
                <span>Graph</span>
              </button>
              <span className="right-panel-crumb-sep">/</span>
              <span className="right-panel-crumb-current">
                @{getHandle(activeSubagent)}
              </span>
              {isSideGenerating && <Loader2 size={12} className="spin right-panel-live-icon" />}
            </>
          ) : view === 'subagents' ? (
            <>
              <button
                type="button"
                className="right-panel-back-btn"
                onClick={() => onSetView('home')}
                title="Back to panel menu"
              >
                <ArrowLeft size={14} />
              </button>
              <span className="right-panel-crumb-current">Subagents</span>
              {subagents.length > 0 && (
                <span className="right-panel-count-pill tabular-nums">
                  {runningCount > 0 ? `${runningCount}/${subagents.length}` : subagents.length}
                </span>
              )}
            </>
          ) : (
            <span className="right-panel-crumb-muted">Workspace</span>
          )}
        </div>

        <div className="right-panel-window-actions">
          {view === 'subagents' && activeSubagent && isSideGenerating && (
            <button
              type="button"
              className="right-panel-stop-pill"
              onClick={() => onStopChat(activeSubagent.id)}
              title="Stop this subagent"
            >
              <Square size={10} fill="currentColor" />
              <span>Stop</span>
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

      {view === 'home' && (
        <div className="right-panel-home">
          <div className="right-panel-search-wrap">
            <Search size={14} className="right-panel-search-icon" aria-hidden="true" />
            <input
              type="text"
              name="right-panel-search"
              aria-label="Search tools or subagents"
              className="right-panel-search-input"
              placeholder="Search tools or subagents..."
              value={searchQuery}
              onChange={(e) => setSearchQuery(e.target.value)}
            />
          </div>

          <div className="right-panel-menu-list">
            {showSubagentsLauncherItem && (
              <button
                type="button"
                className="right-panel-menu-item"
                onClick={() => onSetView('subagents')}
              >
                <GitFork size={15} className="right-panel-menu-icon" />
                <span className="right-panel-menu-label">Subagents</span>
                {subagents.length > 0 && (
                  <span className="right-panel-count-pill tabular-nums">
                    {runningCount > 0 ? `${runningCount} active` : subagents.length}
                  </span>
                )}
                <ChevronRight size={14} className="right-panel-menu-chevron" />
              </button>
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
                        onClick={() => onDeleteSubagent(sub.id)}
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

      {view === 'subagents' && !activeSubagent && (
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
                    title={`Open @${handle} side chat`}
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
            selectedSubagentId={activeSubagentId}
            onSelectSubagent={onOpenSubagent}
            onFocusMainChat={onFocusMainChat}
          />
        </div>
      )}

      {view === 'subagents' && activeSubagent && (
        <div className="right-panel-sidechat">
          {subagents.length > 1 && (
            <div className="right-panel-agent-strip">
              {subagents.map((sub) => {
                const busy =
                  Boolean(liveStreamsByChat[sub.id]) || sub.status === 'generating';
                const handle = getHandle(sub);
                const isCurrent = sub.id === activeSubagent.id;
                return (
                  <button
                    key={sub.id}
                    type="button"
                    className={`agent-strip-pill${isCurrent ? ' active' : ''}${
                      busy ? ' busy' : ''
                    }`}
                    onClick={() => onOpenSubagent(sub.id)}
                  >
                    {busy && <Loader2 size={10} className="spin" />}
                    <span>@{handle}</span>
                  </button>
                );
              })}
            </div>
          )}

          {activeSubagent.agent_role && (
            <div className="sidechat-role-banner" title={activeSubagent.agent_role}>
              {activeSubagent.agent_role}
            </div>
          )}

          <MessageList
            chatId={activeSubagent.id}
            messages={subagentMessages}
            queuedMessages={subagentQueuedMessages}
            liveStream={subagentLiveStream}
            isGenerating={isSideGenerating}
            loading={loadingSubagentMessages}
            hideRewind
            emptyTitle={`@${getHandle(activeSubagent)}`}
            emptySubtitle="Write directly to this subagent or watch its autonomous work."
            onCopy={onCopy}
            onRewind={() => {}}
            onQuoteText={handleQuoteInSideChat}
            onPreviewImages={onPreviewImages}
            onOpenAgentByHandle={handleOpenAgentByHandle}
            hasProviders={providers.length > 0}
            onOpenSettings={onOpenSettings}
          />

          <div className="sidechat-composer-shell">
            <Composer
              ref={sideComposerRef}
              draftKey={activeSubagent.id}
              draft={draft}
              images={draftImages}
              onDraftChange={(segs) => onDraftChange(activeSubagent.id, segs)}
              onAddImages={handleSideAddImages}
              onRemoveImage={(imgId) => onRemoveDraftImage(activeSubagent.id, imgId)}
              onPreviewImage={(idx) => {
                if (draftImages.length === 0) return;
                onPreviewImages(
                  draftImages.map((img) => ({ src: img.previewUrl, alt: img.filename })),
                  idx,
                );
              }}
              onSend={handleSideSend}
              onStop={() => onStopChat(activeSubagent.id)}
              isGenerating={isSideGenerating}
              providers={providers}
              selectedProviderId={activeSubagent.provider_id}
              selectedModel={activeSubagent.model}
              selectedReasoning={activeSubagent.reasoning}
              onSelectProvider={(pid) => {
                const prov = providers.find((p) => p.id === pid);
                const keepModel = prov?.selected_models.includes(activeSubagent.model);
                onUpdateSubagentConfig(activeSubagent.id, {
                  provider_id: pid,
                  model: keepModel ? activeSubagent.model : (prov?.selected_models[0] ?? ''),
                });
              }}
              onSelectModel={(model) =>
                onUpdateSubagentConfig(activeSubagent.id, { model })
              }
              onSelectReasoning={(reasoning) =>
                onUpdateSubagentConfig(activeSubagent.id, { reasoning })
              }
              onOpenSettings={onOpenSettings}
              focusTrigger={focusTrigger}
            />
          </div>
        </div>
      )}
    </aside>
  );
});
