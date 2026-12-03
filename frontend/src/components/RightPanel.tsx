import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
  AlertCircle,
  Bot,
  CheckCircle2,
  ChevronRight,
  Clock,
  FileUp,
  GitFork,
  Globe,
  ListChecks,
  Loader2,
  MessageSquare,
  MessageSquarePlus,
  PanelRightClose,
  Plus,
  RefreshCw,
  Search,
  Square,
  Trash2,
  X,
} from 'lucide-react';
import type {
  AccessMode,
  AgentMessage,
  ChatSummary,
  ChatTask,
  Compaction,
  ComposerImage,
  ComposerSegment,
  LightboxImage,
  LiveStreamState,
  Message,
  OpenFileRequest,
  PrompterModelConfig,
  Provider,
  QueuedSteerMessage,
  ReasoningLevel,
  RightPanelTab,
} from '../types';
import {
  dataTransferHasFiles,
  extractAttachmentFilesFromDataTransfer,
  isLightboxMediaMime,
  readAttachmentFilesToComposerImages,
  UNSUPPORTED_ATTACHMENT_ERROR,
} from '../utils/images';
import {
  extractBtwCommandSegments,
  extractCompactCommandSegments,
  hasSendableDraftContent,
  segmentsToClipboardText,
} from '../utils/segments';
import {
  extractNewPrompterImages,
  resolveEffectivePrompterConfig,
} from '../utils/prompter';
import { harnessActions, useStoreSelector } from '../state/store';
import { Composer, type ComposerHandle } from './Composer';
import { PrompterPanel } from './PrompterPanel';
import { MessageList } from './MessageList';
import { SubagentGraph } from './SubagentGraph';
import { ConfirmModal } from './ConfirmModal';
import { TasksPanelView } from './TasksPanelView';
import { ChangedFilesCard } from './ChangedFilesCard';
import { FileTypeIcon } from './FileTypeIcon';
import { FileViewerTab } from './FileViewerTab';
import { BrowserTab } from './BrowserTab';
import { formatBrowserTabLabel } from '../utils/browserUrls';
import {
  computeHtmlAssetRevision,
  isHtmlFilePath,
  normalizeFilePathKey,
  splitFilePath,
} from '../utils/filePaths';
import { deriveTasksPhaseMeta } from '../utils/tasks';

export interface RightPanelProps {
  open: boolean;
  rootChat: ChatSummary | null;
  projectPath?: string | null;
  fileRevisionByPath: Record<string, number>;
  sideChats: ChatSummary[];
  subagents: ChatSummary[];
  agentMessages: AgentMessage[];
  tasks: ChatTask[];
  tabs: RightPanelTab[];
  activeTabId: string | null;
  focusSeq: number;
  activeTabMessages: Message[];
  activeTabCompactions?: Compaction[];
  activeTabContextTokens?: number;
  activeTabQueuedMessages?: QueuedSteerMessage[];
  activeTabLiveStream: LiveStreamState | null;
  loadingSubagentMessages: boolean;
  busyIdsKey: string;
  liveStreamsByChat: Record<string, LiveStreamState>;
  providers: Provider[];
  draft: ComposerSegment[];
  draftImages: ComposerImage[];
  onClosePanel: () => void;
  onOpenLauncher: () => void;
  onSelectTab: (tabId: string) => void;
  onCloseTab: (tabId: string) => void;
  onCreateSideChat: (
    sendSegments?: ComposerSegment[],
    sendImages?: ComposerImage[],
  ) => Promise<boolean>;
  onOpenSideChat: (sideChatId: string) => void;
  onOpenSubagentGraph: () => void;
  onOpenTasks: () => void;
  onOpenSubagent: (subagentId: string) => void;
  onCreateTask: (content: string) => Promise<boolean>;
  onUpdateTask: (
    chatId: string,
    taskId: string,
    patch: { content?: string; completed?: boolean; status?: 'pending' | 'in_progress' | 'completed' },
  ) => void;
  onDeleteTask: (chatId: string, taskId: string) => void;
  onClearCompletedTasks: (chatId: string) => void;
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
  onRewindChat: (chatId: string, seq: number, toolCallId?: string) => Promise<boolean>;
  onDeleteItem: (chatId: string) => void;
  onUpdateChatConfig: (
    chatId: string,
    patch: {
      title?: string;
      provider_id?: string | null;
      model?: string;
      reasoning?: ReasoningLevel;
      access_mode?: AccessMode;
    },
  ) => void;
  onCopy: (text: string) => void;
  onPreviewImages: (images: LightboxImage[], index: number) => void;
  onOpenFile: (req: OpenFileRequest) => void;
  onOpenBrowser: () => void;
  onOpenBrowserUrl: (url: string) => void;
  onUpdateBrowserTab: (tabId: string, patch: { url?: string; viewport?: 'desktop' | 'mobile' }) => void;
  onOpenSettings: () => void;
  isRemote?: boolean;
}

const MIN_PANEL_WIDTH = 280;
const DEFAULT_PANEL_WIDTH = 430;
const WIDTH_STORAGE_KEY = 'harness2000.rightPanelWidth';
const TAB_WHEEL_LINE_PX = 16;
const TAB_WHEEL_DAMPING_RATE = 18;
const TAB_WHEEL_SNAP_EPSILON_PX = 0.5;
const EMPTY_COMPACTIONS: Compaction[] = [];
const EMPTY_STRING_SET = new Set<string>();

function readSavedWidth(): number {
  try {
    const raw = Number(window.localStorage.getItem(WIDTH_STORAGE_KEY));
    if (Number.isFinite(raw) && raw >= MIN_PANEL_WIDTH) {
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
  rootChat,
  projectPath,
  fileRevisionByPath,
  sideChats,
  subagents,
  agentMessages,
  tasks,
  tabs,
  activeTabId,
  focusSeq,
  activeTabMessages,
  activeTabCompactions = EMPTY_COMPACTIONS,
  activeTabContextTokens,
  activeTabQueuedMessages,
  activeTabLiveStream,
  loadingSubagentMessages,
  busyIdsKey,
  liveStreamsByChat,
  providers,
  draft,
  draftImages,
  onClosePanel,
  onOpenLauncher,
  onSelectTab,
  onCloseTab,
  onCreateSideChat,
  onOpenSideChat,
  onOpenSubagentGraph,
  onOpenTasks,
  onOpenSubagent,
  onCreateTask,
  onUpdateTask,
  onDeleteTask,
  onClearCompletedTasks,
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
  onOpenFile,
  onOpenBrowser,
  onOpenBrowserUrl,
  onUpdateBrowserTab,
  onOpenSettings,
  isRemote = false,
}: RightPanelProps) {
  const [customWidth, setCustomWidth] = useState<number>(readSavedWidth);
  const [viewportWidth, setViewportWidth] = useState<number>(() =>
    typeof window !== 'undefined' ? window.innerWidth : 1280,
  );
  const [searchQuery, setSearchQuery] = useState('');
  const [focusTrigger, setFocusTrigger] = useState(0);
  const [pendingDelete, setPendingDelete] = useState<{
    kind: 'side_chat' | 'subagent';
    id: string;
    name: string;
  } | null>(null);
  const sideComposerRef = useRef<ComposerHandle | null>(null);
  const [tabsBarEl, setTabsBarEl] = useState<HTMLDivElement | null>(null);
  const resizingRef = useRef<{
    startX: number;
    startWidth: number;
  } | null>(null);

  const activeTab = useMemo(
    () => (activeTabId ? (tabs.find((t) => t.id === activeTabId) ?? null) : null),
    [tabs, activeTabId],
  );

  useEffect(() => {
    if (!tabsBarEl) return;

    let rafId: number | null = null;
    let virtualLeft = tabsBarEl.scrollLeft;
    let targetLeft = virtualLeft;
    let lastFrameAt = 0;

    const stopAnimation = () => {
      if (rafId !== null) {
        cancelAnimationFrame(rafId);
        rafId = null;
      }
    };

    const step = (now: number) => {
      const dt =
        lastFrameAt > 0 ? Math.min(0.05, Math.max(0.001, (now - lastFrameAt) / 1000)) : 1 / 60;
      lastFrameAt = now;

      const maxScroll = Math.max(0, tabsBarEl.scrollWidth - tabsBarEl.clientWidth);
      targetLeft = Math.max(0, Math.min(maxScroll, targetLeft));

      const diff = targetLeft - virtualLeft;
      if (Math.abs(diff) <= TAB_WHEEL_SNAP_EPSILON_PX) {
        virtualLeft = targetLeft;
        tabsBarEl.scrollLeft = targetLeft;
        rafId = null;
        return;
      }

      const factor = 1 - Math.exp(-TAB_WHEEL_DAMPING_RATE * dt);
      virtualLeft += diff * factor;
      tabsBarEl.scrollLeft = virtualLeft;
      rafId = requestAnimationFrame(step);
    };

    const handleWheel = (e: WheelEvent) => {
      const maxScroll = tabsBarEl.scrollWidth - tabsBarEl.clientWidth;
      if (maxScroll <= 0) return;

      if (Math.abs(e.deltaX) > Math.abs(e.deltaY)) {
        stopAnimation();
        return;
      }

      if (e.deltaY === 0) return;
      e.preventDefault();

      let deltaPx = e.deltaY;
      if (e.deltaMode === WheelEvent.DOM_DELTA_LINE) {
        deltaPx *= TAB_WHEEL_LINE_PX;
      } else if (e.deltaMode === WheelEvent.DOM_DELTA_PAGE) {
        deltaPx *= tabsBarEl.clientWidth;
      }

      if (rafId === null) {
        virtualLeft = tabsBarEl.scrollLeft;
        targetLeft = virtualLeft;
        lastFrameAt = 0;
      }
      targetLeft = Math.max(0, Math.min(maxScroll, targetLeft + deltaPx));

      if (rafId === null) {
        rafId = requestAnimationFrame(step);
      }
    };

    tabsBarEl.addEventListener('wheel', handleWheel, { passive: false });
    tabsBarEl.addEventListener('pointerdown', stopAnimation, { passive: true });
    tabsBarEl.addEventListener('touchstart', stopAnimation, { passive: true });

    return () => {
      stopAnimation();
      tabsBarEl.removeEventListener('wheel', handleWheel);
      tabsBarEl.removeEventListener('pointerdown', stopAnimation);
      tabsBarEl.removeEventListener('touchstart', stopAnimation);
    };
  }, [tabsBarEl]);

  const activeTabIdForScroll = activeTab?.id ?? null;
  useEffect(() => {
    if (!tabsBarEl || !activeTabIdForScroll) return;
    const activeNode = tabsBarEl.querySelector<HTMLElement>('.right-panel-tab.active');
    if (!activeNode) return;
    const barRect = tabsBarEl.getBoundingClientRect();
    const tabRect = activeNode.getBoundingClientRect();
    if (tabRect.left < barRect.left) {
      tabsBarEl.scrollTo({
        left: Math.max(0, tabsBarEl.scrollLeft - (barRect.left - tabRect.left)),
        behavior: 'smooth',
      });
    } else if (tabRect.right > barRect.right) {
      tabsBarEl.scrollTo({
        left: tabsBarEl.scrollLeft + (tabRect.right - barRect.right),
        behavior: 'smooth',
      });
    }
  }, [tabsBarEl, activeTabIdForScroll, tabs.length]);

  const activeChatItem = useMemo(() => {
    if (
      !activeTab ||
      activeTab.kind === 'graph' ||
      activeTab.kind === 'tasks' ||
      activeTab.kind === 'file' ||
      activeTab.kind === 'browser'
    ) {
      return null;
    }
    if (activeTab.kind === 'side_chat') {
      return sideChats.find((s) => s.id === activeTab.chatId) ?? null;
    }
    return subagents.find((s) => s.id === activeTab.chatId) ?? null;
  }, [activeTab, sideChats, subagents]);

  const activeChatId = activeChatItem?.id ?? null;
  const activeChatError = useStoreSelector((s) =>
    activeChatId ? (s.errorsByChat?.[activeChatId] ?? null) : null,
  );
  const sidePendingApprovals = useStoreSelector((s) =>
    activeChatId ? s.pendingApprovalsByChat[activeChatId] : undefined,
  );
  const prompterEnabled = useStoreSelector((s) => s.prompterEnabled);
  const prompterConfig = useStoreSelector((s) => s.prompterConfig);
  const sidePrompterSession = useStoreSelector((s) =>
    activeChatId ? s.prompterSessionsByKey[activeChatId] : undefined,
  );
  const rootChatId = rootChat?.id ?? null;
  const rootChatError = useStoreSelector((s) =>
    rootChatId ? (s.errorsByChat?.[rootChatId] ?? null) : null,
  );
  const rootTaskState = useStoreSelector((s) =>
    rootChatId ? (s.taskStateByChat[rootChatId] ?? null) : null,
  );

  const [confirmClearTasksChatId, setConfirmClearTasksChatId] = useState<string | null>(null);

  const completedTaskCount = useMemo(
    () => tasks.filter((t) => t.completed).length,
    [tasks],
  );
  const openTaskCount = tasks.length - completedTaskCount;

  const busyIds = useMemo(
    () => (busyIdsKey ? new Set(busyIdsKey.split('\0')) : EMPTY_STRING_SET),
    [busyIdsKey],
  );

  const rootChatBusy = Boolean(
    rootChatId && (busyIds.has(rootChatId) || rootChat?.status === 'generating'),
  );
  const rootTasksMeta = useMemo(
    () => deriveTasksPhaseMeta(tasks, rootTaskState, rootChatBusy, Date.now()),
    [tasks, rootTaskState, rootChatBusy],
  );

  const runningSubagentCount = useMemo(
    () =>
      subagents.filter((s) => busyIds.has(s.id) || s.status === 'generating').length,
    [subagents, busyIds],
  );

  const runningSideChatCount = useMemo(
    () =>
      sideChats.filter((s) => busyIds.has(s.id) || s.status === 'generating').length,
    [sideChats, busyIds],
  );

  const agentActivityByChat = useStoreSelector((s) => s.agentActivityByChat);
  const getActivityBadge = (
    chatId: string,
    busy: boolean,
  ): { kind: 'queued'; label: string; title: string } | null => {
    if (!busy) return null;
    const activity = agentActivityByChat[chatId];
    if (!activity?.queued) return null;
    return {
      kind: 'queued',
      label: 'Queued',
      title: 'Queued for execution',
    };
  };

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

  const showTasksLauncherItem = useMemo(() => {
    const q = searchQuery.trim().toLowerCase();
    if (!q) return true;
    return (
      'tasks'.includes(q) ||
      'todo'.includes(q) ||
      'checklist'.includes(q) ||
      tasks.some((t) => t.content.toLowerCase().includes(q))
    );
  }, [searchQuery, tasks]);

  const browserTabCount = useMemo(
    () => tabs.filter((t) => t.kind === 'browser').length,
    [tabs],
  );

  const showBrowserLauncherItem = useMemo(() => {
    const q = searchQuery.trim().toLowerCase();
    if (!q) return true;
    return (
      'browser'.includes(q) ||
      'localhost'.includes(q) ||
      '127.0.0.1'.includes(q) ||
      'web'.includes(q) ||
      'port'.includes(q) ||
      'preview'.includes(q)
    );
  }, [searchQuery]);

  useEffect(() => {
    setConfirmClearTasksChatId(null);
  }, [rootChatId]);

  useEffect(() => {
    if (activeChatItem?.id) {
      setFocusTrigger((n) => n + 1);
    }
  }, [activeChatItem?.id, focusSeq]);

  useEffect(() => {
    const handleResize = () => {
      setViewportWidth(window.innerWidth);
    };
    window.addEventListener('resize', handleResize);
    return () => window.removeEventListener('resize', handleResize);
  }, []);

  const maxWidthForViewport = Math.max(MIN_PANEL_WIDTH, viewportWidth - 12);
  const effectiveWidth = Math.min(customWidth, maxWidthForViewport);

  const handleResizeMouseDown = (e: React.MouseEvent<HTMLDivElement>) => {
    e.preventDefault();
    resizingRef.current = {
      startX: e.clientX,
      startWidth: effectiveWidth,
    };
    document.body.style.cursor = 'col-resize';
    document.body.style.userSelect = 'none';
    document.body.classList.add('is-resizing-panel');
  };

  useEffect(() => {
    const handleMouseMove = (e: MouseEvent) => {
      if (!resizingRef.current) return;
      const delta = resizingRef.current.startX - e.clientX;
      const maxAllowed = Math.max(MIN_PANEL_WIDTH, window.innerWidth - 12);
      const next = Math.max(
        MIN_PANEL_WIDTH,
        Math.min(maxAllowed, Math.round(resizingRef.current.startWidth + delta)),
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
      document.body.classList.remove('is-resizing-panel');
    };

    window.addEventListener('mousemove', handleMouseMove);
    window.addEventListener('mouseup', handleMouseUp);
    return () => {
      window.removeEventListener('mousemove', handleMouseMove);
      window.removeEventListener('mouseup', handleMouseUp);
      document.body.classList.remove('is-resizing-panel');
    };
  }, []);

  const sidePrompterFallbackConfig = useMemo(() => {
    const fallbackProvider = providers[0] ?? null;
    const providerId = activeChatItem?.provider_id || fallbackProvider?.id || null;
    const matchedProvider =
      providers.find((p) => p.id === providerId) ?? fallbackProvider;
    const model =
      activeChatItem?.model || matchedProvider?.selected_models[0] || '';
    const reasoning = activeChatItem?.reasoning || 'off';
    return { providerId, model, reasoning };
  }, [providers, activeChatItem]);

  const effectiveSidePrompterConfig = useMemo(
    () =>
      resolveEffectivePrompterConfig(
        providers,
        prompterConfig,
        sidePrompterFallbackConfig,
      ),
    [providers, prompterConfig, sidePrompterFallbackConfig],
  );

  const latestSideRef = useRef({
    activeChatItem,
    sideChats,
    subagents,
    providers,
    draft,
    draftImages,
    prompterEnabled,
    sidePrompterSession,
    effectiveSidePrompterConfig,
    onOpenSettings,
    onFocusMainChat,
    onOpenSideChat,
    onOpenSubagent,
    onCreateSideChat,
    onDraftChange,
    onAddDraftImages,
    onRemoveDraftImage,
    onRestoreDraftIfEmpty,
    onSendMessage,
    onStopChat,
    onRewindChat,
    onUpdateChatConfig,
    onPreviewImages,
  });
  useLayoutEffect(() => {
    latestSideRef.current = {
      activeChatItem,
      sideChats,
      subagents,
      providers,
      draft,
      draftImages,
      prompterEnabled,
      sidePrompterSession,
      effectiveSidePrompterConfig,
      onOpenSettings,
      onFocusMainChat,
      onOpenSideChat,
      onOpenSubagent,
      onCreateSideChat,
      onDraftChange,
      onAddDraftImages,
      onRemoveDraftImage,
      onRestoreDraftIfEmpty,
      onSendMessage,
      onStopChat,
      onRewindChat,
      onUpdateChatConfig,
      onPreviewImages,
    };
  });

  const handleQuoteInSideChat = useCallback((text: string) => {
    sideComposerRef.current?.insertQuote(text);
  }, []);

  const handleOpenAgentByHandle = useCallback(
    (handle: string, fallbackHandle?: string): boolean => {
      const {
        sideChats: curSideChats,
        subagents: curSubagents,
        onFocusMainChat: focusMain,
        onOpenSideChat: openSide,
        onOpenSubagent: openSub,
      } = latestSideRef.current;
      const tryResolve = (ref?: string): boolean => {
        const clean = ref?.replace(/^@/, '').trim().toLowerCase() ?? '';
        if (!clean) return false;
        if (clean === 'main' || clean === 'root') {
          focusMain();
          return true;
        }
        const sideById = curSideChats.find((s) => s.id.toLowerCase() === clean);
        if (sideById) {
          openSide(sideById.id);
          return true;
        }
        const subById = curSubagents.find((s) => s.id.toLowerCase() === clean);
        if (subById) {
          openSub(subById.id);
          return true;
        }
        const sideMatch = curSideChats.find(
          (s) => getHandle(s).replace(/^@/, '').toLowerCase() === clean,
        );
        if (sideMatch) {
          openSide(sideMatch.id);
          return true;
        }
        const subMatch = curSubagents.find(
          (s) => getHandle(s).replace(/^@/, '').toLowerCase() === clean,
        );
        if (subMatch) {
          openSub(subMatch.id);
          return true;
        }
        if (clean.length >= 6) {
          const sidePrefix = curSideChats.find((s) => s.id.toLowerCase().startsWith(clean));
          if (sidePrefix) {
            openSide(sidePrefix.id);
            return true;
          }
          const subPrefix = curSubagents.find((s) => s.id.toLowerCase().startsWith(clean));
          if (subPrefix) {
            openSub(subPrefix.id);
            return true;
          }
        }
        return false;
      };
      return tryResolve(handle) || tryResolve(fallbackHandle);
    },
    [],
  );

  const handleSideAddImages = useCallback(
    (files: File[], totalDroppedCount?: number) => {
      const {
        activeChatItem: currentItem,
        onAddDraftImages: addImages,
      } = latestSideRef.current;
      if (!currentItem) return;
      const cid = currentItem.id;
      if (files.length === 0) {
        if ((totalDroppedCount ?? 0) > 0) {
          harnessActions.setChatError(cid, UNSUPPORTED_ATTACHMENT_ERROR);
        }
        return;
      }
      void readAttachmentFilesToComposerImages(files)
        .then((converted) => addImages(cid, converted))
        .catch((err: unknown) =>
          harnessActions.setChatError(
            cid,
            err instanceof Error ? err.message : 'Failed to read attached file',
          ),
        );
    },
    [],
  );

  const handleDismissSideChatError = useCallback(() => {
    const cid = latestSideRef.current.activeChatItem?.id;
    if (cid) {
      harnessActions.clearChatError(cid);
    }
  }, []);

  const [isDraggingSideFiles, setIsDraggingSideFiles] = useState(false);
  const sideDragDepthRef = useRef(0);

  useEffect(() => {
    sideDragDepthRef.current = 0;
    setIsDraggingSideFiles(false);
  }, [activeChatItem?.id, open]);

  useEffect(() => {
    if (!open) {
      setPendingDelete(null);
    }
  }, [open, rootChat?.id]);

  const handleSideDragEnter = useCallback((event: React.DragEvent<HTMLDivElement>) => {
    if (!dataTransferHasFiles(event.dataTransfer)) return;
    event.preventDefault();
    sideDragDepthRef.current += 1;
    setIsDraggingSideFiles(true);
  }, []);

  const handleSideDragOver = useCallback((event: React.DragEvent<HTMLDivElement>) => {
    if (!dataTransferHasFiles(event.dataTransfer)) return;
    event.preventDefault();
    event.dataTransfer.dropEffect = 'copy';
    setIsDraggingSideFiles((prev) => (prev ? prev : true));
  }, []);

  const handleSideDragLeave = useCallback((event: React.DragEvent<HTMLDivElement>) => {
    if (!dataTransferHasFiles(event.dataTransfer)) return;
    event.preventDefault();
    sideDragDepthRef.current = Math.max(0, sideDragDepthRef.current - 1);
    if (sideDragDepthRef.current === 0) {
      setIsDraggingSideFiles(false);
    }
  }, []);

  const handleSideDrop = useCallback(
    (event: React.DragEvent<HTMLDivElement>) => {
      if (!dataTransferHasFiles(event.dataTransfer)) return;
      event.preventDefault();
      sideDragDepthRef.current = 0;
      setIsDraggingSideFiles(false);
      const { files, totalFileCount } = extractAttachmentFilesFromDataTransfer(
        event.dataTransfer,
      );
      handleSideAddImages(files, totalFileCount);
    },
    [handleSideAddImages],
  );

  const handleSideSend = useCallback((overrideSegments?: ComposerSegment[]) => {
    const {
      activeChatItem: currentItem,
      draft: currentDraft,
      draftImages: currentDraftImages,
      prompterEnabled: isPrompterEnabled,
      sidePrompterSession: curSidePrompterSession,
      effectiveSidePrompterConfig: effSidePrompter,
      onOpenSettings: openSettings,
      onCreateSideChat: createSide,
      onDraftChange: changeDraft,
      onRemoveDraftImage: removeImg,
      onRestoreDraftIfEmpty: restoreDraft,
      onSendMessage: sendMsg,
    } = latestSideRef.current;
    if (!currentItem) return;
    const contentSegments = Array.isArray(overrideSegments) ? overrideSegments : currentDraft;
    if (!hasSendableDraftContent(contentSegments) && currentDraftImages.length === 0) return;

    const btw = extractBtwCommandSegments(contentSegments);
    if (btw.matched) {
      const chatKey = currentItem.id;
      const imagesToSend = currentDraftImages;
      changeDraft(chatKey, []);
      for (const img of imagesToSend) {
        removeImg(chatKey, img.id);
      }
      void createSide(btw.remaining, imagesToSend).then((created) => {
        if (!created) {
          restoreDraft(chatKey, contentSegments, imagesToSend);
        }
      });
      return;
    }

    if (extractCompactCommandSegments(contentSegments).matched) {
      sendMsg(currentItem.id, contentSegments, currentDraftImages);
      return;
    }

    if (isPrompterEnabled) {
      const text = segmentsToClipboardText(contentSegments).trim();
      const newImages = extractNewPrompterImages(
        curSidePrompterSession?.messages ?? [],
        currentDraftImages,
      );
      if (!text && newImages.length === 0) return;
      const chatKey = currentItem.id;
      if (!effSidePrompter.hasValidModel) {
        harnessActions.setError('Configure a provider and model before using Prompter Mode.');
        openSettings();
        return;
      }
      changeDraft(chatKey, []);
      void harnessActions.sendPrompterMessage({
        draftKey: chatKey,
        chatId: currentItem.id,
        providerId: effSidePrompter.providerId,
        model: effSidePrompter.model,
        reasoning: effSidePrompter.reasoning,
        text,
        images: currentDraftImages,
        attachmentNames: currentDraftImages.map((img) => img.filename).filter(Boolean),
      });
      return;
    }

    sendMsg(currentItem.id, contentSegments, currentDraftImages);
  }, []);

  const handleSideSendPrompterToChat = useCallback((finalPrompt: string) => {
    const trimmed = finalPrompt.trim();
    if (!trimmed) return;
    const {
      activeChatItem: currentItem,
      draftImages: currentDraftImages,
      onSendMessage: sendMsg,
    } = latestSideRef.current;
    if (!currentItem) return;
    const finalSegments: ComposerSegment[] = [{ type: 'text', text: trimmed }];
    harnessActions.clearPrompterSession(currentItem.id);
    sendMsg(currentItem.id, finalSegments, currentDraftImages);
  }, []);

  const handleSideTogglePrompter = useCallback(() => {
    harnessActions.togglePrompterEnabled();
  }, []);

  const handleSideClosePrompter = useCallback(() => {
    harnessActions.setPrompterEnabled(false);
  }, []);

  const handleSideStopPrompter = useCallback(() => {
    const currentItem = latestSideRef.current.activeChatItem;
    if (currentItem) {
      harnessActions.stopPrompter(currentItem.id);
    }
  }, []);

  const handleSideClearPrompter = useCallback(() => {
    const currentItem = latestSideRef.current.activeChatItem;
    if (currentItem) {
      harnessActions.clearPrompterSession(currentItem.id);
    }
  }, []);

  const handleSideStartPrompterEdit = useCallback((text: string) => {
    const currentItem = latestSideRef.current.activeChatItem;
    if (currentItem) {
      harnessActions.setPrompterEditing(currentItem.id, text);
    }
  }, []);

  const handleSideChangePrompterEdit = useCallback((text: string) => {
    const currentItem = latestSideRef.current.activeChatItem;
    if (currentItem) {
      harnessActions.setPrompterEditing(currentItem.id, text);
    }
  }, []);

  const handleSideCancelPrompterEdit = useCallback(() => {
    const currentItem = latestSideRef.current.activeChatItem;
    if (currentItem) {
      harnessActions.setPrompterEditing(currentItem.id, null);
    }
  }, []);

  const handleSideDismissPrompterError = useCallback(() => {
    const currentItem = latestSideRef.current.activeChatItem;
    if (currentItem) {
      harnessActions.clearPrompterError(currentItem.id);
    }
  }, []);

  const handleSideChangePrompterConfig = useCallback(
    (config: PrompterModelConfig | null) => {
      harnessActions.setPrompterConfig(config);
    },
    [],
  );

  const handleSideRewind = useCallback((seq: number, toolCallId?: string) => {
    const { activeChatItem: currentItem, onRewindChat: rewind } = latestSideRef.current;
    if (!currentItem || !currentItem.is_side_chat) return;
    const targetId = currentItem.id;
    void rewind(targetId, seq, toolCallId).then((ok) => {
      if (ok && latestSideRef.current.activeChatItem?.id === targetId) {
        setFocusTrigger((n) => n + 1);
        sideComposerRef.current?.focus();
      }
    });
  }, []);

  const handleSideDraftChange = useCallback((segs: ComposerSegment[]) => {
    const { activeChatItem: currentItem, onDraftChange: changeDraft } = latestSideRef.current;
    if (currentItem) {
      changeDraft(currentItem.id, segs);
    }
  }, []);

  const handleSideRemoveImage = useCallback((imgId: string) => {
    const { activeChatItem: currentItem, onRemoveDraftImage: removeImg } =
      latestSideRef.current;
    if (currentItem) {
      removeImg(currentItem.id, imgId);
    }
  }, []);

  const handleSidePreviewImage = useCallback((idx: number) => {
    const { draftImages: imgs, onPreviewImages: preview } = latestSideRef.current;
    const target = imgs[idx];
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

  const handleSideStop = useCallback(() => {
    const { activeChatItem: currentItem, onStopChat: stop } = latestSideRef.current;
    if (currentItem) {
      stop(currentItem.id);
    }
  }, []);

  const handleSideSelectProvider = useCallback((pid: string) => {
    const {
      activeChatItem: currentItem,
      providers: curProviders,
      onUpdateChatConfig: updateCfg,
    } = latestSideRef.current;
    if (!currentItem) return;
    const prov = curProviders.find((p) => p.id === pid);
    const keepModel = prov?.selected_models.includes(currentItem.model);
    updateCfg(currentItem.id, {
      provider_id: pid,
      model: keepModel ? currentItem.model : (prov?.selected_models[0] ?? ''),
    });
  }, []);

  const handleSideSelectModel = useCallback((model: string) => {
    const { activeChatItem: currentItem, onUpdateChatConfig: updateCfg } =
      latestSideRef.current;
    if (currentItem) {
      updateCfg(currentItem.id, { model });
    }
  }, []);

  const handleSideSelectReasoning = useCallback((reasoning: ReasoningLevel) => {
    const { activeChatItem: currentItem, onUpdateChatConfig: updateCfg } =
      latestSideRef.current;
    if (currentItem) {
      updateCfg(currentItem.id, { reasoning });
    }
  }, []);

  const handleSideSelectAccessMode = useCallback((access_mode: AccessMode) => {
    const { activeChatItem: currentItem, onUpdateChatConfig: updateCfg } =
      latestSideRef.current;
    if (currentItem) {
      updateCfg(currentItem.id, { access_mode });
    }
  }, []);

  if (!open) {
    return null;
  }

  const isSideGenerating = Boolean(
    activeChatItem &&
      (Boolean(activeTabLiveStream) ||
        busyIds.has(activeChatItem.id) ||
        activeChatItem.status === 'generating'),
  );

  const showLauncher = tabs.length === 0 || activeTab === null;

  return (
    <aside
      className="right-panel"
      style={{ width: effectiveWidth }}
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
          <div
            ref={setTabsBarEl}
            className="right-panel-tabs-bar"
            role="tablist"
            aria-label="Workspace tabs"
          >
            {tabs.map((tab) => {
              const isActive = activeTab?.id === tab.id;
              let label = 'Subagents';
              let tabTitle: string | undefined;
              let busy = false;
              let toneClass = '';
              let kindIcon = <GitFork size={12} className="right-panel-tab-icon" />;

              if (tab.kind === 'graph') {
                busy = runningSubagentCount > 0;
                label = subagents.length > 0 ? `Subagents (${subagents.length})` : 'Subagents';
              } else if (tab.kind === 'tasks') {
                const tabTotal = tasks.length;
                const tabDone = completedTaskCount;
                label = tabTotal > 0 ? `Tasks (${tabDone}/${tabTotal})` : 'Tasks';
                if (tabTotal > 0 && rootTasksMeta.tone !== 'blue' && rootTasksMeta.tone !== 'muted') {
                  toneClass = ` tone-${rootTasksMeta.tone}`;
                }
                if (tabTotal === 0) {
                  kindIcon = <ListChecks size={12} className="right-panel-tab-icon" />;
                } else if (rootTasksMeta.icon === 'refresh') {
                  kindIcon = <RefreshCw size={11} className="spin-slow right-panel-tab-icon" />;
                } else if (rootTasksMeta.icon === 'loader') {
                  kindIcon = <Loader2 size={11} className="spin right-panel-tab-icon" />;
                } else if (rootTasksMeta.icon === 'clock') {
                  kindIcon = <Clock size={11} className="right-panel-tab-icon" />;
                } else if (rootTasksMeta.icon === 'alert') {
                  kindIcon = <AlertCircle size={11} className="right-panel-tab-icon" />;
                } else if (rootTasksMeta.icon === 'check') {
                  kindIcon = <CheckCircle2 size={11} className="right-panel-tab-icon" />;
                } else if (rootTasksMeta.icon === 'stop') {
                  kindIcon = <Square size={10} className="right-panel-tab-icon" />;
                } else {
                  kindIcon = <ListChecks size={12} className="right-panel-tab-icon" />;
                }
              } else if (tab.kind === 'side_chat') {
                const sc = sideChats.find((s) => s.id === tab.chatId);
                label = sc ? getSideChatDisplayTitle(sc) : 'Side Chat';
                busy = Boolean(sc && (busyIds.has(sc.id) || sc.status === 'generating'));
                kindIcon = <MessageSquare size={12} className="right-panel-tab-icon" />;
              } else if (tab.kind === 'file') {
                const { fileName, displayPath } = splitFilePath(tab.path, projectPath);
                label = fileName || tab.path;
                tabTitle = displayPath;
                kindIcon = <FileTypeIcon fileName={label} size={12} />;
              } else if (tab.kind === 'browser') {
                label = formatBrowserTabLabel(tab.url);
                tabTitle = tab.url || 'Browser';
                kindIcon = <Globe size={12} className="right-panel-tab-icon" />;
              } else {
                const sub = subagents.find((s) => s.id === tab.chatId);
                label = sub ? `@${getHandle(sub)}` : '@agent';
                busy = Boolean(sub && (busyIds.has(sub.id) || sub.status === 'generating'));
                kindIcon = <Bot size={12} className="right-panel-tab-icon" />;
              }

              return (
                <div
                  key={tab.id}
                  role="tab"
                  aria-selected={isActive}
                  className={`right-panel-tab${isActive ? ' active' : ''}${busy ? ' busy' : ''}${toneClass}`}
                >
                  <button
                    type="button"
                    className="right-panel-tab-main"
                    onClick={() => onSelectTab(tab.id)}
                    title={tabTitle ?? label}
                  >
                    {busy ? (
                      <Loader2 size={11} className="spin right-panel-live-icon" />
                    ) : (
                      kindIcon
                    )}
                    <span className="right-panel-tab-label tabular-nums">{label}</span>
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
              aria-label="Search workspace"
              className="right-panel-search-input"
              placeholder="Search workspace..."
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

            {showTasksLauncherItem && (
              <button
                type="button"
                className="right-panel-menu-item"
                onClick={onOpenTasks}
              >
                <ListChecks size={15} className="right-panel-menu-icon" />
                <span className="right-panel-menu-label">Tasks</span>
                {tasks.length > 0 && (
                  <span className="right-panel-count-pill tabular-nums">
                    {openTaskCount > 0
                      ? `${openTaskCount} open`
                      : `${completedTaskCount} done`}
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

            {showBrowserLauncherItem && (
              <button
                type="button"
                className="right-panel-menu-item"
                onClick={onOpenBrowser}
              >
                <Globe size={15} className="right-panel-menu-icon" />
                <span className="right-panel-menu-label">Browser</span>
                {browserTabCount > 0 && (
                  <span className="right-panel-count-pill tabular-nums">
                    {browserTabCount}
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
                  const busy = busyIds.has(sc.id) || sc.status === 'generating';
                  const displayTitle = getSideChatDisplayTitle(sc);
                  const activityBadge = getActivityBadge(sc.id, busy);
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
                        {activityBadge && (
                          <span
                            className={`activity-tag ${activityBadge.kind}`}
                            title={activityBadge.title}
                          >
                            {activityBadge.label}
                          </span>
                        )}
                        <span className="right-panel-task-model">{sc.model}</span>
                      </button>
                      <button
                        type="button"
                        className="right-panel-task-del"
                        onClick={() =>
                          setPendingDelete({
                            kind: 'side_chat',
                            id: sc.id,
                            name: displayTitle,
                          })
                        }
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
                  const busy = busyIds.has(sub.id) || sub.status === 'generating';
                  const handle = getHandle(sub);
                  const activityBadge = getActivityBadge(sub.id, busy);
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
                        {activityBadge && (
                          <span
                            className={`activity-tag ${activityBadge.kind}`}
                            title={activityBadge.title}
                          >
                            {activityBadge.label}
                          </span>
                        )}
                        <span className="right-panel-task-model">{sub.model}</span>
                      </button>
                      <button
                        type="button"
                        className="right-panel-task-del"
                        onClick={() =>
                          setPendingDelete({
                            kind: 'subagent',
                            id: sub.id,
                            name: `@${handle}`,
                          })
                        }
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

      {!showLauncher && activeTab?.kind === 'tasks' && (
        <TasksPanelView
          rootChatId={rootChatId}
          rootChatBusy={rootChatBusy}
          rootChatError={rootChatError}
          tasks={tasks}
          sideChats={sideChats}
          onCreateTask={onCreateTask}
          onUpdateTask={onUpdateTask}
          onDeleteTask={onDeleteTask}
          onRequestClearCompleted={(cid) => setConfirmClearTasksChatId(cid)}
        />
      )}

      {!showLauncher && activeTab?.kind === 'graph' && (
        <div className="right-panel-graph-container">
          {subagents.length > 0 && (
            <div className="right-panel-agent-strip">
              {subagents.map((sub) => {
                const busy = busyIds.has(sub.id) || sub.status === 'generating';
                const handle = getHandle(sub);
                const activityBadge = getActivityBadge(sub.id, busy);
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
                    {activityBadge && (
                      <span
                        className={`activity-tag ${activityBadge.kind}`}
                        title={activityBadge.title}
                      >
                        {activityBadge.label}
                      </span>
                    )}
                  </button>
                );
              })}
            </div>
          )}

          <SubagentGraph
            rootChat={rootChat}
            sideChats={sideChats}
            subagents={subagents}
            agentMessages={agentMessages}
            liveStreamsByChat={liveStreamsByChat}
            selectedSubagentId={null}
            onSelectSubagent={onOpenSubagent}
            onSelectSideChat={onOpenSideChat}
            onFocusMainChat={onFocusMainChat}
          />
        </div>
      )}

      {!showLauncher && activeTab?.kind === 'file' && (
        <FileViewerTab
          path={activeTab.path}
          chatId={rootChatId}
          projectPath={projectPath}
          lineStart={activeTab.lineStart}
          lineEnd={activeTab.lineEnd}
          focusSeq={activeTab.focusSeq}
          revision={fileRevisionByPath[normalizeFilePathKey(activeTab.path)] ?? 0}
          assetRevision={
            isHtmlFilePath(activeTab.path)
              ? computeHtmlAssetRevision(activeTab.path, fileRevisionByPath, projectPath)
              : 0
          }
          isRemote={Boolean(isRemote)}
          onOpenFile={onOpenFile}
          onPreviewImages={onPreviewImages}
        />
      )}

      {!showLauncher && activeTab?.kind === 'browser' && (
        <BrowserTab
          key={activeTab.id}
          tabId={activeTab.id}
          url={activeTab.url}
          viewport={activeTab.viewport ?? 'desktop'}
          isRemote={Boolean(isRemote)}
          onUpdateTab={(patch) => onUpdateBrowserTab(activeTab.id, patch)}
        />
      )}

      {!showLauncher && activeChatItem && (
        <div
          className="right-panel-sidechat"
          onDragEnter={handleSideDragEnter}
          onDragOver={handleSideDragOver}
          onDragLeave={handleSideDragLeave}
          onDrop={handleSideDrop}
        >
          {isDraggingSideFiles && (
            <div className="drop-overlay" aria-hidden="true">
              <div className="drop-overlay-card">
                <FileUp size={24} aria-hidden="true" />
                <span>Drop files to attach</span>
              </div>
            </div>
          )}
          {!activeChatItem.is_side_chat && activeChatItem.agent_role && (
            <div className="sidechat-role-banner" title={activeChatItem.agent_role}>
              {activeChatItem.agent_role}
            </div>
          )}

          {activeChatError !== null && (
            <div className="error-banner" role="alert">
              <span className="error-banner-text">{activeChatError}</span>
              <button
                type="button"
                className="error-banner-close"
                onClick={handleDismissSideChatError}
                aria-label="Dismiss error"
                title="Dismiss"
              >
                <X size={15} aria-hidden="true" />
              </button>
            </div>
          )}

          <MessageList
            chatId={activeChatItem.id}
            projectPath={projectPath}
            messages={activeTabMessages}
            compactions={activeTabCompactions}
            queuedMessages={activeTabQueuedMessages}
            liveStream={activeTabLiveStream}
            pendingApprovals={sidePendingApprovals}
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
                ? activeChatItem.access_mode === 'read_only'
                  ? 'Snapshot of @main context · Read only mode.'
                  : 'Snapshot of @main context · Full tools enabled.'
                : 'Write directly to this subagent or watch its autonomous work.'
            }
            onCopy={onCopy}
            onRewind={handleSideRewind}
            onQuoteText={handleQuoteInSideChat}
            onAskBtw={onAskBtw}
            onPreviewImages={onPreviewImages}
            onOpenFile={onOpenFile}
            onOpenBrowserUrl={onOpenBrowserUrl}
            onOpenAgentByHandle={handleOpenAgentByHandle}
            hasProviders={providers.length > 0}
            onOpenSettings={onOpenSettings}
          />

          <div className="sidechat-composer-shell">
            {activeTabLiveStream?.fileChanges && activeTabLiveStream.fileChanges.length > 0 && (
              <div className="changed-files-dock-wrap sidechat">
                <ChangedFilesCard
                  key={`${activeChatItem.id}:${activeTabLiveStream.totalStartedAtMs}`}
                  files={activeTabLiveStream.fileChanges}
                  projectPath={projectPath}
                  onOpenFile={onOpenFile}
                  variant="docked"
                />
              </div>
            )}
            <Composer
              ref={sideComposerRef}
              draftKey={activeChatItem.id}
              chatId={activeChatItem.id}
              projectId={activeChatItem.project_id ?? null}
              btwSourceChatId={rootChat?.id ?? activeChatItem.root_chat_id ?? activeChatItem.id}
              surface="side"
              draft={draft}
              images={draftImages}
              onDraftChange={handleSideDraftChange}
              onAddImages={handleSideAddImages}
              onRemoveImage={handleSideRemoveImage}
              onPreviewImage={handleSidePreviewImage}
              onSend={handleSideSend}
              onStop={handleSideStop}
              isGenerating={isSideGenerating}
              providers={providers}
              selectedProviderId={activeChatItem.provider_id}
              selectedModel={activeChatItem.model}
              selectedReasoning={activeChatItem.reasoning}
              selectedAccessMode={activeChatItem.access_mode ?? 'all'}
              onSelectProvider={handleSideSelectProvider}
              onSelectModel={handleSideSelectModel}
              onSelectReasoning={handleSideSelectReasoning}
              onSelectAccessMode={handleSideSelectAccessMode}
              onOpenSettings={onOpenSettings}
              focusTrigger={focusTrigger}
              contextTokens={activeTabContextTokens ?? activeChatItem.context_tokens ?? 0}
              isRemote={isRemote}
              prompterEnabled={prompterEnabled}
              prompterHasMessages={Boolean(
                sidePrompterSession && sidePrompterSession.messages.length > 0,
              )}
              prompterHasValidModel={effectiveSidePrompterConfig.hasValidModel}
              isPrompterGenerating={Boolean(sidePrompterSession?.isGenerating)}
              onTogglePrompter={handleSideTogglePrompter}
              onStopPrompter={handleSideStopPrompter}
              prompterPanel={
                prompterEnabled ? (
                  <PrompterPanel
                    session={sidePrompterSession}
                    providers={providers}
                    prompterConfig={prompterConfig}
                    fallbackConfig={sidePrompterFallbackConfig}
                    onChangeConfig={handleSideChangePrompterConfig}
                    onOpenSettings={onOpenSettings}
                    onSendToChat={handleSideSendPrompterToChat}
                    onClear={handleSideClearPrompter}
                    onClose={handleSideClosePrompter}
                    onStartEdit={handleSideStartPrompterEdit}
                    onChangeEdit={handleSideChangePrompterEdit}
                    onCancelEdit={handleSideCancelPrompterEdit}
                    onDismissError={handleSideDismissPrompterError}
                    sendDisabled={
                      providers.length === 0 ||
                      !(
                        activeChatItem.model.trim() ||
                        (
                          providers.find((p) => p.id === activeChatItem.provider_id) ??
                          providers[0]
                        )?.selected_models[0]
                      )
                    }
                  />
                ) : undefined
              }
            />
          </div>
        </div>
      )}
      <ConfirmModal
        open={pendingDelete !== null}
        title={
          pendingDelete?.kind === 'subagent' ? 'Delete subagent' : 'Delete side chat'
        }
        targetName={pendingDelete?.name}
        description={
          pendingDelete?.kind === 'subagent'
            ? 'This subagent session and its history will be permanently deleted.'
            : 'This side chat and its messages will be permanently deleted.'
        }
        confirmLabel="Delete"
        onCancel={() => setPendingDelete(null)}
          onConfirm={() => {
            if (!pendingDelete) return;
            const id = pendingDelete.id;
            setPendingDelete(null);
            onDeleteItem(id);
          }}
        />
        <ConfirmModal
          open={confirmClearTasksChatId !== null}
          title="Clear completed tasks"
          description="Completed tasks will be permanently removed from this chat."
          confirmLabel="Clear"
          onCancel={() => setConfirmClearTasksChatId(null)}
          onConfirm={() => {
            const targetId = confirmClearTasksChatId;
            setConfirmClearTasksChatId(null);
            if (targetId) {
              onClearCompletedTasks(targetId);
            }
          }}
        />
      </aside>
  );
});
