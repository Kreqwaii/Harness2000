import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
  AlertCircle,
  BellRing,
  Check,
  Clock,
  FileUp,
  GitFork,
  ListChecks,
  Loader2,
  PanelLeft,
  PanelRight,
  RefreshCw,
  Square,
  X,
} from 'lucide-react';
import { ChangedFilesCard } from './components/ChangedFilesCard';
import { Composer, type ComposerHandle } from './components/Composer';
import { ImageLightbox } from './components/ImageLightbox';
import { MessageList } from './components/MessageList';
import { PinLockScreen } from './components/PinLockScreen';
import { PrompterPanel } from './components/PrompterPanel';
import { RemoteProjectModal } from './components/RemoteProjectModal';
import { RightPanel } from './components/RightPanel';
import { RuleProfilePopover } from './components/RuleProfilePopover';
import { SearchModal } from './components/SearchModal';
import { SettingsModal } from './components/SettingsModal';
import { Sidebar } from './components/Sidebar';
import { TerminalBar } from './components/TerminalBar';
import { UsageLockScreen } from './components/UsageLockScreen';
import { UsageTimerPill } from './components/UsageTimerPill';
import {
  api,
  REMOTE_UNAUTHORIZED_EVENT,
  USAGE_LOCKED_EVENT,
} from './api/client';
import {
  setNotificationRemoteMode,
  setupBrowserNotificationBridge,
} from './utils/notifications';
import type { ChatSearchResult } from './api/search';
import {
  extractNewPrompterImages,
  resolveEffectivePrompterConfig,
} from './utils/prompter';
import { getRemoteSession, type RemoteSessionInfo } from './api/remote';
import {
  collectLiveSidebarChatIds,
  getActiveViewedSideChatId,
  harnessActions,
  shallowEqual,
  useStoreSelector,
  type ChatConfigPatch,
  type HarnessState,
} from './state/store';
import type {
  AccessMode,
  AgentMessage,
  ChatSummary,
  ChatTask,
  Compaction,
  ComposerImage,
  ComposerSegment,
  FileChange,
  LightboxImage,
  LiveStreamState,
  Message,
  OpenFileRequest,
  PendingApprovalInfo,
  Project,
  PrompterModelConfig,
  PrompterSessionState,
  Provider,
  QueuedSteerMessage,
  ReasoningLevel,
  RightPanelTab,
  RuleOverrides,
  StageName,
  TaskAutopilotPhase,
  TerminalSummary,
} from './types';
import {
  dataTransferHasFiles,
  extractAttachmentFilesFromDataTransfer,
  isLightboxMediaMime,
  readAttachmentFilesToComposerImages,
  UNSUPPORTED_ATTACHMENT_ERROR,
} from './utils/images';
import {
  createQuoteId,
  extractBtwCommandSegments,
  extractCompactCommandSegments,
  hasSendableDraftContent,
  segmentsToClipboardText,
} from './utils/segments';

const EMPTY_MESSAGES: Message[] = [];
const EMPTY_COMPACTIONS: Compaction[] = [];
const EMPTY_QUEUED_STEERS: QueuedSteerMessage[] = [];
const EMPTY_PENDING_APPROVALS: PendingApprovalInfo[] = [];
const EMPTY_SUBAGENTS: ChatSummary[] = [];
const EMPTY_TASKS: ChatTask[] = [];
const EMPTY_TABS: RightPanelTab[] = [];
const EMPTY_AGENT_MESSAGES: AgentMessage[] = [];
const EMPTY_COMPOSER_IMAGES: ComposerImage[] = [];
const EMPTY_COMPOSER_SEGMENTS: ComposerSegment[] = [];
const EMPTY_PROVIDERS: Provider[] = [];
const EMPTY_TERMINALS: TerminalSummary[] = [];
const EMPTY_FILE_CHANGES: FileChange[] = [];
const EMPTY_STRING_SET = new Set<string>();
const EMPTY_LIVE_STREAMS: Record<string, LiveStreamState> = {};
const EMPTY_FILE_REVISIONS: Record<string, number> = {};

const STAGE_LIVE_STREAM_CACHE = new Map<StageName | null, LiveStreamState>();
function getStageOnlyLiveStream(stage: StageName | null): LiveStreamState {
  let stub = STAGE_LIVE_STREAM_CACHE.get(stage);
  if (!stub) {
    stub = {
      activeStage: stage,
      stageStartedAtMs: 0,
      totalStartedAtMs: 0,
      completedStages: [],
      targetThinking: '',
      displayedThinking: '',
      targetContent: '',
      displayedContent: '',
      blocks: [],
      fileChanges: [],
      isFinishing: false,
    };
    STAGE_LIVE_STREAM_CACHE.set(stage, stub);
  }
  return stub;
}

interface LightboxState {
  images: LightboxImage[];
  index: number;
}

interface PendingDraftConfig {
  providerId: string | null;
  model: string;
  reasoning: ReasoningLevel;
  access_mode: AccessMode;
}

function resolveEffectiveConfig(
  hasActiveChat: boolean,
  chatProviderId: string | null,
  chatModel: string,
  chatReasoning: ReasoningLevel,
  chatAccessMode: AccessMode,
  providers: Provider[],
  pendingConfig: PendingDraftConfig,
): {
  selectedProviderId: string | null;
  selectedModel: string;
  selectedReasoning: ReasoningLevel;
  selectedAccessMode: AccessMode;
} {
  if (hasActiveChat) {
    return {
      selectedProviderId: chatProviderId,
      selectedModel: chatModel,
      selectedReasoning: chatReasoning,
      selectedAccessMode: chatAccessMode,
    };
  }
  let effectiveProvider: Provider | null = null;
  if (providers.length > 0) {
    if (pendingConfig.providerId) {
      effectiveProvider =
        providers.find((p) => p.id === pendingConfig.providerId) ?? providers[0];
    } else {
      effectiveProvider = providers[0];
    }
  }
  const effectiveModel = effectiveProvider
    ? pendingConfig.model && effectiveProvider.selected_models.includes(pendingConfig.model)
      ? pendingConfig.model
      : (effectiveProvider.selected_models[0] ?? '')
    : '';
  return {
    selectedProviderId: effectiveProvider?.id ?? null,
    selectedModel: effectiveModel,
    selectedReasoning: pendingConfig.reasoning,
    selectedAccessMode: pendingConfig.access_mode,
  };
}

// Stable stateless store action wrappers (never re-created across renders)
const handleCloseRightPanel = () => harnessActions.setRightPanelOpen(false);
const handleToggleRightPanel = () => harnessActions.toggleRightPanel();
const handleOpenRightPanelLauncher = () => harnessActions.openRightPanelLauncher();
const handleSelectRightPanelTab = (tabId: string) => harnessActions.selectRightPanelTab(tabId);
const handleCloseRightPanelTab = (tabId: string) => harnessActions.closeRightPanelTab(tabId);
const handleOpenSideChatTab = (sideId: string) => {
  void harnessActions.openRightPanelChatTab(sideId, 'side_chat');
};
const handleOpenSubagentsGraph = () => harnessActions.openSubagentsGraph();
const handleOpenTasksTab = () => harnessActions.openTasksTab();
const handleOpenSubagentTab = (subId: string) => {
  void harnessActions.openSubagentSideChat(subId);
};
const handleOpenFile = (req: OpenFileRequest) => harnessActions.openFileTab(req);
const handleOpenBrowser = () => harnessActions.openBrowserTab();
const handleOpenBrowserUrl = (url: string) => harnessActions.openBrowserTab(url);
const handleUpdateBrowserTab = (
  tabId: string,
  patch: { url?: string; viewport?: 'desktop' | 'mobile' },
) => harnessActions.updateBrowserTab(tabId, patch);
const handleUpdateTaskAction = (
  chatId: string,
  taskId: string,
  patch: { content?: string; completed?: boolean },
) => {
  void harnessActions.updateTaskInChat(chatId, taskId, patch);
};
const handleDeleteTaskAction = (chatId: string, taskId: string) => {
  void harnessActions.deleteTaskInChat(chatId, taskId);
};
const handleClearCompletedTasksAction = (chatId: string) => {
  void harnessActions.clearCompletedTasksInChat(chatId);
};
const handleSideDraftChangeAction = (cid: string, segs: ComposerSegment[]) =>
  harnessActions.setComposerDraft(cid, segs);
const handleSideAddDraftImagesAction = (cid: string, imgs: ComposerImage[]) =>
  harnessActions.addComposerImages(cid, imgs);
const handleSideRemoveDraftImageAction = (cid: string, imgId: string) =>
  harnessActions.removeComposerImage(cid, imgId);
const handleSideRestoreDraftAction = (
  cid: string,
  segs: ComposerSegment[],
  imgs: ComposerImage[],
) => harnessActions.restoreComposerDraftIfEmpty(cid, segs, imgs);
const handleSideSendMessageAction = (
  cid: string,
  segs: ComposerSegment[],
  imgs: ComposerImage[],
) => {
  void harnessActions.sendMessage(cid, segs, imgs);
};
const handleSideStopChatAction = (cid: string) => {
  void harnessActions.stopGeneration(cid);
};
const handleSideRewindChatAction = (cid: string, seq: number, toolCallId?: string) =>
  harnessActions.rewindToMessage(cid, seq, toolCallId);
const handleSideDeleteItemAction = (cid: string) => {
  void harnessActions.deleteChat(cid);
};
const handleSideUpdateChatConfigAction = (cid: string, patch: ChatConfigPatch) => {
  void harnessActions.updateChatConfig(cid, patch);
};
const handleRenameChatAction = (id: string, title: string) => {
  void harnessActions.updateChatConfig(id, { title });
};
const handleTogglePinChatAction = (id: string, pinned: boolean) => {
  void harnessActions.updateChatConfig(id, { pinned });
};
const handleDeleteChatAction = (id: string) => {
  void harnessActions.deleteChat(id);
};
const handleSelectProjectAction = (id: string | null) => {
  harnessActions.selectProject(id);
};
const handleDeleteProjectAction = (id: string) => {
  void harnessActions.deleteProject(id);
};
const handleKillTerminalAction = (id: string) => {
  void harnessActions.killOrDismissTerminal(id);
};
const handleSendStdinAction = (id: string, input: string) => {
  void harnessActions.sendTerminalStdin(id, input);
};
const handleCloseSettingsAction = () => {
  harnessActions.setSettingsOpen(false);
};
const handleProvidersChangedAction = () => {
  void harnessActions.refreshProviders();
};
const handleSubmitRemoteProjectPath = async (path: string, name?: string) => {
  await harnessActions.createProjectOrThrow(path, name);
};

// ---------------------------------------------------------------------------
// 1. ConnectedSidebar — 0 re-renders/sec during token streaming
// ---------------------------------------------------------------------------

interface SidebarSelection {
  projects: Project[];
  activeProjectId: string | null;
  chats: ChatSummary[];
  sideChatsByRoot: Record<string, ChatSummary[]>;
  activeChatId: string | null;
  activeSideChatId: string | null;
  liveChatIdsKey: string;
  unreadCompletedChatIds: Record<string, true>;
}

function selectSidebarState(s: HarnessState): SidebarSelection {
  const ids = collectLiveSidebarChatIds(s);
  const liveChatIdsKey = ids.size > 0 ? Array.from(ids).sort().join('\0') : '';
  return {
    projects: s.projects,
    activeProjectId: s.activeProjectId,
    chats: s.chats,
    sideChatsByRoot: s.sideChatsByRoot,
    activeChatId: s.activeChatId,
    activeSideChatId: getActiveViewedSideChatId(s),
    liveChatIdsKey,
    unreadCompletedChatIds: s.unreadCompletedChatIds,
  };
}

interface ConnectedSidebarProps {
  collapsed: boolean;
  isRemote: boolean;
  onToggleCollapse: () => void;
  onOpenSearch: () => void;
  onNewChat: (projectId?: string | null) => void;
  onSelectChat: (id: string) => void;
  onSelectSideChat: (rootChatId: string, sideChatId: string) => void;
  onPickProjectFolder: () => Promise<void> | void;
  onOpenSettings: () => void;
  onSelectChatAfterMobile: () => void;
}

const ConnectedSidebar = memo(function ConnectedSidebar({
  collapsed,
  isRemote,
  onToggleCollapse,
  onOpenSearch,
  onNewChat,
  onSelectChat,
  onSelectSideChat,
  onPickProjectFolder,
  onOpenSettings,
  onSelectChatAfterMobile,
}: ConnectedSidebarProps) {
  const {
    projects,
    activeProjectId,
    chats,
    sideChatsByRoot,
    activeChatId,
    activeSideChatId,
    liveChatIdsKey,
    unreadCompletedChatIds,
  } = useStoreSelector(selectSidebarState, shallowEqual);

  const liveChatIds = useMemo(
    () => (liveChatIdsKey ? new Set(liveChatIdsKey.split('\0')) : EMPTY_STRING_SET),
    [liveChatIdsKey],
  );

  return (
    <Sidebar
      projects={projects}
      activeProjectId={activeProjectId}
      chats={chats}
      sideChatsByRoot={sideChatsByRoot}
      activeChatId={activeChatId}
      activeSideChatId={activeSideChatId}
      liveChatIds={liveChatIds}
      unreadCompletedChatIds={unreadCompletedChatIds}
      collapsed={collapsed}
      onToggleCollapse={onToggleCollapse}
      onOpenSearch={onOpenSearch}
      onNewChat={onNewChat}
      onSelectChat={onSelectChat}
      onSelectSideChat={onSelectSideChat}
      onSelectProject={handleSelectProjectAction}
      onPickProjectFolder={onPickProjectFolder}
      onDeleteProject={handleDeleteProjectAction}
      onRenameChat={handleRenameChatAction}
      onTogglePinChat={handleTogglePinChatAction}
      onDeleteChat={handleDeleteChatAction}
      onOpenSettings={onOpenSettings}
      isRemote={isRemote}
      onSelectChatAfterMobile={onSelectChatAfterMobile}
    />
  );
});

// ---------------------------------------------------------------------------
// 2. MainChatPane — isolated strictly to activeChatId
// ---------------------------------------------------------------------------

interface MainChatPaneSelection {
  activeChatId: string | null;
  projectPath: string | null;
  messages: Message[];
  compactions: Compaction[];
  queuedMessages: QueuedSteerMessage[];
  pendingApprovals: PendingApprovalInfo[];
  liveStream: LiveStreamState | null;
  chatStatusGenerating: boolean;
  hasRunningSubagents: boolean;
  loadingMessages: boolean;
  hasProviders: boolean;
  agentDirectoryKey: string;
}

// Mirrors backend `list_subtree_chat_ids`: excludes `/btw` side chats and subagents spawned beneath them.
function hasRunningMainSubtreeSubagents(
  rootId: string,
  subs: ChatSummary[],
  liveStreamsByChat: Record<string, LiveStreamState>,
): boolean {
  if (subs.length === 0) return false;
  const childrenByParent = new Map<string, ChatSummary[]>();
  for (let i = 0; i < subs.length; i++) {
    const sub = subs[i];
    if (!sub.parent_chat_id) continue;
    let bucket = childrenByParent.get(sub.parent_chat_id);
    if (!bucket) {
      bucket = [];
      childrenByParent.set(sub.parent_chat_id, bucket);
    }
    bucket.push(sub);
  }
  const queue: string[] = [rootId];
  const visited = new Set<string>([rootId]);
  for (let cursor = 0; cursor < queue.length; cursor++) {
    const children = childrenByParent.get(queue[cursor]);
    if (!children) continue;
    for (let i = 0; i < children.length; i++) {
      const child = children[i];
      if (Boolean(liveStreamsByChat[child.id]) || child.status === 'generating') {
        return true;
      }
      if (!visited.has(child.id)) {
        visited.add(child.id);
        queue.push(child.id);
      }
    }
  }
  return false;
}

function selectMainChatPaneState(s: HarnessState): MainChatPaneSelection {
  const id = s.activeChatId;
  const activeChat = id ? (s.chats.find((c) => c.id === id) ?? null) : null;
  const effectiveProjectId = activeChat ? activeChat.project_id : s.activeProjectId;
  const projectPath = effectiveProjectId
    ? (s.projects.find((p) => p.id === effectiveProjectId)?.path ?? null)
    : null;
  const subs = id ? (s.subagentsByRoot[id] ?? EMPTY_SUBAGENTS) : EMPTY_SUBAGENTS;
  const sides = id ? (s.sideChatsByRoot[id] ?? EMPTY_SUBAGENTS) : EMPTY_SUBAGENTS;

  const hasRunningSubagents = id
    ? hasRunningMainSubtreeSubagents(id, subs, s.liveStreamsByChat)
    : false;

  let agentDirectoryKey = '';
  if (sides.length > 0 || subs.length > 0) {
    const parts: string[] = [];
    for (let i = 0; i < sides.length; i++) {
      const sc = sides[i];
      const handle = sc.agent_name?.replace(/^@/, '').trim().toLowerCase() ?? '';
      parts.push(`S\t${handle}\t${sc.id}`);
    }
    for (let i = 0; i < subs.length; i++) {
      const sub = subs[i];
      const handle =
        sub.agent_name?.replace(/^@/, '').trim().toLowerCase() ||
        sub.title.replace(/^@/, '').trim().toLowerCase();
      parts.push(`A\t${handle}\t${sub.id}`);
    }
    agentDirectoryKey = parts.join('\n');
  }

  return {
    activeChatId: id,
    projectPath,
    messages: id ? (s.messagesByChat[id] ?? EMPTY_MESSAGES) : EMPTY_MESSAGES,
    compactions: id ? (s.compactionsByChat[id] ?? EMPTY_COMPACTIONS) : EMPTY_COMPACTIONS,
    queuedMessages: id ? (s.queuedSteersByChat[id] ?? EMPTY_QUEUED_STEERS) : EMPTY_QUEUED_STEERS,
    pendingApprovals: id
      ? (s.pendingApprovalsByChat[id] ?? EMPTY_PENDING_APPROVALS)
      : EMPTY_PENDING_APPROVALS,
    liveStream: id ? (s.liveStreamsByChat[id] ?? null) : null,
    chatStatusGenerating: activeChat?.status === 'generating',
    hasRunningSubagents,
    loadingMessages: s.loadingMessages,
    hasProviders: s.providers.length > 0,
    agentDirectoryKey,
  };
}

interface MainChatPaneProps {
  onCopy: (text: string) => void;
  onRewind: (seq: number) => void;
  onQuoteText: (text: string) => void;
  onAskBtw: (text: string) => void;
  onPreviewImages: (images: LightboxImage[], index: number) => void;
  onOpenSettings: () => void;
}

const MainChatPane = memo(function MainChatPane({
  onCopy,
  onRewind,
  onQuoteText,
  onAskBtw,
  onPreviewImages,
  onOpenSettings,
}: MainChatPaneProps) {
  const {
    activeChatId,
    projectPath,
    messages,
    compactions,
    queuedMessages,
    pendingApprovals,
    liveStream,
    chatStatusGenerating,
    hasRunningSubagents,
    loadingMessages,
    hasProviders,
    agentDirectoryKey,
  } = useStoreSelector(selectMainChatPaneState, shallowEqual);

  const agentDirectoryKeyRef = useRef(agentDirectoryKey);
  useLayoutEffect(() => {
    agentDirectoryKeyRef.current = agentDirectoryKey;
  }, [agentDirectoryKey]);

  const handleOpenMainAgentByHandle = useCallback(
    (handle: string, fallbackHandle?: string): boolean => {
      const raw = agentDirectoryKeyRef.current;
      if (!raw) return false;
      const entries = raw.split('\n').map((row) => {
        const [kind, rowHandle, rowId] = row.split('\t');
        return { kind, rowHandle, rowId, rowIdLower: (rowId ?? '').toLowerCase() };
      });
      const openEntry = (entry: (typeof entries)[number] | undefined): boolean => {
        if (!entry?.rowId) return false;
        if (entry.kind === 'S') {
          void harnessActions.openRightPanelChatTab(entry.rowId, 'side_chat');
          return true;
        }
        if (entry.kind === 'A') {
          void harnessActions.openSubagentSideChat(entry.rowId);
          return true;
        }
        return false;
      };
      const tryResolve = (ref?: string): boolean => {
        const clean = ref?.replace(/^@/, '').trim().toLowerCase() ?? '';
        if (!clean) return false;
        const exactId = entries.find((e) => e.rowIdLower === clean);
        if (exactId) return openEntry(exactId);
        const sideHandle = entries.find((e) => e.kind === 'S' && e.rowHandle === clean);
        if (sideHandle) return openEntry(sideHandle);
        const subHandle = entries.find((e) => e.kind === 'A' && e.rowHandle === clean);
        if (subHandle) return openEntry(subHandle);
        if (clean.length >= 6) {
          const prefixMatch = entries.find((e) => e.rowIdLower.startsWith(clean));
          if (prefixMatch) return openEntry(prefixMatch);
        }
        return false;
      };
      return tryResolve(handle) || tryResolve(fallbackHandle);
    },
    [],
  );

  return (
    <MessageList
      chatId={activeChatId}
      projectPath={projectPath}
      messages={messages}
      compactions={compactions}
      queuedMessages={queuedMessages}
      pendingApprovals={pendingApprovals}
      liveStream={liveStream}
      isGenerating={Boolean(liveStream) || chatStatusGenerating}
      disableRewind={hasRunningSubagents}
      rewindDisabledTitle={hasRunningSubagents ? 'Stop running subagents to rewind' : undefined}
      loading={loadingMessages}
      onCopy={onCopy}
      onRewind={onRewind}
      onQuoteText={onQuoteText}
      onAskBtw={onAskBtw}
      onPreviewImages={onPreviewImages}
      onOpenFile={handleOpenFile}
      onOpenBrowserUrl={handleOpenBrowserUrl}
      onOpenAgentByHandle={handleOpenMainAgentByHandle}
      hasProviders={hasProviders}
      onOpenSettings={onOpenSettings}
    />
  );
});

// ---------------------------------------------------------------------------
// 3. ConnectedTerminalBar — 0 re-renders during text streaming
// ---------------------------------------------------------------------------

function selectActiveTerminals(s: HarnessState): TerminalSummary[] {
  if (s.terminals.length === 0) return EMPTY_TERMINALS;
  if (!s.activeChatId) return s.terminals;
  const validIds = new Set<string>([s.activeChatId]);
  const subs = s.subagentsByRoot[s.activeChatId] ?? EMPTY_SUBAGENTS;
  for (let i = 0; i < subs.length; i++) {
    validIds.add(subs[i].id);
  }
  const sides = s.sideChatsByRoot[s.activeChatId] ?? EMPTY_SUBAGENTS;
  for (let i = 0; i < sides.length; i++) {
    validIds.add(sides[i].id);
  }
  const filtered = s.terminals.filter((t) => validIds.has(t.chat_id));
  return filtered.length === 0 ? EMPTY_TERMINALS : filtered;
}

const ConnectedTerminalBar = memo(function ConnectedTerminalBar() {
  const activeTerminals = useStoreSelector(selectActiveTerminals, shallowEqual);
  return (
    <TerminalBar
      terminals={activeTerminals}
      onKillOrDismiss={handleKillTerminalAction}
      onSendStdin={handleSendStdinAction}
    />
  );
});

interface LiveChangedFilesSelection {
  files: FileChange[];
  projectPath: string | null;
  turnKey: string | null;
}

function selectLiveChangedFiles(s: HarnessState): LiveChangedFilesSelection {
  const id = s.activeChatId;
  const live = id ? s.liveStreamsByChat[id] : null;
  const files =
    live?.fileChanges && live.fileChanges.length > 0 ? live.fileChanges : EMPTY_FILE_CHANGES;
  if (files.length === 0) {
    return {
      files: EMPTY_FILE_CHANGES,
      projectPath: null,
      turnKey: null,
    };
  }
  const activeChat = id ? (s.chats.find((c) => c.id === id) ?? null) : null;
  const project =
    activeChat?.project_id != null
      ? (s.projects.find((p) => p.id === activeChat.project_id) ?? null)
      : null;
  return {
    files,
    projectPath: project?.path ?? null,
    turnKey: live ? `${id}:${live.totalStartedAtMs}` : null,
  };
}

const ConnectedLiveChangedFilesBar = memo(function ConnectedLiveChangedFilesBar() {
  const { files, projectPath, turnKey } = useStoreSelector(selectLiveChangedFiles, shallowEqual);
  if (files.length === 0) return null;
  return (
    <div className="changed-files-dock-wrap">
      <ChangedFilesCard
        key={turnKey ?? 'live'}
        files={files}
        projectPath={projectPath}
        onOpenFile={handleOpenFile}
        variant="docked"
      />
    </div>
  );
});

// ---------------------------------------------------------------------------
// 4. MainComposerPane — 0 re-renders/sec during token streaming
// ---------------------------------------------------------------------------

interface MainComposerSelection {
  activeChatId: string | null;
  activeProjectId: string | null;
  hasActiveChat: boolean;
  chatProviderId: string | null;
  chatModel: string;
  chatReasoning: ReasoningLevel;
  chatAccessMode: AccessMode;
  providers: Provider[];
  draft: ComposerSegment[];
  draftImages: ComposerImage[];
  contextTokens: number;
  isGenerating: boolean;
  prompterEnabled: boolean;
  prompterConfig: PrompterModelConfig | null;
  prompterSession: PrompterSessionState | undefined;
}

function selectMainComposerState(s: HarnessState): MainComposerSelection {
  const id = s.activeChatId;
  const chat = id ? (s.chats.find((c) => c.id === id) ?? null) : null;
  const draftKey = id ?? '';
  return {
    activeChatId: id,
    activeProjectId: s.activeProjectId,
    hasActiveChat: chat !== null,
    chatProviderId: chat ? chat.provider_id : null,
    chatModel: chat ? chat.model : '',
    chatReasoning: chat ? chat.reasoning : 'off',
    chatAccessMode: chat?.access_mode ?? 'all',
    providers: s.providers,
    draft: s.composerDraftByChat[draftKey] ?? EMPTY_COMPOSER_SEGMENTS,
    draftImages: s.composerImagesByChat[draftKey] ?? EMPTY_COMPOSER_IMAGES,
    contextTokens: id ? (s.contextTokensByChat[id] ?? chat?.context_tokens ?? 0) : 0,
    isGenerating: Boolean(id && s.liveStreamsByChat[id]) || chat?.status === 'generating',
    prompterEnabled: s.prompterEnabled,
    prompterConfig: s.prompterConfig,
    prompterSession: s.prompterSessionsByKey[draftKey],
  };
}

interface MainComposerPaneProps {
  composerRef: React.RefObject<ComposerHandle | null>;
  isDraggingFiles: boolean;
  focusTrigger: number;
  isRemote: boolean;
  pendingConfig: PendingDraftConfig;
  onUpdatePendingConfig: React.Dispatch<React.SetStateAction<PendingDraftConfig>>;
  onAddImages: (files: File[], totalDroppedCount?: number) => void;
  onPreviewImages: (images: LightboxImage[], index: number) => void;
  onOpenSettings: () => void;
}

const MainComposerPane = memo(function MainComposerPane({
  composerRef,
  isDraggingFiles,
  focusTrigger,
  isRemote,
  pendingConfig,
  onUpdatePendingConfig,
  onAddImages,
  onPreviewImages,
  onOpenSettings,
}: MainComposerPaneProps) {
  const {
    activeChatId,
    activeProjectId,
    hasActiveChat,
    chatProviderId,
    chatModel,
    chatReasoning,
    chatAccessMode,
    providers,
    draft,
    draftImages,
    contextTokens,
    isGenerating,
    prompterEnabled,
    prompterConfig,
    prompterSession,
  } = useStoreSelector(selectMainComposerState, shallowEqual);

  const draftKey = activeChatId ?? '';

  const { selectedProviderId, selectedModel, selectedReasoning, selectedAccessMode } = useMemo(
    () =>
      resolveEffectiveConfig(
        hasActiveChat,
        chatProviderId,
        chatModel,
        chatReasoning,
        chatAccessMode,
        providers,
        pendingConfig,
      ),
    [
      hasActiveChat,
      chatProviderId,
      chatModel,
      chatReasoning,
      chatAccessMode,
      providers,
      pendingConfig,
    ],
  );

  const prompterFallbackConfig = useMemo(
    () => ({
      providerId: selectedProviderId,
      model: selectedModel,
      reasoning: selectedReasoning,
    }),
    [selectedProviderId, selectedModel, selectedReasoning],
  );

  const effectivePrompterConfig = useMemo(
    () => resolveEffectivePrompterConfig(providers, prompterConfig, prompterFallbackConfig),
    [providers, prompterConfig, prompterFallbackConfig],
  );

  const latestRef = useRef({
    activeChatId,
    activeProjectId,
    hasActiveChat,
    chatModel,
    providers,
    draftKey,
    draft,
    draftImages,
    selectedProviderId,
    selectedModel,
    selectedReasoning,
    selectedAccessMode,
    prompterEnabled,
    prompterConfig,
    prompterSession,
    effectivePrompterConfig,
    onOpenSettings,
    onPreviewImages,
    onUpdatePendingConfig,
  });
  useLayoutEffect(() => {
    latestRef.current = {
      activeChatId,
      activeProjectId,
      hasActiveChat,
      chatModel,
      providers,
      draftKey,
      draft,
      draftImages,
      selectedProviderId,
      selectedModel,
      selectedReasoning,
      selectedAccessMode,
      prompterEnabled,
      prompterConfig,
      prompterSession,
      effectivePrompterConfig,
      onOpenSettings,
      onPreviewImages,
      onUpdatePendingConfig,
    };
  });

  const handleDraftChange = useCallback((segments: ComposerSegment[]) => {
    harnessActions.setComposerDraft(latestRef.current.draftKey, segments);
  }, []);

  const handleRemoveImage = useCallback((imageId: string) => {
    harnessActions.removeComposerImage(latestRef.current.draftKey, imageId);
  }, []);

  const handlePreviewComposerImage = useCallback((index: number) => {
    const { draftImages: imgs, onPreviewImages: preview } = latestRef.current;
    const target = imgs[index];
    if (!target || !isLightboxMediaMime(target.mimeType)) return;
    const previewable = imgs.filter((img) => isLightboxMediaMime(img.mimeType));
    const previewIndex = previewable.findIndex((img) => img.id === target.id);
    if (previewIndex < 0) return;
    preview(
      previewable.map((img) => ({
        src: img.previewUrl,
        alt: img.filename,
        mimeType: img.mimeType,
      })),
      previewIndex,
    );
  }, []);

  const handleSelectProvider = useCallback((providerId: string) => {
    const {
      activeChatId: cid,
      hasActiveChat: hasChat,
      chatModel: currentModel,
      providers: curProviders,
      onUpdatePendingConfig: setPending,
    } = latestRef.current;
    const targetProvider = curProviders.find((p) => p.id === providerId) ?? null;
    const nextModel = targetProvider?.selected_models[0] ?? '';

    if (hasChat && cid) {
      const keepCurrentModel =
        targetProvider?.selected_models.includes(currentModel) ?? false;
      void harnessActions.updateChatConfig(cid, {
        provider_id: providerId,
        model: keepCurrentModel ? currentModel : nextModel,
      });
    } else {
      setPending((prev) => ({
        ...prev,
        providerId,
        model: nextModel,
      }));
    }
  }, []);

  const handleSelectModel = useCallback((model: string) => {
    const {
      activeChatId: cid,
      hasActiveChat: hasChat,
      onUpdatePendingConfig: setPending,
    } = latestRef.current;
    if (hasChat && cid) {
      void harnessActions.updateChatConfig(cid, { model });
    } else {
      setPending((prev) => ({ ...prev, model }));
    }
  }, []);

  const handleSelectReasoning = useCallback((reasoning: ReasoningLevel) => {
    const {
      activeChatId: cid,
      hasActiveChat: hasChat,
      onUpdatePendingConfig: setPending,
    } = latestRef.current;
    if (hasChat && cid) {
      void harnessActions.updateChatConfig(cid, { reasoning });
    } else {
      setPending((prev) => ({ ...prev, reasoning }));
    }
  }, []);

  const handleSelectAccessMode = useCallback((access_mode: AccessMode) => {
    const {
      activeChatId: cid,
      hasActiveChat: hasChat,
      onUpdatePendingConfig: setPending,
    } = latestRef.current;
    if (hasChat && cid) {
      void harnessActions.updateChatConfig(cid, { access_mode });
    } else {
      setPending((prev) => ({ ...prev, access_mode }));
    }
  }, []);

  const handleSend = useCallback((overrideSegments?: ComposerSegment[]) => {
    const {
      activeChatId: cid,
      activeProjectId: pid,
      draftKey: key,
      draft: curDraft,
      draftImages: imagesToSend,
      selectedProviderId: provId,
      selectedModel: model,
      selectedReasoning: reasoning,
      selectedAccessMode: accessMode,
      prompterEnabled: isPrompterEnabled,
      prompterSession: curPrompterSession,
      effectivePrompterConfig: effPrompter,
      onOpenSettings: openSettings,
    } = latestRef.current;
    const contentSegments = Array.isArray(overrideSegments) ? overrideSegments : curDraft;
    if (!hasSendableDraftContent(contentSegments) && imagesToSend.length === 0) return;

    const btw = extractBtwCommandSegments(contentSegments);
    if (btw.matched) {
      harnessActions.setComposerDraft(key, EMPTY_COMPOSER_SEGMENTS);
      harnessActions.setComposerImages(key, []);
      void harnessActions
        .createAndOpenSideChat({
          sourceChatId: cid,
          sendSegments: btw.remaining,
          sendImages: imagesToSend,
          config: {
            provider_id: provId,
            model,
            reasoning,
            access_mode: accessMode,
            project_id: pid,
          },
        })
        .then((created) => {
          if (!created) {
            harnessActions.restoreComposerDraftIfEmpty(key, contentSegments, imagesToSend);
          }
        });
      return;
    }

    if (extractCompactCommandSegments(contentSegments).matched) {
      if (!cid) {
        harnessActions.setError('Cannot compact an empty chat. Start a conversation first.');
        return;
      }
      void harnessActions.sendMessage(cid, contentSegments, imagesToSend);
      return;
    }

    if (isPrompterEnabled) {
      const text = segmentsToClipboardText(contentSegments).trim();
      const newImages = extractNewPrompterImages(
        curPrompterSession?.messages ?? [],
        imagesToSend,
      );
      if (!text && newImages.length === 0) return;
      if (!effPrompter.hasValidModel) {
        harnessActions.setError('Configure a provider and model before using Prompter Mode.');
        openSettings();
        return;
      }
      harnessActions.setComposerDraft(key, EMPTY_COMPOSER_SEGMENTS);
      void harnessActions.sendPrompterMessage({
        draftKey: key,
        chatId: cid,
        providerId: effPrompter.providerId,
        model: effPrompter.model,
        reasoning: effPrompter.reasoning,
        text,
        images: imagesToSend,
        attachmentNames: imagesToSend.map((img) => img.filename).filter(Boolean),
      });
      return;
    }

    if (cid) {
      void harnessActions.sendMessage(cid, contentSegments, imagesToSend);
      return;
    }

    void harnessActions.sendMessage(null, contentSegments, imagesToSend, {
      provider_id: provId,
      model,
      reasoning,
      access_mode: accessMode,
      project_id: pid,
    });
  }, []);

  const handleSendPrompterToChat = useCallback((finalPrompt: string) => {
    const trimmed = finalPrompt.trim();
    if (!trimmed) return;
    const {
      activeChatId: cid,
      activeProjectId: pid,
      draftKey: key,
      draftImages: imagesToSend,
      selectedProviderId: provId,
      selectedModel: model,
      selectedReasoning: reasoning,
      selectedAccessMode: accessMode,
    } = latestRef.current;
    const finalSegments: ComposerSegment[] = [{ type: 'text', text: trimmed }];
    harnessActions.clearPrompterSession(key);
    if (cid) {
      void harnessActions.sendMessage(cid, finalSegments, imagesToSend);
      return;
    }
    void harnessActions.sendMessage(null, finalSegments, imagesToSend, {
      provider_id: provId,
      model,
      reasoning,
      access_mode: accessMode,
      project_id: pid,
    });
  }, []);

  const handleTogglePrompter = useCallback(() => {
    harnessActions.togglePrompterEnabled();
  }, []);

  const handleClosePrompter = useCallback(() => {
    harnessActions.setPrompterEnabled(false);
  }, []);

  const handleStopPrompter = useCallback(() => {
    harnessActions.stopPrompter(latestRef.current.draftKey);
  }, []);

  const handleClearPrompter = useCallback(() => {
    harnessActions.clearPrompterSession(latestRef.current.draftKey);
  }, []);

  const handleStartPrompterEdit = useCallback((text: string) => {
    harnessActions.setPrompterEditing(latestRef.current.draftKey, text);
  }, []);

  const handleChangePrompterEdit = useCallback((text: string) => {
    harnessActions.setPrompterEditing(latestRef.current.draftKey, text);
  }, []);

  const handleCancelPrompterEdit = useCallback(() => {
    harnessActions.setPrompterEditing(latestRef.current.draftKey, null);
  }, []);

  const handleDismissPrompterError = useCallback(() => {
    harnessActions.clearPrompterError(latestRef.current.draftKey);
  }, []);

  const handleChangePrompterConfig = useCallback((config: PrompterModelConfig | null) => {
    harnessActions.setPrompterConfig(config);
  }, []);

  const handleStop = useCallback(() => {
    const cid = latestRef.current.activeChatId;
    if (!cid) return;
    void harnessActions.stopGeneration(cid);
  }, []);

  const prompterSendDisabled = !selectedProviderId || !selectedModel.trim();

  return (
    <Composer
      ref={composerRef}
      draftKey={draftKey}
      chatId={activeChatId}
      projectId={activeProjectId}
      btwSourceChatId={activeChatId}
      surface="main"
      draft={draft}
      images={draftImages}
      isDraggingFiles={isDraggingFiles}
      onDraftChange={handleDraftChange}
      onAddImages={onAddImages}
      onRemoveImage={handleRemoveImage}
      onPreviewImage={handlePreviewComposerImage}
      onSend={handleSend}
      onStop={handleStop}
      isGenerating={isGenerating}
      providers={providers}
      selectedProviderId={selectedProviderId}
      selectedModel={selectedModel}
      selectedReasoning={selectedReasoning}
      selectedAccessMode={selectedAccessMode}
      onSelectProvider={handleSelectProvider}
      onSelectModel={handleSelectModel}
      onSelectReasoning={handleSelectReasoning}
      onSelectAccessMode={handleSelectAccessMode}
      onOpenSettings={onOpenSettings}
      focusTrigger={focusTrigger}
      contextTokens={contextTokens}
      isRemote={isRemote}
      prompterEnabled={prompterEnabled}
      prompterHasMessages={Boolean(prompterSession && prompterSession.messages.length > 0)}
      prompterHasValidModel={effectivePrompterConfig.hasValidModel}
      isPrompterGenerating={Boolean(prompterSession?.isGenerating)}
      onTogglePrompter={handleTogglePrompter}
      onStopPrompter={handleStopPrompter}
      prompterPanel={
        prompterEnabled ? (
          <PrompterPanel
            session={prompterSession}
            providers={providers}
            prompterConfig={prompterConfig}
            fallbackConfig={prompterFallbackConfig}
            onChangeConfig={handleChangePrompterConfig}
            onOpenSettings={onOpenSettings}
            onSendToChat={handleSendPrompterToChat}
            onClear={handleClearPrompter}
            onClose={handleClosePrompter}
            onStartEdit={handleStartPrompterEdit}
            onChangeEdit={handleChangePrompterEdit}
            onCancelEdit={handleCancelPrompterEdit}
            onDismissError={handleDismissPrompterError}
            sendDisabled={prompterSendDisabled}
          />
        ) : undefined
      }
    />
  );
});

// ---------------------------------------------------------------------------
// 5. ConnectedRightPanel — smart mode-aware stream isolation
// ---------------------------------------------------------------------------

interface RightPanelSelection {
  open: boolean;
  rootChat: ChatSummary | null;
  projectPath: string | null;
  fileRevisionByPath: Record<string, number>;
  sideChats: ChatSummary[];
  subagents: ChatSummary[];
  agentMessages: AgentMessage[];
  tasks: ChatTask[];
  tabs: RightPanelTab[];
  activeTabId: string | null;
  activeRightTabChatId: string | null;
  activeRightTabKind: 'side_chat' | 'subagent' | null;
  activeRightChatMessagesUndefined: boolean;
  focusSeq: number;
  activeTabMessages: Message[];
  activeTabCompactions: Compaction[];
  activeTabContextTokens: number;
  activeTabQueuedMessages: QueuedSteerMessage[];
  activeTabLiveStream: LiveStreamState | null;
  loadingSubagentMessages: boolean;
  busyIdsKey: string;
  graphLiveStagesKey: string;
  providers: Provider[];
  draft: ComposerSegment[];
  draftImages: ComposerImage[];
}

const CLOSED_RIGHT_PANEL_SELECTION: RightPanelSelection = {
  open: false,
  rootChat: null,
  projectPath: null,
  fileRevisionByPath: EMPTY_FILE_REVISIONS,
  sideChats: EMPTY_SUBAGENTS,
  subagents: EMPTY_SUBAGENTS,
  agentMessages: EMPTY_AGENT_MESSAGES,
  tasks: EMPTY_TASKS,
  tabs: EMPTY_TABS,
  activeTabId: null,
  activeRightTabChatId: null,
  activeRightTabKind: null,
  activeRightChatMessagesUndefined: false,
  focusSeq: 0,
  activeTabMessages: EMPTY_MESSAGES,
  activeTabCompactions: EMPTY_COMPACTIONS,
  activeTabContextTokens: 0,
  activeTabQueuedMessages: EMPTY_QUEUED_STEERS,
  activeTabLiveStream: null,
  loadingSubagentMessages: false,
  busyIdsKey: '',
  graphLiveStagesKey: '',
  providers: EMPTY_PROVIDERS,
  draft: EMPTY_COMPOSER_SEGMENTS,
  draftImages: EMPTY_COMPOSER_IMAGES,
};

function selectRightPanelState(s: HarnessState): RightPanelSelection {
  if (!s.rightPanelOpen) {
    return CLOSED_RIGHT_PANEL_SELECTION;
  }

  const rootId = s.activeChatId;
  const rootKey = rootId ?? '__landing__';
  const rootChat = rootId ? (s.chats.find((c) => c.id === rootId) ?? null) : null;
  const effectiveProjectId = rootChat ? rootChat.project_id : s.activeProjectId;
  const projectPath = effectiveProjectId
    ? (s.projects.find((p) => p.id === effectiveProjectId)?.path ?? null)
    : null;
  const subagents = rootId ? (s.subagentsByRoot[rootId] ?? EMPTY_SUBAGENTS) : EMPTY_SUBAGENTS;
  const sideChats = rootId ? (s.sideChatsByRoot[rootId] ?? EMPTY_SUBAGENTS) : EMPTY_SUBAGENTS;
  const tasks = rootId ? (s.tasksByChat[rootId] ?? EMPTY_TASKS) : EMPTY_TASKS;
  const tabs = s.rightPanelTabsByRoot[rootKey] ?? EMPTY_TABS;
  const activeTabId = s.activeRightTabIdByRoot[rootKey] ?? null;
  const activeTab = activeTabId ? (tabs.find((t) => t.id === activeTabId) ?? null) : null;

  const isGraphTab = activeTab?.kind === 'graph';
  const activeRightTabChatId =
    activeTab && (activeTab.kind === 'side_chat' || activeTab.kind === 'subagent')
      ? activeTab.chatId
      : null;
  const activeRightTabKind =
    activeTab && (activeTab.kind === 'side_chat' || activeTab.kind === 'subagent')
      ? activeTab.kind
      : null;
  const activeRightChatMessagesUndefined = Boolean(
    activeRightTabChatId && s.messagesByChat[activeRightTabChatId] === undefined,
  );

  // Compact primitive busy-set key across root + sideChats + subagents
  const busyIds: string[] = [];
  if (rootChat && (Boolean(s.liveStreamsByChat[rootChat.id]) || rootChat.status === 'generating')) {
    busyIds.push(rootChat.id);
  }
  for (let i = 0; i < sideChats.length; i++) {
    const sc = sideChats[i];
    if (Boolean(s.liveStreamsByChat[sc.id]) || sc.status === 'generating') {
      busyIds.push(sc.id);
    }
  }
  for (let i = 0; i < subagents.length; i++) {
    const sub = subagents[i];
    if (Boolean(s.liveStreamsByChat[sub.id]) || sub.status === 'generating') {
      busyIds.push(sub.id);
    }
  }
  const busyIdsKey = busyIds.length > 0 ? busyIds.sort().join('\0') : '';

  // Only subscribe to per-node activeStage transitions when SubagentGraph is visible
  let graphLiveStagesKey = '';
  if (isGraphTab) {
    const stageEntries: string[] = [];
    if (rootChat) {
      const rootLive = s.liveStreamsByChat[rootChat.id];
      if (rootLive) {
        stageEntries.push(`${rootChat.id}\t${rootLive.activeStage ?? ''}`);
      }
    }
    for (let i = 0; i < sideChats.length; i++) {
      const sc = sideChats[i];
      const scLive = s.liveStreamsByChat[sc.id];
      if (scLive) {
        stageEntries.push(`${sc.id}\t${scLive.activeStage ?? ''}`);
      }
    }
    for (let i = 0; i < subagents.length; i++) {
      const sub = subagents[i];
      const subLive = s.liveStreamsByChat[sub.id];
      if (subLive) {
        stageEntries.push(`${sub.id}\t${subLive.activeStage ?? ''}`);
      }
    }
    graphLiveStagesKey = stageEntries.join('\n');
  }

  const agentMessages =
    isGraphTab && rootId ? (s.agentMessagesByRoot[rootId] ?? EMPTY_AGENT_MESSAGES) : EMPTY_AGENT_MESSAGES;

  return {
    open: true,
    rootChat,
    projectPath,
    fileRevisionByPath: activeTab?.kind === 'file' ? s.fileRevisionByPath : EMPTY_FILE_REVISIONS,
    sideChats,
    subagents,
    agentMessages,
    tasks,
    tabs,
    activeTabId,
    activeRightTabChatId,
    activeRightTabKind,
    activeRightChatMessagesUndefined,
    focusSeq: s.sideChatFocusSeq,
    activeTabMessages: activeRightTabChatId
      ? (s.messagesByChat[activeRightTabChatId] ?? EMPTY_MESSAGES)
      : EMPTY_MESSAGES,
    activeTabCompactions: activeRightTabChatId
      ? (s.compactionsByChat[activeRightTabChatId] ?? EMPTY_COMPACTIONS)
      : EMPTY_COMPACTIONS,
    activeTabContextTokens: activeRightTabChatId
      ? (s.contextTokensByChat[activeRightTabChatId] ?? 0)
      : 0,
    activeTabQueuedMessages: activeRightTabChatId
      ? (s.queuedSteersByChat[activeRightTabChatId] ?? EMPTY_QUEUED_STEERS)
      : EMPTY_QUEUED_STEERS,
    activeTabLiveStream: activeRightTabChatId
      ? (s.liveStreamsByChat[activeRightTabChatId] ?? null)
      : null,
    loadingSubagentMessages: s.loadingSubagentMessages,
    busyIdsKey,
    graphLiveStagesKey,
    providers: s.providers,
    draft: activeRightTabChatId
      ? (s.composerDraftByChat[activeRightTabChatId] ?? EMPTY_COMPOSER_SEGMENTS)
      : EMPTY_COMPOSER_SEGMENTS,
    draftImages: activeRightTabChatId
      ? (s.composerImagesByChat[activeRightTabChatId] ?? EMPTY_COMPOSER_IMAGES)
      : EMPTY_COMPOSER_IMAGES,
  };
}

interface ConnectedRightPanelProps {
  isRemote: boolean;
  onCreateSideChat: (
    sendSegments?: ComposerSegment[],
    sendImages?: ComposerImage[],
  ) => Promise<boolean>;
  onCreateTask: (content: string) => Promise<boolean>;
  onAskBtw: (text: string) => void;
  onFocusMainChat: () => void;
  onCopy: (text: string) => void;
  onPreviewImages: (images: LightboxImage[], index: number) => void;
  onOpenSettings: () => void;
}

const ConnectedRightPanel = memo(function ConnectedRightPanel({
  isRemote,
  onCreateSideChat,
  onCreateTask,
  onAskBtw,
  onFocusMainChat,
  onCopy,
  onPreviewImages,
  onOpenSettings,
}: ConnectedRightPanelProps) {
  const {
    open,
    rootChat,
    projectPath,
    fileRevisionByPath,
    sideChats,
    subagents,
    agentMessages,
    tasks,
    tabs,
    activeTabId,
    activeRightTabChatId,
    activeRightTabKind,
    activeRightChatMessagesUndefined,
    focusSeq,
    activeTabMessages,
    activeTabCompactions,
    activeTabContextTokens,
    activeTabQueuedMessages,
    activeTabLiveStream,
    loadingSubagentMessages,
    busyIdsKey,
    graphLiveStagesKey,
    providers,
    draft,
    draftImages,
  } = useStoreSelector(selectRightPanelState, shallowEqual);

  useEffect(() => {
    if (
      open &&
      activeRightTabChatId &&
      activeRightTabKind &&
      activeRightChatMessagesUndefined
    ) {
      harnessActions.ensureRightTabLoaded(activeRightTabChatId, activeRightTabKind);
    }
  }, [
    open,
    activeTabId,
    activeRightTabKind,
    activeRightTabChatId,
    activeRightChatMessagesUndefined,
  ]);

  const graphLiveStreamsByChat = useMemo<Record<string, LiveStreamState>>(() => {
    if (!graphLiveStagesKey) return EMPTY_LIVE_STREAMS;
    const map: Record<string, LiveStreamState> = {};
    const rows = graphLiveStagesKey.split('\n');
    for (let i = 0; i < rows.length; i++) {
      const row = rows[i];
      const sep = row.indexOf('\t');
      if (sep <= 0) continue;
      const id = row.slice(0, sep);
      const rawStage = row.slice(sep + 1);
      map[id] = getStageOnlyLiveStream((rawStage || null) as StageName | null);
    }
    return map;
  }, [graphLiveStagesKey]);

  return (
    <RightPanel
      open={open}
      rootChat={rootChat}
      projectPath={projectPath}
      fileRevisionByPath={fileRevisionByPath}
      sideChats={sideChats}
      subagents={subagents}
      agentMessages={agentMessages}
      tasks={tasks}
      tabs={tabs}
      activeTabId={activeTabId}
      focusSeq={focusSeq}
      activeTabMessages={activeTabMessages}
      activeTabCompactions={activeTabCompactions}
      activeTabContextTokens={activeTabContextTokens}
      activeTabQueuedMessages={activeTabQueuedMessages}
      activeTabLiveStream={activeTabLiveStream}
      loadingSubagentMessages={loadingSubagentMessages}
      busyIdsKey={busyIdsKey}
      liveStreamsByChat={graphLiveStreamsByChat}
      providers={providers}
      draft={draft}
      draftImages={draftImages}
      onClosePanel={handleCloseRightPanel}
      onOpenLauncher={handleOpenRightPanelLauncher}
      onSelectTab={handleSelectRightPanelTab}
      onCloseTab={handleCloseRightPanelTab}
      onCreateSideChat={onCreateSideChat}
      onOpenSideChat={handleOpenSideChatTab}
      onOpenSubagentGraph={handleOpenSubagentsGraph}
      onOpenTasks={handleOpenTasksTab}
      onOpenSubagent={handleOpenSubagentTab}
      onCreateTask={onCreateTask}
      onUpdateTask={handleUpdateTaskAction}
      onDeleteTask={handleDeleteTaskAction}
      onClearCompletedTasks={handleClearCompletedTasksAction}
      onAskBtw={onAskBtw}
      onFocusMainChat={onFocusMainChat}
      onDraftChange={handleSideDraftChangeAction}
      onAddDraftImages={handleSideAddDraftImagesAction}
      onRemoveDraftImage={handleSideRemoveDraftImageAction}
      onRestoreDraftIfEmpty={handleSideRestoreDraftAction}
      onSendMessage={handleSideSendMessageAction}
      onStopChat={handleSideStopChatAction}
      onRewindChat={handleSideRewindChatAction}
      onDeleteItem={handleSideDeleteItemAction}
      onUpdateChatConfig={handleSideUpdateChatConfigAction}
      onCopy={onCopy}
      onPreviewImages={onPreviewImages}
      onOpenFile={handleOpenFile}
      onOpenBrowser={handleOpenBrowser}
      onOpenBrowserUrl={handleOpenBrowserUrl}
      onUpdateBrowserTab={handleUpdateBrowserTab}
      onOpenSettings={onOpenSettings}
      isRemote={isRemote}
    />
  );
});

// ---------------------------------------------------------------------------
// 6. Root App — layout/navigation/modal shell (0 re-renders/sec during streaming)
// ---------------------------------------------------------------------------

interface AppShellSelection {
  activeChatId: string | null;
  activeProjectId: string | null;
  effectiveProjectId: string | null;
  activeProjectName: string | null;
  activeRuleProfile: string | null;
  activeRuleOverrides: RuleOverrides | null;
  hasActiveChat: boolean;
  activeChatTitle: string;
  activeChatProviderId: string | null;
  activeChatModel: string;
  activeChatReasoning: ReasoningLevel;
  activeChatAccessMode: AccessMode;
  rightPanelOpen: boolean;
  settingsOpen: boolean;
  error: string | null;
  providers: Provider[];
  subagentsCount: number;
  runningSubagentsCount: number;
  tasksCount: number;
  completedTasksCount: number;
  activeChatTaskPhase: TaskAutopilotPhase | null;
  activeChatGenerating: boolean;
}

function areStringArraysEqual(a?: string[], b?: string[]): boolean {
  const lenA = a?.length ?? 0;
  const lenB = b?.length ?? 0;
  if (lenA !== lenB) return false;
  for (let i = 0; i < lenA; i++) {
    if (a![i] !== b![i]) return false;
  }
  return true;
}

function areRuleOverridesEqual(
  a: RuleOverrides | null,
  b: RuleOverrides | null,
): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  return (
    areStringArraysEqual(a.add, b.add) && areStringArraysEqual(a.exclude, b.exclude)
  );
}

function areAppShellSelectionsEqual(
  a: AppShellSelection,
  b: AppShellSelection,
): boolean {
  if (a === b) return true;
  return (
    a.activeChatId === b.activeChatId &&
    a.activeProjectId === b.activeProjectId &&
    a.effectiveProjectId === b.effectiveProjectId &&
    a.activeProjectName === b.activeProjectName &&
    a.activeRuleProfile === b.activeRuleProfile &&
    areRuleOverridesEqual(a.activeRuleOverrides, b.activeRuleOverrides) &&
    a.hasActiveChat === b.hasActiveChat &&
    a.activeChatTitle === b.activeChatTitle &&
    a.activeChatProviderId === b.activeChatProviderId &&
    a.activeChatModel === b.activeChatModel &&
    a.activeChatReasoning === b.activeChatReasoning &&
    a.activeChatAccessMode === b.activeChatAccessMode &&
    a.rightPanelOpen === b.rightPanelOpen &&
    a.settingsOpen === b.settingsOpen &&
    a.error === b.error &&
    a.providers === b.providers &&
    a.subagentsCount === b.subagentsCount &&
    a.runningSubagentsCount === b.runningSubagentsCount &&
    a.tasksCount === b.tasksCount &&
    a.completedTasksCount === b.completedTasksCount &&
    a.activeChatTaskPhase === b.activeChatTaskPhase &&
    a.activeChatGenerating === b.activeChatGenerating
  );
}

function selectAppShellState(s: HarnessState): AppShellSelection {
  const id = s.activeChatId;
  const activeChat = id ? (s.chats.find((c) => c.id === id) ?? null) : null;
  const effectiveProjectId = activeChat ? activeChat.project_id : s.activeProjectId;
  const activeProjectName = effectiveProjectId
    ? (s.projects.find((p) => p.id === effectiveProjectId)?.name.trim() || null)
    : null;
  const activeSubagents = id ? (s.subagentsByRoot[id] ?? EMPTY_SUBAGENTS) : EMPTY_SUBAGENTS;
  const activeTasks = id ? (s.tasksByChat[id] ?? EMPTY_TASKS) : EMPTY_TASKS;

  let runningSubagentsCount = 0;
  if (!s.rightPanelOpen && activeSubagents.length > 0) {
    for (let i = 0; i < activeSubagents.length; i++) {
      const sub = activeSubagents[i];
      if (Boolean(s.liveStreamsByChat[sub.id]) || sub.status === 'generating') {
        runningSubagentsCount += 1;
      }
    }
  }

  let completedTasksCount = 0;
  if (!s.rightPanelOpen && activeTasks.length > 0) {
    for (let i = 0; i < activeTasks.length; i++) {
      if (activeTasks[i].completed) {
        completedTasksCount += 1;
      }
    }
  }

  return {
    activeChatId: id,
    activeProjectId: s.activeProjectId,
    effectiveProjectId,
    activeProjectName,
    activeRuleProfile: activeChat ? (activeChat.rule_profile ?? null) : s.draftRuleProfile,
    activeRuleOverrides: activeChat
      ? (activeChat.rule_overrides ?? null)
      : s.draftRuleOverrides,
    hasActiveChat: activeChat !== null,
    activeChatTitle: activeChat ? activeChat.title.trim() || 'New Chat' : 'New Chat',
    activeChatProviderId: activeChat ? activeChat.provider_id : null,
    activeChatModel: activeChat ? activeChat.model : '',
    activeChatReasoning: activeChat ? activeChat.reasoning : 'off',
    activeChatAccessMode: activeChat?.access_mode ?? 'all',
    rightPanelOpen: s.rightPanelOpen,
    settingsOpen: s.settingsOpen,
    error: (id ? s.errorsByChat?.[id] : null) ?? s.error,
    providers: s.providers,
    subagentsCount: activeSubagents.length,
    runningSubagentsCount,
    tasksCount: activeTasks.length,
    completedTasksCount,
    activeChatTaskPhase: id ? (s.taskStateByChat[id]?.phase ?? null) : null,
    activeChatGenerating: Boolean(
      id && (Boolean(s.liveStreamsByChat[id]) || activeChat?.status === 'generating'),
    ),
  };
}

const BackendUpdatePill = memo(function BackendUpdatePill() {
  const systemUpdateStatus = useStoreSelector((s) => s.systemUpdateStatus);
  const backendRestarting = useStoreSelector((s) => s.backendRestarting);

  const activeCount = systemUpdateStatus?.active_generating_chats ?? 0;
  const sttRecording = Boolean(systemUpdateStatus?.stt_recording);
  const isRestarting =
    backendRestarting ||
    Boolean(systemUpdateStatus?.restarting) ||
    Boolean(systemUpdateStatus?.restart_pending && activeCount === 0 && !sttRecording);

  if (isRestarting) {
    return (
      <span className="floating-update-pill restarting" role="status" aria-live="polite">
        <Loader2 size={12} className="spin" aria-hidden="true" />
        <span className="update-pill-label-full">Restarting…</span>
        <span className="update-pill-label-short">Restart…</span>
      </span>
    );
  }

  if (systemUpdateStatus?.restart_pending) {
    const waitingLabel =
      activeCount > 0 && sttRecording
        ? `Waiting for idle (${activeCount} + mic)`
        : activeCount > 0
          ? `Waiting for idle (${activeCount})`
          : 'Waiting for mic';
    const waitingShortLabel =
      activeCount > 0 && sttRecording
        ? `Idle (${activeCount}+mic)`
        : activeCount > 0
          ? `Idle (${activeCount})`
          : 'Mic';

    return (
      <div
        className="floating-update-pill pending"
        role="group"
        aria-label="Scheduled backend restart"
      >
        <button
          type="button"
          className="floating-update-pill-main"
          onClick={() => void harnessActions.requestBackendRestart('now')}
          title="Click to restart backend immediately"
        >
          <span className="tabular-nums update-pill-label-full">{waitingLabel}</span>
          <span className="tabular-nums update-pill-label-short">{waitingShortLabel}</span>
        </button>
        <button
          type="button"
          className="floating-update-pill-cancel"
          onClick={() => void harnessActions.requestBackendRestart('cancel')}
          title="Cancel scheduled restart"
          aria-label="Cancel scheduled restart"
        >
          <X size={13} aria-hidden="true" />
        </button>
      </div>
    );
  }

  if (!systemUpdateStatus?.staged_available) {
    return null;
  }

  return (
    <button
      type="button"
      className="floating-update-pill"
      onClick={() => void harnessActions.requestBackendRestart('when_idle')}
      title="Backend Update Available"
    >
      <RefreshCw size={12} className="update-pill-icon" aria-hidden="true" />
      <span className="update-pill-label-full">Backend Update Available</span>
      <span className="update-pill-label-short">Update</span>
    </button>
  );
});

export function App() {
  const {
    activeChatId,
    activeProjectId,
    effectiveProjectId,
    activeProjectName,
    activeRuleProfile,
    activeRuleOverrides,
    hasActiveChat,
    activeChatTitle,
    activeChatProviderId,
    activeChatModel,
    activeChatReasoning,
    activeChatAccessMode,
    rightPanelOpen,
    settingsOpen,
    error,
    providers,
    subagentsCount,
    runningSubagentsCount,
    tasksCount,
    completedTasksCount,
    activeChatTaskPhase,
    activeChatGenerating,
  } = useStoreSelector(selectAppShellState, areAppShellSelectionsEqual);

  const hasBackendUpdate = useStoreSelector((s) =>
    Boolean(
      s.backendRestarting ||
        s.systemUpdateStatus?.restarting ||
        s.systemUpdateStatus?.restart_pending ||
        s.systemUpdateStatus?.staged_available,
    ),
  );

  const usageStatus = useStoreSelector((s) => s.usageStatus);
  const usageStatusReceivedAtMs = useStoreSelector((s) => s.usageStatusReceivedAtMs);
  const urgentAlertError = useStoreSelector((s) => s.urgentAlertError);
  const isUsageLocked = Boolean(usageStatus?.enabled && usageStatus.mode === 'locked');
  const isUrgentMode = Boolean(
    usageStatus?.enabled && usageStatus.mode === 'urgent' && usageStatus.urgent_session,
  );
  const urgentSession = isUrgentMode ? (usageStatus?.urgent_session ?? null) : null;
  const usageClientIdRef = useRef<string | null>(null);
  const noopVoid = useCallback(() => {}, []);
  const noopString = useCallback((_text: string) => {}, []);

  const [remoteSession, setRemoteSession] = useState<RemoteSessionInfo | null>(null);
  const [remoteSessionError, setRemoteSessionError] = useState<string | null>(null);
  const [showRemoteProjectModal, setShowRemoteProjectModal] = useState(false);
  const [searchOpen, setSearchOpen] = useState(false);
  const [sidebarCollapsed, setSidebarCollapsed] = useState<boolean>(() => {
    if (typeof window === 'undefined') return false;
    if (window.innerWidth <= 768) return true;
    try {
      return window.localStorage.getItem('harness2000.sidebarCollapsed') === '1';
    } catch {
      return false;
    }
  });
  const [focusTrigger, setFocusTrigger] = useState(0);
  const [isDraggingFiles, setIsDraggingFiles] = useState(false);
  const [lightbox, setLightbox] = useState<LightboxState | null>(null);
  const [pendingConfig, setPendingConfig] = useState<PendingDraftConfig>({
    providerId: null,
    model: '',
    reasoning: 'off',
    access_mode: 'all',
  });

  const dragDepthRef = useRef(0);
  const composerRef = useRef<ComposerHandle | null>(null);

  const isRemote = Boolean(remoteSession?.is_tunnel);

  useEffect(() => {
    setNotificationRemoteMode(isRemote);
    setupBrowserNotificationBridge((target) => {
      harnessActions.focusChatFromNotification(target);
    });
  }, [isRemote]);

  useEffect(() => {
    if (typeof document === 'undefined') return;
    const cleanTitle = activeChatTitle.trim();
    document.title = cleanTitle ? `Harness2000 — ${cleanTitle}` : 'Harness2000';
  }, [activeChatTitle]);

  const { selectedProviderId, selectedModel, selectedReasoning, selectedAccessMode } = useMemo(
    () =>
      resolveEffectiveConfig(
        hasActiveChat,
        activeChatProviderId,
        activeChatModel,
        activeChatReasoning,
        activeChatAccessMode,
        providers,
        pendingConfig,
      ),
    [
      hasActiveChat,
      activeChatProviderId,
      activeChatModel,
      activeChatReasoning,
      activeChatAccessMode,
      providers,
      pendingConfig,
    ],
  );

  const latestShellRef = useRef({
    activeChatId,
    activeProjectId,
    draftKey: activeChatId ?? '',
    selectedProviderId,
    selectedModel,
    selectedReasoning,
    selectedAccessMode,
  });
  useLayoutEffect(() => {
    latestShellRef.current = {
      activeChatId,
      activeProjectId,
      draftKey: activeChatId ?? '',
      selectedProviderId,
      selectedModel,
      selectedReasoning,
      selectedAccessMode,
    };
  });

  const closeMobileSidebar = useCallback(() => {
    if (typeof window !== 'undefined' && window.innerWidth <= 768) {
      setSidebarCollapsed(true);
    }
  }, []);

  const applyPendingUrlChatFocus = useCallback(() => {
    if (typeof window === 'undefined') return;
    const params = new URLSearchParams(window.location.search);
    const chatParam = params.get('chat')?.trim();
    const sideParam = params.get('side')?.trim();
    const urgentParam = params.get('urgent')?.trim();
    if (!chatParam && !sideParam && !urgentParam) return;
    params.delete('chat');
    params.delete('side');
    params.delete('urgent');
    const nextSearch = params.toString();
    const cleanUrl = `${window.location.pathname}${nextSearch ? `?${nextSearch}` : ''}${window.location.hash}`;
    window.history.replaceState(null, '', cleanUrl);
    if (urgentParam) {
      harnessActions.focusChatFromNotification({
        chat_id: chatParam || '',
        root_chat_id: null,
        is_side_chat: false,
        urgent_alert_id: urgentParam,
      });
      return;
    }
    if (sideParam && chatParam) {
      harnessActions.focusChatFromNotification({
        chat_id: sideParam,
        root_chat_id: chatParam,
        is_side_chat: true,
      });
    } else if (chatParam) {
      harnessActions.focusChatFromNotification({
        chat_id: chatParam,
        root_chat_id: null,
        is_side_chat: false,
      });
    }
  }, []);

  const handleRetryRemoteSession = useCallback(() => {
    setRemoteSessionError(null);
    void getRemoteSession()
      .then((session) => {
        setRemoteSession(session);
        if (!session.is_tunnel || session.authenticated) {
          void harnessActions.init().then(applyPendingUrlChatFocus);
        }
      })
      .catch((err: unknown) => {
        setRemoteSessionError(
          err instanceof Error ? err.message : 'Failed to connect to server.',
        );
      });
  }, [applyPendingUrlChatFocus]);

  const handleRemoteUnlocked = useCallback(() => {
    setRemoteSession({
      is_tunnel: true,
      authenticated: true,
      retry_after_secs: 0,
    });
    void harnessActions.init().then(applyPendingUrlChatFocus);
  }, [applyPendingUrlChatFocus]);

  useEffect(() => {
    let cancelled = false;
    void getRemoteSession()
      .then((session) => {
        if (cancelled) return;
        setRemoteSessionError(null);
        setRemoteSession(session);
        if (!session.is_tunnel || session.authenticated) {
          void harnessActions.init().then(() => {
            if (!cancelled) applyPendingUrlChatFocus();
          });
        }
      })
      .catch((err: unknown) => {
        if (cancelled) return;
        setRemoteSessionError(
          err instanceof Error ? err.message : 'Failed to connect to server.',
        );
      });
    return () => {
      cancelled = true;
    };
  }, [applyPendingUrlChatFocus]);

  useEffect(() => {
    const handleUnauthorized = () => {
      harnessActions.stopGlobalEvents();
      harnessActions.setSettingsOpen(false);
      setShowRemoteProjectModal(false);
      setRemoteSession({
        is_tunnel: true,
        authenticated: false,
        retry_after_secs: 0,
      });
    };
    window.addEventListener(REMOTE_UNAUTHORIZED_EVENT, handleUnauthorized);
    return () => window.removeEventListener(REMOTE_UNAUTHORIZED_EVENT, handleUnauthorized);
  }, []);

  useEffect(() => {
    const handleUsageLocked = (ev: Event) => {
      const detail = (ev as CustomEvent).detail;
      if (detail && typeof detail === 'object') {
        harnessActions.applyUsageStatus(detail);
      } else {
        void harnessActions.loadUsageStatus();
      }
    };
    window.addEventListener(USAGE_LOCKED_EVENT, handleUsageLocked);
    return () => window.removeEventListener(USAGE_LOCKED_EVENT, handleUsageLocked);
  }, []);

  const isSessionReady = Boolean(
    remoteSession && (!remoteSession.is_tunnel || remoteSession.authenticated),
  );
  const isUsageGuardEnabled = Boolean(usageStatus?.enabled);

  useEffect(() => {
    if (!isSessionReady || !isUsageGuardEnabled || typeof document === 'undefined') return;
    if (!usageClientIdRef.current) {
      usageClientIdRef.current = `tab-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
    }
    const clientId = usageClientIdRef.current;

    const sendNow = (visible: boolean) => {
      void harnessActions.sendUsageHeartbeat(clientId, visible);
    };

    sendNow(document.visibilityState === 'visible');

    const intervalId = window.setInterval(() => {
      if (document.visibilityState === 'visible') {
        sendNow(true);
      }
    }, 5000);

    const handleVisibilityChange = () => {
      if (document.visibilityState === 'visible') {
        sendNow(true);
      } else {
        api.sendUsageHeartbeatBeacon(clientId, false);
      }
    };

    const handlePageHide = () => {
      api.sendUsageHeartbeatBeacon(clientId, false);
    };

    document.addEventListener('visibilitychange', handleVisibilityChange);
    window.addEventListener('pagehide', handlePageHide);
    window.addEventListener('beforeunload', handlePageHide);

    return () => {
      window.clearInterval(intervalId);
      document.removeEventListener('visibilitychange', handleVisibilityChange);
      window.removeEventListener('pagehide', handlePageHide);
      window.removeEventListener('beforeunload', handlePageHide);
      api.sendUsageHeartbeatBeacon(clientId, false);
    };
  }, [isSessionReady, isUsageGuardEnabled]);

  const handleDismissUrgent = useCallback(() => {
    void harnessActions.dismissUrgentSession();
  }, []);

  const handleQuoteText = useCallback((text: string) => {
    composerRef.current?.insertQuote(text);
  }, []);

  const handleFocusMainChat = useCallback(() => {
    setFocusTrigger((n) => n + 1);
  }, []);

  const handleAskBtwSelection = useCallback((text: string) => {
    const {
      activeChatId: cid,
      activeProjectId: pid,
      selectedProviderId: provId,
      selectedModel: model,
      selectedReasoning: reasoning,
    } = latestShellRef.current;
    const initialDraft: ComposerSegment[] = [
      { type: 'quote', id: createQuoteId(), text },
      { type: 'text', text: ' ' },
    ];
    void harnessActions.createAndOpenSideChat({
      sourceChatId: cid,
      initialDraft,
      config: {
        provider_id: provId,
        model,
        reasoning,
        project_id: pid,
      },
    });
  }, []);

  const handleCreateSideChat = useCallback(
    async (sendSegs?: ComposerSegment[], sendImgs?: ComposerImage[]) => {
      const {
        activeChatId: cid,
        activeProjectId: pid,
        selectedProviderId: provId,
        selectedModel: model,
        selectedReasoning: reasoning,
        selectedAccessMode: accessMode,
      } = latestShellRef.current;
      const created = await harnessActions.createAndOpenSideChat({
        sourceChatId: cid,
        sendSegments: sendSegs,
        sendImages: sendImgs,
        config: {
          provider_id: provId,
          model,
          reasoning,
          access_mode: accessMode,
          project_id: pid,
        },
      });
      return created !== null;
    },
    [],
  );

  const handleCreateTask = useCallback(async (content: string) => {
    const trimmed = content.trim();
    if (!trimmed) return false;
    const {
      activeChatId: cid,
      activeProjectId: pid,
      selectedProviderId: provId,
      selectedModel: model,
      selectedReasoning: reasoning,
      selectedAccessMode: accessMode,
    } = latestShellRef.current;

    let targetChatId = cid;
    if (!targetChatId) {
      const created = await harnessActions.createNewChat({
        provider_id: provId,
        model,
        reasoning,
        access_mode: accessMode,
        project_id: pid,
      });
      if (!created) return false;
      targetChatId = created.id;
    }

    const createdTask = await harnessActions.createTaskInChat(targetChatId, trimmed);
    return createdTask !== null;
  }, []);

  const handleAddFiles = useCallback((files: File[], totalDroppedCount?: number) => {
    const { activeChatId: cid, draftKey: targetDraftKey } = latestShellRef.current;
    if (files.length === 0) {
      if ((totalDroppedCount ?? 0) > 0) {
        if (cid) {
          harnessActions.setChatError(cid, UNSUPPORTED_ATTACHMENT_ERROR);
        } else {
          harnessActions.setError(UNSUPPORTED_ATTACHMENT_ERROR);
        }
      }
      return;
    }

    void readAttachmentFilesToComposerImages(files)
      .then((converted) => {
        harnessActions.addComposerImages(targetDraftKey, converted);
      })
      .catch((err: unknown) => {
        const msg = err instanceof Error ? err.message : 'Failed to read attached file';
        if (cid) {
          harnessActions.setChatError(cid, msg);
        } else {
          harnessActions.setError(msg);
        }
      });
  }, []);

  const handleDismissErrorAction = useCallback(() => {
    const cid = latestShellRef.current.activeChatId;
    harnessActions.clearChatError(cid);
    harnessActions.clearError();
  }, []);

  useEffect(() => {
    const handleWindowPaste = (event: ClipboardEvent) => {
      if (event.defaultPrevented || settingsOpen || lightbox !== null) {
        return;
      }
      const target = event.target;
      if (
        target instanceof HTMLElement &&
        (target.tagName === 'TEXTAREA' ||
          target.tagName === 'INPUT' ||
          target.isContentEditable)
      ) {
        return;
      }

      const { files, totalFileCount } = extractAttachmentFilesFromDataTransfer(
        event.clipboardData,
      );
      if (files.length === 0) {
        if (totalFileCount > 0) {
          event.preventDefault();
          handleAddFiles(files, totalFileCount);
        }
        return;
      }

      event.preventDefault();
      handleAddFiles(files, totalFileCount);
      setFocusTrigger((n) => n + 1);
    };

    window.addEventListener('paste', handleWindowPaste);
    return () => window.removeEventListener('paste', handleWindowPaste);
  }, [settingsOpen, lightbox, handleAddFiles]);

  useEffect(() => {
    const handleGlobalKeyDown = (event: KeyboardEvent) => {
      if ((event.ctrlKey || event.metaKey) && !event.altKey && event.code === 'KeyK') {
        if (isUrgentMode || isUsageLocked || settingsOpen || showRemoteProjectModal || lightbox) {
          return;
        }
        event.preventDefault();
        setSearchOpen((prev) => !prev);
      }
    };

    window.addEventListener('keydown', handleGlobalKeyDown);
    return () => window.removeEventListener('keydown', handleGlobalKeyDown);
  }, [isUrgentMode, isUsageLocked, settingsOpen, showRemoteProjectModal, lightbox]);

  const handleOpenSearch = useCallback(() => {
    setSearchOpen(true);
  }, []);

  const handleCloseSearch = useCallback(() => {
    setSearchOpen(false);
  }, []);

  const handleSelectSearchResult = useCallback(
    (item: ChatSearchResult) => {
      closeMobileSidebar();
      if (item.is_side_chat && item.root_chat_id) {
        void harnessActions.openRightPanelChatTab(item.id, 'side_chat', {
          explicitRootId: item.root_chat_id,
        });
        if (item.root_chat_id !== latestShellRef.current.activeChatId) {
          void harnessActions.selectChat(item.root_chat_id);
        }
      } else {
        void harnessActions.selectChat(item.id);
      }
    },
    [closeMobileSidebar],
  );

  const handleCopy = useCallback((text: string) => {
    if (!navigator.clipboard) return;
    void navigator.clipboard.writeText(text).catch(() => {
      // Ignore clipboard write permission errors in non-secure contexts
    });
  }, []);

  const handleNewChat = useCallback(
    (projectId?: string | null) => {
      closeMobileSidebar();
      const {
        activeProjectId: pid,
        selectedProviderId: provId,
        selectedModel: model,
        selectedReasoning: reasoning,
      } = latestShellRef.current;
      const targetProjectId = projectId !== undefined ? projectId : pid;
      setPendingConfig({
        providerId: provId,
        model,
        reasoning,
        access_mode: 'all',
      });
      harnessActions.newChat(targetProjectId);
      setFocusTrigger((n) => n + 1);
    },
    [closeMobileSidebar],
  );

  const handleRewind = useCallback((seq: number, toolCallId?: string) => {
    const cid = latestShellRef.current.activeChatId;
    if (!cid) return;
    void harnessActions.rewindToMessage(cid, seq, toolCallId).then((ok) => {
      if (ok && latestShellRef.current.activeChatId === cid) {
        setFocusTrigger((n) => n + 1);
      }
    });
  }, []);

  const handleToggleSidebar = useCallback(() => {
    setSidebarCollapsed((c) => {
      const next = !c;
      if (typeof window !== 'undefined' && window.innerWidth > 768) {
        try {
          window.localStorage.setItem('harness2000.sidebarCollapsed', next ? '1' : '0');
        } catch {
          // Ignore storage errors
        }
      }
      return next;
    });
  }, []);

  const handleShowSidebar = useCallback(() => {
    setSidebarCollapsed(false);
    if (typeof window !== 'undefined' && window.innerWidth > 768) {
      try {
        window.localStorage.setItem('harness2000.sidebarCollapsed', '0');
      } catch {
        // Ignore storage errors
      }
    }
  }, []);

  const handleSelectChat = useCallback(
    (id: string) => {
      closeMobileSidebar();
      void harnessActions.selectChat(id);
    },
    [closeMobileSidebar],
  );

  const handleSelectSideChat = useCallback(
    (rootChatId: string, sideChatId: string) => {
      closeMobileSidebar();
      void harnessActions.openRightPanelChatTab(sideChatId, 'side_chat', {
        explicitRootId: rootChatId,
      });
      if (rootChatId !== latestShellRef.current.activeChatId) {
        void harnessActions.selectChat(rootChatId);
      }
    },
    [closeMobileSidebar],
  );

  const handlePickProjectFolder = useCallback(async () => {
    if (isRemote) {
      closeMobileSidebar();
      setShowRemoteProjectModal(true);
      return;
    }
    await harnessActions.pickAndCreateProject();
  }, [closeMobileSidebar, isRemote]);

  const handleCloseRemoteProjectModal = useCallback(() => {
    setShowRemoteProjectModal(false);
  }, []);

  const handleOpenSettings = useCallback(() => {
    closeMobileSidebar();
    harnessActions.setSettingsOpen(true);
  }, [closeMobileSidebar]);

  const handleLockRemote = useCallback(() => {
    harnessActions.stopGlobalEvents();
    harnessActions.setSettingsOpen(false);
    setShowRemoteProjectModal(false);
    setRemoteSession({
      is_tunnel: true,
      authenticated: false,
      retry_after_secs: 0,
    });
  }, []);

  const handlePreviewHistoryImages = useCallback(
    (images: LightboxImage[], index: number) => {
      if (images.length === 0) return;
      setLightbox({ images, index });
    },
    [],
  );

  const handleCloseLightbox = useCallback(() => {
    setLightbox(null);
  }, []);

  const handleShellDragOver = useCallback((event: React.DragEvent<HTMLDivElement>) => {
    if (dataTransferHasFiles(event.dataTransfer)) {
      event.preventDefault();
    }
  }, []);

  const handleShellDrop = useCallback((event: React.DragEvent<HTMLDivElement>) => {
    if (dataTransferHasFiles(event.dataTransfer)) {
      event.preventDefault();
      dragDepthRef.current = 0;
      setIsDraggingFiles(false);
    }
  }, []);

  const handleMainDragEnter = useCallback((event: React.DragEvent<HTMLElement>) => {
    if (!dataTransferHasFiles(event.dataTransfer)) return;
    event.preventDefault();
    dragDepthRef.current += 1;
    setIsDraggingFiles(true);
  }, []);

  const handleMainDragOver = useCallback((event: React.DragEvent<HTMLElement>) => {
    if (!dataTransferHasFiles(event.dataTransfer)) return;
    event.preventDefault();
    event.dataTransfer.dropEffect = 'copy';
    setIsDraggingFiles((prev) => (prev ? prev : true));
  }, []);

  const handleMainDragLeave = useCallback((event: React.DragEvent<HTMLElement>) => {
    if (!dataTransferHasFiles(event.dataTransfer)) return;
    event.preventDefault();
    dragDepthRef.current = Math.max(0, dragDepthRef.current - 1);
    if (dragDepthRef.current === 0) {
      setIsDraggingFiles(false);
    }
  }, []);

  const handleMainDrop = useCallback(
    (event: React.DragEvent<HTMLElement>) => {
      if (!dataTransferHasFiles(event.dataTransfer)) return;
      event.preventDefault();
      dragDepthRef.current = 0;
      setIsDraggingFiles(false);
      const { files, totalFileCount } = extractAttachmentFilesFromDataTransfer(
        event.dataTransfer,
      );
      handleAddFiles(files, totalFileCount);
      setFocusTrigger((n) => n + 1);
    },
    [handleAddFiles],
  );

  if (remoteSession === null) {
    return (
      <div className="pin-lock-screen" role="status" aria-live="polite">
        {remoteSessionError ? (
          <div className="pin-lock-card">
            <h1 className="pin-lock-title">Connection Error</h1>
            <p className="pin-lock-subtitle">{remoteSessionError}</p>
            <button
              type="button"
              className="btn btn-primary pin-lock-submit"
              onClick={handleRetryRemoteSession}
            >
              Retry
            </button>
          </div>
        ) : (
          <Loader2
            size={28}
            className="spin"
            style={{ color: '#7aa2f7' }}
            aria-label="Loading"
          />
        )}
      </div>
    );
  }

  if (remoteSession.is_tunnel && !remoteSession.authenticated) {
    return (
      <PinLockScreen
        initialRetryAfterSecs={remoteSession.retry_after_secs}
        onUnlocked={handleRemoteUnlocked}
      />
    );
  }

  if (isUsageLocked && usageStatus) {
    return (
      <UsageLockScreen
        status={usageStatus}
        receivedAtMs={usageStatusReceivedAtMs}
        urgentError={urgentAlertError}
      />
    );
  }

  return (
    <div
      className={`app-shell${isUrgentMode ? ' urgent-mode-shell' : ''}`}
      onDragOver={handleShellDragOver}
      onDrop={handleShellDrop}
    >
      {!isUrgentMode && (
        <ConnectedSidebar
          collapsed={sidebarCollapsed}
          isRemote={isRemote}
          onToggleCollapse={handleToggleSidebar}
          onOpenSearch={handleOpenSearch}
          onNewChat={handleNewChat}
          onSelectChat={handleSelectChat}
          onSelectSideChat={handleSelectSideChat}
          onPickProjectFolder={handlePickProjectFolder}
          onOpenSettings={handleOpenSettings}
          onSelectChatAfterMobile={closeMobileSidebar}
        />
      )}

      <main
        className="main-area"
        onDragEnter={handleMainDragEnter}
        onDragOver={handleMainDragOver}
        onDragLeave={handleMainDragLeave}
        onDrop={handleMainDrop}
      >
        {isDraggingFiles && (
          <div className="drop-overlay" aria-hidden="true">
            <div className="drop-overlay-card">
              <FileUp size={24} aria-hidden="true" />
              <span>Drop files to attach</span>
            </div>
          </div>
        )}

        <header
          className={`chat-header${!isUrgentMode && sidebarCollapsed ? ' has-sidebar-toggle' : ''}${isUrgentMode ? ' urgent-header' : ''}`}
        >
          {!isUrgentMode && sidebarCollapsed && (
            <button
              type="button"
              className="floating-sidebar-toggle"
              onClick={handleShowSidebar}
              title="Show sidebar"
              aria-label="Show sidebar"
            >
              <PanelLeft size={16} aria-hidden="true" />
            </button>
          )}
          <div className="chat-header-left">
            <div className="chat-header-breadcrumb">
              {isUrgentMode ? (
                <>
                  <BellRing size={14} className="urgent-header-icon" aria-hidden="true" />
                  <span
                    className="chat-header-title"
                    title={urgentSession?.chat_title || activeChatTitle}
                  >
                    {urgentSession?.chat_title || activeChatTitle}
                  </span>
                </>
              ) : (
                <>
                  {activeProjectName && (
                    <>
                      <span className="chat-header-project" title={activeProjectName}>
                        {activeProjectName}
                      </span>
                      <span className="chat-header-sep" aria-hidden="true">
                        /
                      </span>
                    </>
                  )}
                  <span className="chat-header-title" title={activeChatTitle}>
                    {activeChatTitle}
                  </span>
                </>
              )}
            </div>
          </div>

          <div className="floating-right-controls">
            {usageStatus && (
              <UsageTimerPill
                status={usageStatus}
                receivedAtMs={usageStatusReceivedAtMs}
                onDismissUrgent={isUrgentMode ? handleDismissUrgent : undefined}
              />
            )}
            {!isUrgentMode && (
              <RuleProfilePopover
                chatId={activeChatId}
                projectId={effectiveProjectId}
                ruleProfile={activeRuleProfile}
                ruleOverrides={activeRuleOverrides}
              />
            )}
            {!isUrgentMode && hasBackendUpdate && <BackendUpdatePill />}
            {!isUrgentMode && !rightPanelOpen && tasksCount > 0 && (() => {
              const allDone = completedTasksCount === tasksCount;
              const phase: TaskAutopilotPhase =
                activeChatTaskPhase === 'ready' && activeChatGenerating
                  ? allDone
                    ? 'verifying'
                    : 'working'
                  : (activeChatTaskPhase ??
                    (allDone
                      ? activeChatGenerating
                        ? 'verifying'
                        : 'verified'
                      : activeChatGenerating
                        ? 'working'
                        : 'ready'));

              let pillToneClass = '';
              let pillIcon = <ListChecks size={13} aria-hidden="true" />;
              let pillLabel = `${completedTasksCount}/${tasksCount}`;

              switch (phase) {
                case 'verifying':
                  pillToneClass = ' tone-blue';
                  pillIcon = <Loader2 size={13} className="spin" aria-hidden="true" />;
                  pillLabel = 'Verifying';
                  break;
                case 'working':
                  pillToneClass = ' tone-blue';
                  pillIcon = <Loader2 size={13} className="spin" aria-hidden="true" />;
                  break;
                case 'retrying':
                  pillToneClass = ' tone-amber';
                  pillIcon = <RefreshCw size={13} className="spin-slow" aria-hidden="true" />;
                  pillLabel = 'Retrying';
                  break;
                case 'waiting':
                  pillToneClass = ' tone-amber';
                  pillIcon = <Clock size={13} aria-hidden="true" />;
                  pillLabel = 'Waiting';
                  break;
                case 'reopened':
                  pillToneClass = ' tone-amber';
                  pillIcon = activeChatGenerating ? (
                    <Loader2 size={13} className="spin" aria-hidden="true" />
                  ) : (
                    <AlertCircle size={13} aria-hidden="true" />
                  );
                  break;
                case 'paused':
                  pillToneClass = ' tone-red';
                  pillIcon = <AlertCircle size={13} aria-hidden="true" />;
                  pillLabel = 'Paused';
                  break;
                case 'stopped':
                  pillIcon = <Square size={11} aria-hidden="true" />;
                  break;
                case 'verified':
                  pillToneClass = ' tone-green';
                  pillIcon = <Check size={13} aria-hidden="true" />;
                  break;
                case 'ready':
                default:
                  break;
              }

              return (
                <button
                  type="button"
                  className={`floating-subagents-pill${pillToneClass}`}
                  onClick={handleOpenTasksTab}
                  title="Open Tasks"
                >
                  {pillIcon}
                  <span className="tabular-nums">{pillLabel}</span>
                </button>
              );
            })()}
            {!rightPanelOpen && subagentsCount > 0 && (
              <button
                type="button"
                className={`floating-subagents-pill${runningSubagentsCount > 0 ? ' busy' : ''}`}
                onClick={handleOpenSubagentsGraph}
                title="Open Subagent Graph"
              >
                {runningSubagentsCount > 0 ? (
                  <Loader2 size={13} className="spin" />
                ) : (
                  <GitFork size={13} />
                )}
                <span className="tabular-nums">
                  {runningSubagentsCount > 0
                    ? `${runningSubagentsCount}/${subagentsCount}`
                    : subagentsCount}
                </span>
              </button>
            )}
            {!isUrgentMode && !rightPanelOpen && (
              <button
                type="button"
                className="floating-right-toggle"
                onClick={handleToggleRightPanel}
                title="Open side panel"
                aria-label="Open side panel"
              >
                <PanelRight size={16} aria-hidden="true" />
              </button>
            )}
          </div>
        </header>

        {isUrgentMode && urgentSession && (
          <div className="urgent-reason-banner" role="status">
            <span className="urgent-reason-label">Urgent alert</span>
            <span className="urgent-reason-text">{urgentSession.reason}</span>
          </div>
        )}

        {error !== null && (
          <div className="error-banner" role="alert">
            <span className="error-banner-text">{error}</span>
            <button
              type="button"
              className="error-banner-close"
              onClick={handleDismissErrorAction}
              aria-label="Dismiss error"
              title="Dismiss"
            >
              <X size={15} aria-hidden="true" />
            </button>
          </div>
        )}

        <MainChatPane
          onCopy={handleCopy}
          onRewind={handleRewind}
          onQuoteText={handleQuoteText}
          onAskBtw={isUrgentMode ? noopString : handleAskBtwSelection}
          onPreviewImages={handlePreviewHistoryImages}
          onOpenSettings={isUrgentMode ? noopVoid : handleOpenSettings}
        />

        {!isUrgentMode && <ConnectedTerminalBar />}

        <ConnectedLiveChangedFilesBar />

        <MainComposerPane
          composerRef={composerRef}
          isDraggingFiles={isDraggingFiles}
          focusTrigger={focusTrigger}
          isRemote={isRemote}
          pendingConfig={pendingConfig}
          onUpdatePendingConfig={setPendingConfig}
          onAddImages={handleAddFiles}
          onPreviewImages={handlePreviewHistoryImages}
          onOpenSettings={isUrgentMode ? noopVoid : handleOpenSettings}
        />
      </main>

      {!isUrgentMode && (
        <ConnectedRightPanel
          isRemote={isRemote}
          onCreateSideChat={handleCreateSideChat}
          onCreateTask={handleCreateTask}
          onAskBtw={handleAskBtwSelection}
          onFocusMainChat={handleFocusMainChat}
          onCopy={handleCopy}
          onPreviewImages={handlePreviewHistoryImages}
          onOpenSettings={handleOpenSettings}
        />
      )}

      {!isUrgentMode && settingsOpen && (
        <SettingsModal
          providers={providers}
          onClose={handleCloseSettingsAction}
          onProvidersChanged={handleProvidersChangedAction}
          isRemote={isRemote}
          onLockRemote={handleLockRemote}
        />
      )}

      {!isUrgentMode && showRemoteProjectModal && (
        <RemoteProjectModal
          onClose={handleCloseRemoteProjectModal}
          onSubmitPath={handleSubmitRemoteProjectPath}
        />
      )}

      {lightbox && (
        <ImageLightbox
          key={`${lightbox.index}:${lightbox.images.length}`}
          images={lightbox.images}
          initialIndex={lightbox.index}
          onClose={handleCloseLightbox}
        />
      )}

      {!isUrgentMode && (
        <SearchModal
          open={searchOpen}
          onClose={handleCloseSearch}
          onSelectResult={handleSelectSearchResult}
        />
      )}
    </div>
  );
}

export default App;
