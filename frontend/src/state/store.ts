import { useRef, useSyncExternalStore } from 'react';
import { api, type SseEventMeta } from '../api/client';
import type {
  AccessMode,
  AgentMessage,
  ChatDetailResponse,
  ChatSummary,
  ChatTask,
  ChatTaskState,
  Compaction,
  ComposerImage,
  ComposerSegment,
  CreateChatRequest,
  CreateSideChatRequest,
  FileChange,
  LiveStreamState,
  LiveTurnBlock,
  LiveTurnSnapshot,
  Message,
  OpenFileRequest,
  PendingApprovalInfo,
  Project,
  PrompterMessage,
  PrompterMessageInput,
  PrompterModelConfig,
  PrompterSessionState,
  Provider,
  QueuedSteerMessage,
  ReasoningLevel,
  RightPanelTab,
  RightPanelView,
  RuleOverrides,
  SseActiveTurnsSyncPayload,
  SseChatFocusRequestedPayload,
  SseCompactedPayload,
  SseContextUsagePayload,
  SseDonePayload,
  SseErrorPayload,
  SseScopedTurnEventPayload,
  SseStagePayload,
  SseTitleUpdatedPayload,
  SseToolCallResultPayload,
  SseToolCallStartPayload,
  SseWakeupBlockPayload,
  SttStatusResponse,
  SystemUpdateStatus,
  TerminalSummary,
  TurnBlock,
  UsageGuardStatus,
} from '../types';
import {
  areComposerSegmentsEqual,
  extractCompactCommandSegments,
  fromWireSegments,
  hasSendableDraftContent,
  normalizeComposerSegments,
  segmentsToPlainText,
  toWireSegments,
} from '../utils/segments';
import { makeFileTabId, normalizeFilePathKey } from '../utils/filePaths';
import { makeBrowserTabId, parseLocalhostUrl } from '../utils/browserUrls';
import { extractNewPrompterImages } from '../utils/prompter';
import {
  handleBrowserCompletionNotification,
  handleBrowserUrgentAlert,
} from '../utils/notifications';

export interface NativeSttSnapshot {
  status: SttStatusResponse;
  requestedAtMs: number;
  syncedAtMs: number;
}

export interface HarnessState {
  providers: Provider[];
  projects: Project[];
  activeProjectId: string | null;
  chats: ChatSummary[];
  activeChatId: string | null;
  draftRuleProfile: string | null;
  draftRuleOverrides: RuleOverrides | null;
  subagentsByRoot: Record<string, ChatSummary[]>;
  sideChatsByRoot: Record<string, ChatSummary[]>;
  agentMessagesByRoot: Record<string, AgentMessage[]>;
  tasksByChat: Record<string, ChatTask[]>;
  taskStateByChat: Record<string, ChatTaskState | null>;
  rightPanelOpen: boolean;
  prompterEnabled: boolean;
  prompterConfig: PrompterModelConfig | null;
  prompterSessionsByKey: Record<string, PrompterSessionState>;
  rightPanelView: RightPanelView;
  rightPanelTabsByRoot: Record<string, RightPanelTab[]>;
  activeRightTabIdByRoot: Record<string, string | null>;
  activeSubagentIdByRoot: Record<string, string | null>;
  fileRevisionByPath: Record<string, number>;
  sideChatFocusSeq: number;
  loadingSubagentMessages: boolean;
  messagesByChat: Record<string, Message[]>;
  compactionsByChat: Record<string, Compaction[]>;
  contextTokensByChat: Record<string, number>;
  queuedSteersByChat: Record<string, QueuedSteerMessage[]>;
  liveStreamsByChat: Record<string, LiveStreamState>;
  pendingApprovalsByChat: Record<string, PendingApprovalInfo[]>;
  unreadCompletedChatIds: Record<string, true>;
  agentActivityByChat: Record<string, { lastActivityAtMs: number; queued: boolean }>;
  systemUpdateStatus: SystemUpdateStatus | null;
  usageStatus: UsageGuardStatus | null;
  usageStatusReceivedAtMs: number;
  urgentAlertError: string | null;
  backendRestarting: boolean;
  nativeSttSnapshot: NativeSttSnapshot | null;
  composerDraftByChat: Record<string, ComposerSegment[]>;
  composerImagesByChat: Record<string, ComposerImage[]>;
  terminals: TerminalSummary[];
  loadingChats: boolean;
  loadingMessages: boolean;
  settingsOpen: boolean;
  error: string | null;
  errorsByChat: Record<string, string>;
}

export interface ChatConfigPatch {
  title?: string;
  project_id?: string | null;
  provider_id?: string | null;
  model?: string;
  reasoning?: ReasoningLevel;
  access_mode?: AccessMode;
  pinned?: boolean;
  rule_profile?: string | null;
  rule_overrides?: RuleOverrides | null;
}

interface PendingDoneInfo {
  runId: number;
  message: Message | null;
  stopped: boolean;
  snapAtMs: number;
}

const STREAM_FINISH_WINDOW_MS = 150;
const MIN_CHARS_PER_FRAME = 2;
const COMPLETED_RUN_IDS_LIMIT = 256;
const BACKGROUND_NOTIFY_FALLBACK_MS = 200;
const MAX_INACTIVE_CACHED_CHATS_DESKTOP = 8;
const MAX_INACTIVE_CACHED_CHATS_MOBILE = 4;
const MOBILE_MEDIA_QUERY = '(max-width: 768px)';
const ACTIVE_CHAT_STORAGE_KEY = 'harness2000.activeChatId';
const ACTIVE_PROJECT_STORAGE_KEY = 'harness2000.activeProjectId';
const UNREAD_COMPLETED_CHATS_STORAGE_KEY = 'harness2000.unreadCompletedChats';
const RIGHT_PANEL_OPEN_STORAGE_KEY = 'harness2000.rightPanelOpen';
const PROMPTER_ENABLED_STORAGE_KEY = 'harness2000.prompterEnabled';
const PROMPTER_CONFIG_STORAGE_KEY = 'harness2000.prompterConfig';
const RIGHT_PANEL_TABS_STORAGE_KEY = 'harness2000.rightPanelTabs';
const ACTIVE_RIGHT_TAB_STORAGE_KEY = 'harness2000.activeRightTab';
const LANDING_RIGHT_PANEL_KEY = '__landing__';
const COMPOSER_DRAFT_STORAGE_PREFIX = 'harness2000.composerDraft:';
const COMPOSER_DRAFT_DEBOUNCE_MS = 120;

function isChatRightTabId(tabId: string | null | undefined): tabId is string {
  return Boolean(
    tabId &&
      tabId !== 'graph' &&
      tabId !== 'tasks' &&
      !tabId.startsWith('file:') &&
      !tabId.startsWith('browser:'),
  );
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null;
}

function readPersistedActiveChatSelection(): string | undefined {
  try {
    if (typeof window === 'undefined') return undefined;
    const raw = window.sessionStorage.getItem(ACTIVE_CHAT_STORAGE_KEY);
    if (raw === null) return undefined;
    return raw.trim();
  } catch {
    return undefined;
  }
}

function persistActiveChatId(chatId: string | null): void {
  try {
    if (typeof window === 'undefined') return;
    window.sessionStorage.setItem(ACTIVE_CHAT_STORAGE_KEY, chatId ?? '');
  } catch {
    // Ignore storage errors (e.g. privacy mode / disabled storage)
  }
}

function readPersistedActiveProjectId(): string | null {
  try {
    if (typeof window === 'undefined') return null;
    const raw = window.sessionStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY);
    if (!raw) return null;
    const trimmed = raw.trim();
    return trimmed.length > 0 ? trimmed : null;
  } catch {
    return null;
  }
}

function persistActiveProjectId(projectId: string | null): void {
  try {
    if (typeof window === 'undefined') return;
    window.sessionStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, projectId ?? '');
  } catch {
    // Ignore storage errors (e.g. privacy mode / disabled storage)
  }
}

function readPersistedUnreadCompletedChats(
  activeChatId: string | null,
  viewedSideChatId: string | null = null,
): Record<string, true> {
  const result: Record<string, true> = {};
  try {
    if (typeof window === 'undefined') return result;
    const raw = window.localStorage.getItem(UNREAD_COMPLETED_CHATS_STORAGE_KEY);
    if (!raw) return result;
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return result;
    for (const item of parsed) {
      if (
        typeof item === 'string' &&
        item.length > 0 &&
        item !== activeChatId &&
        item !== viewedSideChatId
      ) {
        result[item] = true;
      }
    }
  } catch {
    // Ignore malformed or unavailable storage
  }
  return result;
}

function persistUnreadCompletedChats(unread: Record<string, true>): void {
  try {
    if (typeof window === 'undefined') return;
    const ids = Object.keys(unread);
    if (ids.length === 0) {
      window.localStorage.removeItem(UNREAD_COMPLETED_CHATS_STORAGE_KEY);
    } else {
      window.localStorage.setItem(UNREAD_COMPLETED_CHATS_STORAGE_KEY, JSON.stringify(ids));
    }
  } catch {
    // Ignore storage errors
  }
}

function readPersistedRightPanelOpen(): boolean {
  try {
    if (typeof window === 'undefined') return false;
    return window.localStorage.getItem(RIGHT_PANEL_OPEN_STORAGE_KEY) === '1';
  } catch {
    return false;
  }
}

function persistRightPanelOpen(open: boolean): void {
  try {
    if (typeof window === 'undefined') return;
    window.localStorage.setItem(RIGHT_PANEL_OPEN_STORAGE_KEY, open ? '1' : '0');
  } catch {
    // Ignore storage errors
  }
}

function readPersistedPrompterEnabled(): boolean {
  try {
    if (typeof window === 'undefined') return false;
    return window.localStorage.getItem(PROMPTER_ENABLED_STORAGE_KEY) === '1';
  } catch {
    return false;
  }
}

function persistPrompterEnabled(enabled: boolean): void {
  try {
    if (typeof window === 'undefined') return;
    window.localStorage.setItem(PROMPTER_ENABLED_STORAGE_KEY, enabled ? '1' : '0');
  } catch {
    // Ignore storage errors
  }
}

const VALID_REASONING_LEVELS: ReadonlySet<ReasoningLevel> = new Set([
  'off',
  'low',
  'medium',
  'high',
  'max',
]);

function normalizePrompterConfig(raw: unknown): PrompterModelConfig | null {
  if (!isRecord(raw)) return null;
  const providerId =
    typeof raw.providerId === 'string' && raw.providerId.trim().length > 0
      ? raw.providerId.trim()
      : null;
  if (!providerId) return null;
  const model = typeof raw.model === 'string' ? raw.model.trim() : '';
  const reasoning =
    typeof raw.reasoning === 'string' &&
    VALID_REASONING_LEVELS.has(raw.reasoning as ReasoningLevel)
      ? (raw.reasoning as ReasoningLevel)
      : 'off';
  return { providerId, model, reasoning };
}

function readPersistedPrompterConfig(): PrompterModelConfig | null {
  try {
    if (typeof window === 'undefined') return null;
    const raw = window.localStorage.getItem(PROMPTER_CONFIG_STORAGE_KEY);
    if (!raw) return null;
    return normalizePrompterConfig(JSON.parse(raw) as unknown);
  } catch {
    return null;
  }
}

function persistPrompterConfig(config: PrompterModelConfig | null): void {
  try {
    if (typeof window === 'undefined') return;
    if (!config || !config.providerId) {
      window.localStorage.removeItem(PROMPTER_CONFIG_STORAGE_KEY);
      return;
    }
    window.localStorage.setItem(PROMPTER_CONFIG_STORAGE_KEY, JSON.stringify(config));
  } catch {
    // Ignore storage errors
  }
}

function makePrompterMessageId(prefix: string): string {
  if (typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function') {
    return `${prefix}_${crypto.randomUUID()}`;
  }
  return `${prefix}_${Date.now()}_${Math.random().toString(36).slice(2, 8)}`;
}

function finalizePrompterMessages(messages: PrompterMessage[]): PrompterMessage[] {
  let changed = false;
  const next: PrompterMessage[] = [];
  for (const msg of messages) {
    if (msg.role === 'assistant' && msg.isStreaming) {
      changed = true;
      if (!msg.content && !msg.thinking) {
        continue;
      }
      next.push({ ...msg, isStreaming: false });
    } else {
      next.push(msg);
    }
  }
  return changed ? next : messages;
}

function readPersistedRightPanelTabsByRoot(): Record<string, RightPanelTab[]> {
  const result: Record<string, RightPanelTab[]> = {};
  try {
    if (typeof window === 'undefined') return result;
    const raw = window.localStorage.getItem(RIGHT_PANEL_TABS_STORAGE_KEY);
    if (!raw) return result;
    const parsed: unknown = JSON.parse(raw);
    if (!isRecord(parsed)) return result;
    for (const [rootId, value] of Object.entries(parsed)) {
      if (!rootId || !Array.isArray(value)) continue;
      const tabs: RightPanelTab[] = [];
      const seen = new Set<string>();
      for (const item of value) {
        if (!isRecord(item) || typeof item.id !== 'string' || !item.id || seen.has(item.id)) {
          continue;
        }
        if (item.kind === 'graph' && item.id === 'graph') {
          seen.add('graph');
          tabs.push({ id: 'graph', kind: 'graph' });
        } else if (item.kind === 'tasks' && item.id === 'tasks') {
          seen.add('tasks');
          tabs.push({ id: 'tasks', kind: 'tasks' });
        } else if (
          (item.kind === 'side_chat' || item.kind === 'subagent') &&
          typeof item.chatId === 'string' &&
          item.chatId.length > 0
        ) {
          seen.add(item.id);
          tabs.push({ id: item.id, kind: item.kind, chatId: item.chatId });
        } else if (
          item.kind === 'file' &&
          typeof item.path === 'string' &&
          item.path.length > 0
        ) {
          const fileTabId = makeFileTabId(item.path);
          if (!seen.has(fileTabId)) {
            seen.add(fileTabId);
            tabs.push({
              id: fileTabId,
              kind: 'file',
              path: item.path,
              ...(typeof item.lineStart === 'number' ? { lineStart: item.lineStart } : {}),
              ...(typeof item.lineEnd === 'number' ? { lineEnd: item.lineEnd } : {}),
            });
          }
        } else if (
          item.kind === 'browser' &&
          item.id.startsWith('browser:') &&
          typeof item.url === 'string'
        ) {
          const normalizedUrl = item.url.trim() === '' ? '' : parseLocalhostUrl(item.url);
          if (normalizedUrl !== null) {
            seen.add(item.id);
            tabs.push({
              id: item.id,
              kind: 'browser',
              url: normalizedUrl,
              ...(item.viewport === 'desktop' || item.viewport === 'mobile'
                ? { viewport: item.viewport }
                : {}),
            });
          }
        }
      }
      if (tabs.length > 0) {
        result[rootId] = tabs;
      }
    }
  } catch {
    // Ignore malformed storage
  }
  return result;
}

function persistRightPanelTabsByRoot(tabsByRoot: Record<string, RightPanelTab[]>): void {
  try {
    if (typeof window === 'undefined') return;
    window.localStorage.setItem(RIGHT_PANEL_TABS_STORAGE_KEY, JSON.stringify(tabsByRoot));
  } catch {
    // Ignore storage errors
  }
}

function readPersistedActiveRightTabByRoot(
  tabsByRoot: Record<string, RightPanelTab[]>,
): Record<string, string | null> {
  const result: Record<string, string | null> = {};
  try {
    if (typeof window === 'undefined') return result;
    const raw = window.localStorage.getItem(ACTIVE_RIGHT_TAB_STORAGE_KEY);
    if (!raw) return result;
    const parsed: unknown = JSON.parse(raw);
    if (!isRecord(parsed)) return result;
    for (const [rootId, value] of Object.entries(parsed)) {
      if (!rootId) continue;
      if (value === null) {
        result[rootId] = null;
      } else if (typeof value === 'string' && value.length > 0) {
        const rootTabs = tabsByRoot[rootId] ?? [];
        if (rootTabs.some((t) => t.id === value)) {
          result[rootId] = value;
        } else if (rootTabs.length > 0) {
          result[rootId] = rootTabs[0].id;
        }
      }
    }
  } catch {
    // Ignore malformed storage
  }
  return result;
}

function persistActiveRightTabByRoot(activeByRoot: Record<string, string | null>): void {
  try {
    if (typeof window === 'undefined') return;
    window.localStorage.setItem(ACTIVE_RIGHT_TAB_STORAGE_KEY, JSON.stringify(activeByRoot));
  } catch {
    // Ignore storage errors
  }
}

function parsePersistedComposerSegments(raw: unknown): ComposerSegment[] {
  if (typeof raw === 'string') {
    return raw.length > 0 ? normalizeComposerSegments([{ type: 'text', text: raw }]) : [];
  }
  if (!Array.isArray(raw)) return [];
  const valid: ComposerSegment[] = [];
  for (const item of raw) {
    if (!isRecord(item)) continue;
    if (item.type === 'text' && typeof item.text === 'string') {
      valid.push({ type: 'text', text: item.text });
    } else if (
      item.type === 'quote' &&
      typeof item.id === 'string' &&
      typeof item.text === 'string'
    ) {
      valid.push({ type: 'quote', id: item.id, text: item.text });
    }
  }
  return normalizeComposerSegments(valid);
}

function readPersistedComposerDrafts(): Record<string, ComposerSegment[]> {
  const result: Record<string, ComposerSegment[]> = {};
  try {
    if (typeof window === 'undefined') return result;
    const storage = window.localStorage;
    for (let i = 0; i < storage.length; i += 1) {
      const key = storage.key(i);
      if (!key || !key.startsWith(COMPOSER_DRAFT_STORAGE_PREFIX)) continue;
      const chatKey = key.slice(COMPOSER_DRAFT_STORAGE_PREFIX.length);
      const rawValue = storage.getItem(key);
      if (!rawValue) continue;
      try {
        const parsed: unknown = JSON.parse(rawValue);
        const normalized = parsePersistedComposerSegments(parsed);
        if (normalized.length > 0) {
          result[chatKey] = normalized;
        }
      } catch {
        // Ignore malformed entry
      }
    }
  } catch {
    // Ignore storage access errors
  }
  return result;
}

const pendingDraftWrites = new Map<string, ComposerSegment[]>();
const pendingDraftTimers = new Map<string, ReturnType<typeof setTimeout>>();

function writeDraftToStorageNow(chatKey: string, segments: ComposerSegment[]): void {
  try {
    if (typeof window === 'undefined') return;
    if (segments.length === 0) {
      window.localStorage.removeItem(COMPOSER_DRAFT_STORAGE_PREFIX + chatKey);
    } else {
      window.localStorage.setItem(
        COMPOSER_DRAFT_STORAGE_PREFIX + chatKey,
        JSON.stringify(segments),
      );
    }
  } catch {
    // Ignore storage quota / privacy errors
  }
}

function cancelPendingDraftTimer(chatKey: string): void {
  const timer = pendingDraftTimers.get(chatKey);
  if (timer !== undefined) {
    clearTimeout(timer);
    pendingDraftTimers.delete(chatKey);
  }
  pendingDraftWrites.delete(chatKey);
}

function scheduleComposerDraftPersist(
  chatKey: string,
  segments: ComposerSegment[] | undefined,
): void {
  if (!segments || segments.length === 0) {
    cancelPendingDraftTimer(chatKey);
    writeDraftToStorageNow(chatKey, []);
    return;
  }
  const existingTimer = pendingDraftTimers.get(chatKey);
  if (existingTimer !== undefined) {
    clearTimeout(existingTimer);
  }
  pendingDraftWrites.set(chatKey, segments);
  const timer = setTimeout(() => {
    pendingDraftTimers.delete(chatKey);
    const latest = pendingDraftWrites.get(chatKey);
    pendingDraftWrites.delete(chatKey);
    if (latest && latest.length > 0) {
      writeDraftToStorageNow(chatKey, latest);
    }
  }, COMPOSER_DRAFT_DEBOUNCE_MS);
  pendingDraftTimers.set(chatKey, timer);
}

function syncComposerDraftsPersistence(
  prevDrafts: Record<string, ComposerSegment[]>,
  nextDrafts: Record<string, ComposerSegment[]>,
): void {
  if (prevDrafts === nextDrafts) return;
  const checkedKeys = new Set<string>();
  for (const [chatKey, nextSegs] of Object.entries(nextDrafts)) {
    checkedKeys.add(chatKey);
    const prevSegs = prevDrafts[chatKey];
    if (prevSegs === nextSegs) continue;
    scheduleComposerDraftPersist(chatKey, nextSegs);
  }
  for (const chatKey of Object.keys(prevDrafts)) {
    if (checkedKeys.has(chatKey)) continue;
    scheduleComposerDraftPersist(chatKey, undefined);
  }
}

function flushPendingComposerDrafts(): void {
  for (const timer of pendingDraftTimers.values()) {
    clearTimeout(timer);
  }
  pendingDraftTimers.clear();
  if (pendingDraftWrites.size === 0) return;
  for (const [chatKey, segments] of pendingDraftWrites.entries()) {
    writeDraftToStorageNow(chatKey, segments);
  }
  pendingDraftWrites.clear();
}

const STREAM_DROP_RETRY_DELAYS_MS = [0, 400, 1000, 2000, 3500, 5000] as const;
const TRANSIENT_STREAM_OFFLINE_MSG =
  'Connection interrupted — syncing automatically when back online';
const VISIBILITY_RESYNC_MIN_HIDDEN_MS = 2500;

type StreamDropReconcileOutcome = 'running' | 'settled' | 'unreachable';

const pendingStreamResyncChatIds = new Set<string>();
const transientStreamErrorByChat = new Map<string, string>();
let lastHiddenAtMs: number | null = null;
let resumeResyncInFlight = false;

function isTransientStreamDropError(err: unknown): boolean {
  if (err instanceof TypeError) return true;
  const msg = toErrorMessage(err).toLowerCase();
  return (
    msg.includes('error in input stream') ||
    msg.includes('network error') ||
    msg.includes('failed to fetch') ||
    msg.includes('load failed') ||
    msg.includes('network connection was lost') ||
    msg.includes('connection reset') ||
    msg.includes('err_network') ||
    msg.includes('body stream') ||
    msg.includes('incomplete chunked') ||
    msg.includes('premature close')
  );
}

function waitForRetryOrNetworkResume(delayMs: number, isCancelled: () => boolean): Promise<void> {
  if (delayMs <= 0 || isCancelled()) {
    return Promise.resolve();
  }
  return new Promise<void>((resolve) => {
    let settled = false;
    const finish = (): void => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      if (typeof window !== 'undefined') {
        window.removeEventListener('online', onOnline);
      }
      if (typeof document !== 'undefined') {
        document.removeEventListener('visibilitychange', onVisibility);
      }
      resolve();
    };
    const onOnline = (): void => finish();
    const onVisibility = (): void => {
      if (typeof document !== 'undefined' && document.visibilityState === 'visible') {
        finish();
      }
    };
    const timer = setTimeout(finish, delayMs);
    if (typeof window !== 'undefined') {
      window.addEventListener('online', onOnline);
    }
    if (typeof document !== 'undefined') {
      document.addEventListener('visibilitychange', onVisibility);
    }
  });
}

function clearTransientStreamError(chatId: string): void {
  const recorded = transientStreamErrorByChat.get(chatId);
  if (recorded === undefined) return;
  transientStreamErrorByChat.delete(chatId);
  setState((prev) => {
    if (prev.errorsByChat[chatId] !== recorded) return prev;
    return {
      ...prev,
      errorsByChat: withChatError(prev.errorsByChat, chatId, null),
    };
  });
}

function recordTransientStreamError(
  errorsByChat: Record<string, string> | undefined,
  chatId: string,
  message: string,
): Record<string, string> {
  transientStreamErrorByChat.set(chatId, message);
  return withChatError(errorsByChat, chatId, message);
}

async function resyncChatsAfterNetworkOrVisibilityResume(forceActiveRefresh: boolean): Promise<void> {
  if (isHmrDisposed || resumeResyncInFlight) return;
  const targets = new Set<string>();
  for (const id of pendingStreamResyncChatIds) {
    if (!deletedChatIds.has(id)) targets.add(id);
  }
  for (const id of transientStreamErrorByChat.keys()) {
    if (!deletedChatIds.has(id)) targets.add(id);
  }
  if (forceActiveRefresh) {
    for (const id of getViewedChatIds(state)) {
      if (!deletedChatIds.has(id)) targets.add(id);
    }
  } else {
    for (const id of Object.keys(state.liveStreamsByChat)) {
      if (!deletedChatIds.has(id) && !hasStreamControllers(id)) targets.add(id);
    }
  }
  if (targets.size === 0) return;

  resumeResyncInFlight = true;
  try {
    await Promise.all(
      Array.from(targets).map(async (chatId) => {
        if (isHmrDisposed || deletedChatIds.has(chatId)) {
          pendingStreamResyncChatIds.delete(chatId);
          transientStreamErrorByChat.delete(chatId);
          return;
        }
        const preFetchMessageIds = new Set((state.messagesByChat[chatId] ?? []).map((m) => m.id));
        const preFetchCompactionIds = new Set(
          (state.compactionsByChat[chatId] ?? []).map((c) => c.id),
        );
        try {
          const detail = await api.getChat(chatId);
          if (isHmrDisposed || deletedChatIds.has(chatId)) return;
          applyFetchedChatDetail(chatId, detail, {
            requireExistingChat: true,
            preFetchMessageIds,
            preFetchCompactionIds,
          });
          pendingStreamResyncChatIds.delete(chatId);
          clearTransientStreamError(chatId);
        } catch {
          // Keep queued in pendingStreamResyncChatIds for the next online/visibility event
        }
      }),
    );
  } finally {
    resumeResyncInFlight = false;
  }
}

function handleWindowOnline(): void {
  if (isHmrDisposed) return;
  void resyncChatsAfterNetworkOrVisibilityResume(true);
}

function handleDocumentVisibilityChange(): void {
  if (isHmrDisposed || typeof document === 'undefined') return;
  if (document.visibilityState === 'hidden') {
    lastHiddenAtMs = Date.now();
    return;
  }
  if (document.visibilityState === 'visible') {
    const hiddenMs = lastHiddenAtMs !== null ? Date.now() - lastHiddenAtMs : 0;
    lastHiddenAtMs = null;
    const forceActive =
      hiddenMs >= VISIBILITY_RESYNC_MIN_HIDDEN_MS ||
      pendingStreamResyncChatIds.size > 0 ||
      transientStreamErrorByChat.size > 0;
    if (forceActive) {
      void resyncChatsAfterNetworkOrVisibilityResume(true);
    }
  }
}

if (typeof window !== 'undefined') {
  window.addEventListener('beforeunload', flushPendingComposerDrafts);
  window.addEventListener('pagehide', flushPendingComposerDrafts);
  window.addEventListener('online', handleWindowOnline);
}
if (typeof document !== 'undefined') {
  document.addEventListener('visibilitychange', handleDocumentVisibilityChange);
}

const initialStoredSelection = readPersistedActiveChatSelection();
const initialStoredProjectId = readPersistedActiveProjectId();
const initialRightPanelTabsByRoot = readPersistedRightPanelTabsByRoot();
const initialActiveRightTabIdByRoot = readPersistedActiveRightTabByRoot(
  initialRightPanelTabsByRoot,
);
const initialActiveSubagentIdByRoot: Record<string, string | null> = {};
for (const [rootId, tabId] of Object.entries(initialActiveRightTabIdByRoot)) {
  initialActiveSubagentIdByRoot[rootId] = isChatRightTabId(tabId) ? tabId : null;
}
const initialComposerDrafts = readPersistedComposerDrafts();
const initialActiveChatId = initialStoredSelection ? initialStoredSelection : null;
const initialRightPanelOpen = readPersistedRightPanelOpen();
const initialViewedSideChatId = (() => {
  if (!initialActiveChatId || !initialRightPanelOpen) return null;
  const activeTabId = initialActiveRightTabIdByRoot[initialActiveChatId];
  if (!isChatRightTabId(activeTabId)) return null;
  const tab = (initialRightPanelTabsByRoot[initialActiveChatId] ?? []).find(
    (t) => t.id === activeTabId,
  );
  return tab?.kind === 'side_chat' ? activeTabId : null;
})();

let state: HarnessState = {
  providers: [],
  projects: [],
  activeProjectId: initialStoredProjectId,
  chats: [],
  activeChatId: initialActiveChatId,
  draftRuleProfile: null,
  draftRuleOverrides: null,
  subagentsByRoot: {},
  sideChatsByRoot: {},
  agentMessagesByRoot: {},
  tasksByChat: {},
  taskStateByChat: {},
  rightPanelOpen: initialRightPanelOpen,
  prompterEnabled: readPersistedPrompterEnabled(),
  prompterConfig: readPersistedPrompterConfig(),
  prompterSessionsByKey: {},
  rightPanelView: 'home',
  rightPanelTabsByRoot: initialRightPanelTabsByRoot,
  activeRightTabIdByRoot: initialActiveRightTabIdByRoot,
  activeSubagentIdByRoot: initialActiveSubagentIdByRoot,
  fileRevisionByPath: {},
  sideChatFocusSeq: 0,
  loadingSubagentMessages: false,
  messagesByChat: {},
  compactionsByChat: {},
  contextTokensByChat: {},
  queuedSteersByChat: {},
  liveStreamsByChat: {},
  pendingApprovalsByChat: {},
  unreadCompletedChatIds: readPersistedUnreadCompletedChats(
    initialActiveChatId,
    initialViewedSideChatId,
  ),
  agentActivityByChat: {},
  systemUpdateStatus: null,
  usageStatus: null,
  usageStatusReceivedAtMs: 0,
  urgentAlertError: null,
  backendRestarting: false,
  nativeSttSnapshot: null,
  composerDraftByChat: initialComposerDrafts,
  composerImagesByChat: {},
  terminals: [],
  loadingChats: false,
  loadingMessages: Boolean(initialStoredSelection),
  settingsOpen: false,
  error: null,
  errorsByChat: {},
};

const listeners = new Set<() => void>();
const streamControllers = new Map<string, Set<AbortController>>();
const compactControllers = new Map<string, AbortController>();
const prompterControllers = new Map<string, AbortController>();
const prompterRunSeqByKey = new Map<string, number>();
const pendingIdleDirectRunIds = new Map<string, number>();
const streamRunIds = new Map<string, number>();
const serverRunIds = new Map<string, string>();
const serverLastSeqs = new Map<string, number>();
const completedRunIds = new Set<string>();
const supersededRunIds = new Set<string>();
const pendingDoneByChat = new Map<string, PendingDoneInfo>();
const deletedChatIds = new Set<string>();
const pendingTitleWaiters = new Set<string>();
const inFlightRightTabLoads = new Map<string, number>();
const viewedChatLru = new Set<string>();
const unwatchedStubChatIds = new Set<string>();
const suppressedUnreadChatIds = new Set<string>();
const inFlightToolDetailLoads = new Map<string, Promise<void>>();

function hasStreamControllers(chatId: string): boolean {
  return (streamControllers.get(chatId)?.size ?? 0) > 0;
}

function addStreamController(chatId: string, controller: AbortController): void {
  let set = streamControllers.get(chatId);
  if (!set) {
    set = new Set<AbortController>();
    streamControllers.set(chatId, set);
  }
  set.add(controller);
}

function removeStreamController(chatId: string, controller: AbortController): void {
  const set = streamControllers.get(chatId);
  if (!set) return;
  set.delete(controller);
  if (set.size === 0) {
    streamControllers.delete(chatId);
    if (!isHmrDisposed) {
      setState((prev) => enforceMessagesCacheLru(prev));
    }
  }
}

function abortStreamControllers(chatId: string): void {
  const compactCtrl = compactControllers.get(chatId);
  if (compactCtrl) {
    compactCtrl.abort();
    compactControllers.delete(chatId);
  }
  const set = streamControllers.get(chatId);
  if (set) {
    for (const ctrl of set) {
      ctrl.abort();
    }
    streamControllers.delete(chatId);
  }
  pendingIdleDirectRunIds.delete(chatId);
  pendingDoneByChat.delete(chatId);
}

function markRunSuperseded(runId: string): void {
  if (!runId || supersededRunIds.has(runId)) return;
  supersededRunIds.add(runId);
  while (supersededRunIds.size > COMPLETED_RUN_IDS_LIMIT) {
    const oldest = supersededRunIds.values().next().value;
    if (oldest === undefined) break;
    supersededRunIds.delete(oldest);
  }
}

let nextRunId = 1;
let selectRequestSeq = 0;
let subagentSelectReqSeq = 0;
let creatingChat = false;
let rafId: number | null = null;
let notifyRafId: number | null = null;
let notifyTimeoutId: ReturnType<typeof setTimeout> | null = null;
let globalEventsController: AbortController | null = null;
let activeEventsSubscriberId: string | null = null;
let pendingConnectWatchKey = '';
let lastSyncedWatchKey = '';
let watchSyncReqSeq = 0;
let hasInitialized = false;
let hasLoadedAllSideChats = false;
let hasGlobalSyncOnce = false;
let activeInitPromise: Promise<void> | null = null;
let initQueuedAfterCurrent = false;
let isHmrDisposed = false;

function isMobileViewport(): boolean {
  return typeof window !== 'undefined' && typeof window.matchMedia === 'function'
    ? window.matchMedia(MOBILE_MEDIA_QUERY).matches
    : false;
}

function getViewedChatIds(s: HarnessState): string[] {
  const rootId = s.activeChatId;
  if (!rootId) return [];
  const result: string[] = [rootId];
  if (s.rightPanelOpen) {
    const tabs = s.rightPanelTabsByRoot[rootId];
    const activeTabId = s.activeRightTabIdByRoot[rootId];
    let rightChatId: string | null = null;
    if (isChatRightTabId(activeTabId)) {
      const matchedTab = tabs?.find((t) => t.id === activeTabId);
      if (!matchedTab || matchedTab.kind === 'side_chat' || matchedTab.kind === 'subagent') {
        rightChatId = matchedTab ? matchedTab.chatId : activeTabId;
      }
    } else if (activeTabId === undefined) {
      const fallbackSubId = s.activeSubagentIdByRoot[rootId];
      if (isChatRightTabId(fallbackSubId)) {
        rightChatId = fallbackSubId;
      }
    }
    if (rightChatId && rightChatId !== rootId && !deletedChatIds.has(rightChatId)) {
      result.push(rightChatId);
    }
  }
  return result;
}

function isChatViewed(s: HarnessState, chatId: string): boolean {
  const viewed = getViewedChatIds(s);
  return viewed[0] === chatId || viewed[1] === chatId;
}

function getCanonicalWatchKey(s: HarnessState): string {
  const ids = getViewedChatIds(s);
  if (ids.length <= 1) return ids[0] ?? '';
  return ids[0] < ids[1] ? `${ids[0]},${ids[1]}` : `${ids[1]},${ids[0]}`;
}

function touchViewedChat(chatId: string | null | undefined): void {
  if (!chatId || deletedChatIds.has(chatId)) return;
  viewedChatLru.delete(chatId);
  viewedChatLru.add(chatId);
}

for (const initialViewedId of getViewedChatIds(state)) {
  touchViewedChat(initialViewedId);
}

function getProtectedCachedChatIds(s: HarnessState): Set<string> {
  const protectedIds = new Set<string>();
  const rootId = s.activeChatId;
  if (rootId) {
    protectedIds.add(rootId);
    for (const tab of s.rightPanelTabsByRoot[rootId] ?? []) {
      if ((tab.kind === 'side_chat' || tab.kind === 'subagent') && tab.chatId) {
        protectedIds.add(tab.chatId);
      }
    }
    const activeTabId = s.activeRightTabIdByRoot[rootId];
    if (isChatRightTabId(activeTabId)) {
      protectedIds.add(activeTabId);
    }
    const activeSubId = s.activeSubagentIdByRoot[rootId];
    if (isChatRightTabId(activeSubId)) {
      protectedIds.add(activeSubId);
    }
  }
  for (const [id, controllers] of streamControllers) {
    if (controllers.size > 0) {
      protectedIds.add(id);
    }
  }
  return protectedIds;
}

function enforceMessagesCacheLru(s: HarnessState): HarnessState {
  const maxInactive = isMobileViewport()
    ? MAX_INACTIVE_CACHED_CHATS_MOBILE
    : MAX_INACTIVE_CACHED_CHATS_DESKTOP;
  const msgKeys = Object.keys(s.messagesByChat);
  const compKeys = Object.keys(s.compactionsByChat);
  if (msgKeys.length <= maxInactive && compKeys.length <= maxInactive) {
    return s;
  }

  const protectedIds = getProtectedCachedChatIds(s);
  const inactiveSet = new Set<string>();
  for (const id of msgKeys) {
    if (!protectedIds.has(id)) inactiveSet.add(id);
  }
  for (const id of compKeys) {
    if (!protectedIds.has(id)) inactiveSet.add(id);
  }
  if (inactiveSet.size <= maxInactive) {
    return s;
  }

  const toEvictCount = inactiveSet.size - maxInactive;
  const evictIds: string[] = [];

  for (const id of inactiveSet) {
    if (!viewedChatLru.has(id)) {
      evictIds.push(id);
      if (evictIds.length >= toEvictCount) break;
    }
  }
  if (evictIds.length < toEvictCount) {
    for (const id of viewedChatLru) {
      if (inactiveSet.has(id)) {
        evictIds.push(id);
        if (evictIds.length >= toEvictCount) break;
      }
    }
  }
  if (evictIds.length === 0) return s;

  let nextMessages = s.messagesByChat;
  let messagesCloned = false;
  let nextCompactions = s.compactionsByChat;
  let compactionsCloned = false;

  for (const id of evictIds) {
    viewedChatLru.delete(id);
    if (id in nextMessages) {
      if (!messagesCloned) {
        nextMessages = { ...nextMessages };
        messagesCloned = true;
      }
      delete nextMessages[id];
    }
    if (id in nextCompactions) {
      if (!compactionsCloned) {
        nextCompactions = { ...nextCompactions };
        compactionsCloned = true;
      }
      delete nextCompactions[id];
    }
  }

  if (!messagesCloned && !compactionsCloned) return s;
  return {
    ...s,
    messagesByChat: nextMessages,
    compactionsByChat: nextCompactions,
  };
}

function isHeavyStreamPayloadEvent(eventName?: string): boolean {
  return (
    eventName === 'thinking' ||
    eventName === 'content' ||
    eventName === 'tool_call_start' ||
    eventName === 'tool_call_result' ||
    eventName === 'step_reset' ||
    eventName === 'wakeup_block'
  );
}

function isNonStreamingTurnEvent(eventName?: string): boolean {
  return (
    eventName === 'done' ||
    eventName === 'error' ||
    eventName === 'context_usage' ||
    eventName === 'compacted' ||
    eventName === 'title_updated'
  );
}

function isSubagentViewed(prev: HarnessState, chatId: string): boolean {
  if (!prev.activeChatId) return false;
  return (
    prev.activeRightTabIdByRoot[prev.activeChatId] === chatId ||
    prev.activeSubagentIdByRoot[prev.activeChatId] === chatId
  );
}

function findChatOrSubagent(prev: HarnessState, chatId: string): ChatSummary | undefined {
  const rootMatch = prev.chats.find((c) => c.id === chatId);
  if (rootMatch) return rootMatch;
  for (const list of Object.values(prev.sideChatsByRoot)) {
    const sideMatch = list.find((s) => s.id === chatId);
    if (sideMatch) return sideMatch;
  }
  for (const list of Object.values(prev.subagentsByRoot)) {
    const subMatch = list.find((s) => s.id === chatId);
    if (subMatch) return subMatch;
  }
  return undefined;
}

function removeTabsAndPickActive(
  tabs: RightPanelTab[] | undefined,
  activeTabId: string | null | undefined,
  removedTabIds: Set<string>,
): { nextTabs: RightPanelTab[]; nextActiveTabId: string | null } {
  const currentTabs = tabs ?? [];
  if (currentTabs.length === 0) {
    return { nextTabs: [], nextActiveTabId: null };
  }
  const nextTabs = currentTabs.filter((t) => !removedTabIds.has(t.id));
  if (!activeTabId) {
    return { nextTabs, nextActiveTabId: null };
  }
  if (!removedTabIds.has(activeTabId)) {
    return { nextTabs, nextActiveTabId: activeTabId };
  }
  const oldIdx = currentTabs.findIndex((t) => t.id === activeTabId);
  for (let i = oldIdx - 1; i >= 0; i -= 1) {
    if (!removedTabIds.has(currentTabs[i].id)) {
      return { nextTabs, nextActiveTabId: currentTabs[i].id };
    }
  }
  for (let i = oldIdx + 1; i < currentTabs.length; i += 1) {
    if (!removedTabIds.has(currentTabs[i].id)) {
      return { nextTabs, nextActiveTabId: currentTabs[i].id };
    }
  }
  return { nextTabs, nextActiveTabId: null };
}

function updateSubagentStatusInMap(
  map: Record<string, ChatSummary[]>,
  chatId: string,
  status: 'idle' | 'generating',
  updatedAt?: string,
): Record<string, ChatSummary[]> {
  for (const [rootId, list] of Object.entries(map)) {
    const idx = list.findIndex((s) => s.id === chatId);
    if (idx !== -1) {
      const current = list[idx];
      const nextUpdatedAt = updatedAt ?? current.updated_at;
      if (current.status === status && current.updated_at === nextUpdatedAt) return map;
      const nextList = list.slice();
      nextList[idx] = { ...current, status, updated_at: nextUpdatedAt };
      return { ...map, [rootId]: nextList };
    }
  }
  return map;
}

function upsertSubagentInMap(
  map: Record<string, ChatSummary[]>,
  subagent: ChatSummary,
  isLiveStreaming: boolean,
): Record<string, ChatSummary[]> {
  const rootId = subagent.root_chat_id;
  if (!rootId) return map;
  const normalized: ChatSummary = isLiveStreaming
    ? { ...subagent, status: 'generating' }
    : subagent;
  const list = map[rootId] ?? [];
  const idx = list.findIndex((s) => s.id === normalized.id);
  if (idx === -1) {
    return { ...map, [rootId]: [...list, normalized] };
  }
  const nextList = list.slice();
  nextList[idx] = normalized;
  return { ...map, [rootId]: nextList };
}

function markRunCompleted(runId: string): void {
  if (!runId || completedRunIds.has(runId)) return;
  completedRunIds.add(runId);
  while (completedRunIds.size > COMPLETED_RUN_IDS_LIMIT) {
    const oldest = completedRunIds.values().next().value;
    if (oldest === undefined) break;
    completedRunIds.delete(oldest);
  }
}

function clearServerRunTracking(chatId: string, onlyRunId?: string): void {
  if (onlyRunId !== undefined && serverRunIds.get(chatId) !== onlyRunId) {
    return;
  }
  serverRunIds.delete(chatId);
  serverLastSeqs.delete(chatId);
  unwatchedStubChatIds.delete(chatId);
}

function notify(): void {
  if (isHmrDisposed) return;
  for (const listener of listeners) {
    listener();
  }
}

function cancelScheduledNotify(): void {
  if (notifyRafId !== null && typeof cancelAnimationFrame === 'function') {
    cancelAnimationFrame(notifyRafId);
    notifyRafId = null;
  }
  if (notifyTimeoutId !== null) {
    clearTimeout(notifyTimeoutId);
    notifyTimeoutId = null;
  }
}

function flushScheduledNotify(): void {
  cancelScheduledNotify();
  notify();
}

function scheduleBatchedNotify(): void {
  if (isHmrDisposed) return;
  const isHidden = typeof document !== 'undefined' && document.hidden;
  if (isHidden || typeof requestAnimationFrame !== 'function') {
    if (notifyTimeoutId === null) {
      notifyTimeoutId = setTimeout(flushScheduledNotify, BACKGROUND_NOTIFY_FALLBACK_MS);
    }
    return;
  }
  if (notifyRafId === null) {
    notifyRafId = requestAnimationFrame(flushScheduledNotify);
  }
}

function hasSameRecordKeys(
  a: Record<string, unknown>,
  b: Record<string, unknown>,
): boolean {
  if (a === b) return true;
  const keysA = Object.keys(a);
  const keysB = Object.keys(b);
  if (keysA.length !== keysB.length) return false;
  for (let i = 0; i < keysA.length; i++) {
    if (!(keysA[i] in b)) return false;
  }
  return true;
}

export function getActiveViewedSideChatId(s: HarnessState): string | null {
  const rootId = s.activeChatId;
  if (!rootId || !s.rightPanelOpen) {
    return null;
  }
  const activeTabId = s.activeRightTabIdByRoot[rootId];
  if (!isChatRightTabId(activeTabId)) {
    return null;
  }
  const sides = s.sideChatsByRoot[rootId];
  if (sides && sides.some((sc) => sc.id === activeTabId)) {
    return activeTabId;
  }
  const tabs = s.rightPanelTabsByRoot[rootId];
  const tab = tabs?.find((t) => t.id === activeTabId);
  if (tab?.kind === 'side_chat') {
    return activeTabId;
  }
  return null;
}

export function collectLiveSidebarChatIds(s: HarnessState): Set<string> {
  const ids = new Set<string>();
  for (let i = 0; i < s.chats.length; i++) {
    const chat = s.chats[i];
    if (Boolean(s.liveStreamsByChat[chat.id]) || chat.status === 'generating') {
      ids.add(chat.id);
    }
  }

  const sideIdsByRoot = new Map<string, Set<string>>();
  for (const [rootId, sides] of Object.entries(s.sideChatsByRoot)) {
    if (sides.length === 0) continue;
    const set = new Set<string>();
    for (let i = 0; i < sides.length; i++) {
      const sc = sides[i];
      set.add(sc.id);
      if (Boolean(s.liveStreamsByChat[sc.id]) || sc.status === 'generating') {
        ids.add(sc.id);
      }
    }
    sideIdsByRoot.set(rootId, set);
  }

  // Attribute each running subagent to either its ancestor /btw side chat or the root chat.
  for (const [rootId, subs] of Object.entries(s.subagentsByRoot)) {
    if (subs.length === 0) continue;
    const sideIds = sideIdsByRoot.get(rootId);
    let parentById: Map<string, string | null> | null = null;

    for (let i = 0; i < subs.length; i++) {
      const sub = subs[i];
      if (!s.liveStreamsByChat[sub.id] && sub.status !== 'generating') continue;

      if (!sideIds || sideIds.size === 0) {
        ids.add(rootId);
        break;
      }

      if (!parentById) {
        parentById = new Map();
        for (let j = 0; j < subs.length; j++) {
          parentById.set(subs[j].id, subs[j].parent_chat_id ?? null);
        }
      }

      let cur: string | null = sub.parent_chat_id ?? null;
      let ownerId = rootId;
      for (let depth = 0; depth <= subs.length && cur; depth++) {
        if (sideIds.has(cur)) {
          ownerId = cur;
          break;
        }
        if (cur === rootId || !parentById.has(cur)) {
          break;
        }
        cur = parentById.get(cur) ?? null;
      }
      ids.add(ownerId);
    }
  }

  return ids;
}

function suppressUnreadForChat(chatId: string): void {
  const target = findChatOrSubagent(state, chatId);
  if (!target || !target.parent_chat_id || target.is_side_chat) {
    suppressedUnreadChatIds.add(chatId);
  }
}

function reconcileUnreadCompletedChats(
  prev: HarnessState,
  next: HarnessState,
): Record<string, true> {
  const prevViewedSideChatId = getActiveViewedSideChatId(prev);
  const nextViewedSideChatId = getActiveViewedSideChatId(next);
  const liveKeysChanged = !hasSameRecordKeys(prev.liveStreamsByChat, next.liveStreamsByChat);
  if (
    prev.activeChatId === next.activeChatId &&
    prevViewedSideChatId === nextViewedSideChatId &&
    prev.chats === next.chats &&
    prev.subagentsByRoot === next.subagentsByRoot &&
    prev.sideChatsByRoot === next.sideChatsByRoot &&
    !liveKeysChanged
  ) {
    return next.unreadCompletedChatIds;
  }

  let nextUnread = next.unreadCompletedChatIds;
  let cloned = false;
  const ensureClone = () => {
    if (!cloned) {
      nextUnread = { ...nextUnread };
      cloned = true;
    }
  };
  const markUnread = (id: string) => {
    if (nextUnread[id]) return;
    ensureClone();
    nextUnread[id] = true;
  };
  const clearUnread = (id: string) => {
    if (!nextUnread[id]) return;
    ensureClone();
    delete nextUnread[id];
  };

  if (next.activeChatId) {
    clearUnread(next.activeChatId);
  }
  if (nextViewedSideChatId) {
    clearUnread(nextViewedSideChatId);
  }

  const shouldPruneRemovedChats =
    (prev.chats !== next.chats || prev.sideChatsByRoot !== next.sideChatsByRoot) &&
    (prev.chats.length > 0 || (prev.loadingChats && !next.loadingChats));
  if (shouldPruneRemovedChats) {
    const validChatIds = new Set(next.chats.map((c) => c.id));
    for (const sides of Object.values(next.sideChatsByRoot)) {
      for (let i = 0; i < sides.length; i++) {
        validChatIds.add(sides[i].id);
      }
    }
    for (const id of Object.keys(nextUnread)) {
      if (!validChatIds.has(id) && (hasLoadedAllSideChats || deletedChatIds.has(id))) {
        clearUnread(id);
      }
    }
  }

  const prevLiveIds = collectLiveSidebarChatIds(prev);
  const nextLiveIds = collectLiveSidebarChatIds(next);

  for (let i = 0; i < next.chats.length; i++) {
    const chatId = next.chats[i].id;
    const wasLive = prevLiveIds.has(chatId);
    const isLive = nextLiveIds.has(chatId);
    if (isLive) {
      if (!wasLive) {
        suppressedUnreadChatIds.delete(chatId);
      }
      clearUnread(chatId);
    } else if (wasLive) {
      if (suppressedUnreadChatIds.delete(chatId)) {
        continue;
      }
      if (next.activeChatId !== chatId) {
        markUnread(chatId);
      }
    }
  }

  for (const sides of Object.values(next.sideChatsByRoot)) {
    for (let i = 0; i < sides.length; i++) {
      const sideId = sides[i].id;
      const wasLive = prevLiveIds.has(sideId);
      const isLive = nextLiveIds.has(sideId);
      if (isLive) {
        if (!wasLive) {
          suppressedUnreadChatIds.delete(sideId);
        }
        clearUnread(sideId);
      } else if (wasLive) {
        if (suppressedUnreadChatIds.delete(sideId)) {
          continue;
        }
        if (nextViewedSideChatId !== sideId) {
          markUnread(sideId);
        }
      }
    }
  }

  return nextUnread;
}

function commitStateUpdate(updater: (prev: HarnessState) => HarnessState): boolean {
  if (isHmrDisposed) return false;
  const prevState = state;
  let next = updater(prevState);
  if (next === prevState) return false;

  const prevWatchKey = getCanonicalWatchKey(prevState);
  const nextWatchKey = getCanonicalWatchKey(next);
  if (nextWatchKey !== prevWatchKey) {
    for (const id of getViewedChatIds(next)) {
      touchViewedChat(id);
    }
  }
  if (
    next.messagesByChat !== prevState.messagesByChat ||
    next.compactionsByChat !== prevState.compactionsByChat ||
    next.activeChatId !== prevState.activeChatId ||
    next.rightPanelTabsByRoot !== prevState.rightPanelTabsByRoot ||
    next.activeRightTabIdByRoot !== prevState.activeRightTabIdByRoot
  ) {
    next = enforceMessagesCacheLru(next);
  }

  const nextUnread = reconcileUnreadCompletedChats(prevState, next);
  if (nextUnread !== next.unreadCompletedChatIds) {
    next = {
      ...next,
      unreadCompletedChatIds: nextUnread,
    };
  }

  state = next;

  if (next.activeChatId !== prevState.activeChatId) {
    persistActiveChatId(next.activeChatId);
  }
  if (next.activeProjectId !== prevState.activeProjectId) {
    persistActiveProjectId(next.activeProjectId);
  }
  if (next.unreadCompletedChatIds !== prevState.unreadCompletedChatIds) {
    persistUnreadCompletedChats(next.unreadCompletedChatIds);
  }
  if (next.rightPanelOpen !== prevState.rightPanelOpen) {
    persistRightPanelOpen(next.rightPanelOpen);
  }
  if (next.prompterEnabled !== prevState.prompterEnabled) {
    persistPrompterEnabled(next.prompterEnabled);
  }
  if (next.prompterConfig !== prevState.prompterConfig) {
    persistPrompterConfig(next.prompterConfig);
  }
  if (next.rightPanelTabsByRoot !== prevState.rightPanelTabsByRoot) {
    persistRightPanelTabsByRoot(next.rightPanelTabsByRoot);
  }
  if (next.activeRightTabIdByRoot !== prevState.activeRightTabIdByRoot) {
    persistActiveRightTabByRoot(next.activeRightTabIdByRoot);
  }
  if (next.composerDraftByChat !== prevState.composerDraftByChat) {
    syncComposerDraftsPersistence(prevState.composerDraftByChat, next.composerDraftByChat);
  }
  if (nextWatchKey !== prevWatchKey && activeEventsSubscriberId !== null) {
    void syncWatchedChatsWithBackend();
  }
  return true;
}

function setState(updater: (prev: HarnessState) => HarnessState): void {
  const changed = commitStateUpdate(updater);
  if (!changed && notifyRafId === null && notifyTimeoutId === null) return;
  cancelScheduledNotify();
  notify();
}

function setStateBatched(updater: (prev: HarnessState) => HarnessState): void {
  if (!commitStateUpdate(updater)) return;
  scheduleBatchedNotify();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

function getSnapshot(): HarnessState {
  return state;
}

function toErrorMessage(err: unknown): string {
  if (err instanceof Error && err.message) return err.message;
  if (typeof err === 'string' && err) return err;
  return 'Unexpected error';
}

function isAbortError(err: unknown): boolean {
  return err instanceof DOMException && err.name === 'AbortError';
}

function withChatError(
  errorsByChat: Record<string, string> | undefined,
  chatId: string | null | undefined,
  error: string | null,
): Record<string, string> {
  const current = errorsByChat ?? {};
  if (!chatId) return current;
  if (error === null || error === '') {
    if (!(chatId in current)) return current;
    const next = { ...current };
    delete next[chatId];
    return next;
  }
  if (current[chatId] === error) return current;
  return { ...current, [chatId]: error };
}

function withoutChatErrors(
  errorsByChat: Record<string, string> | undefined,
  chatIds: Iterable<string>,
): Record<string, string> {
  const current = errorsByChat ?? {};
  let next: Record<string, string> | null = null;
  for (const id of chatIds) {
    if (id in current) {
      if (!next) next = { ...current };
      delete next[id];
    }
  }
  return next ?? current;
}

function withRestoredComposerDraftIfEmpty(
  prev: HarnessState,
  chatKey: string,
  segments: ComposerSegment[],
  images: ComposerImage[] = [],
): Pick<HarnessState, 'composerDraftByChat' | 'composerImagesByChat'> {
  const normalized = normalizeComposerSegments(segments);
  const canRestore =
    (prev.composerDraftByChat[chatKey]?.length ?? 0) === 0 &&
    (prev.composerImagesByChat[chatKey]?.length ?? 0) === 0 &&
    (normalized.length > 0 || images.length > 0);
  if (!canRestore) {
    return {
      composerDraftByChat: prev.composerDraftByChat,
      composerImagesByChat: prev.composerImagesByChat,
    };
  }
  return {
    composerDraftByChat:
      normalized.length > 0
        ? { ...prev.composerDraftByChat, [chatKey]: normalized }
        : prev.composerDraftByChat,
    composerImagesByChat:
      images.length > 0
        ? { ...prev.composerImagesByChat, [chatKey]: images }
        : prev.composerImagesByChat,
  };
}

function createInitialLiveStream(now: number): LiveStreamState {
  return {
    activeStage: 'building_prompt',
    stageStartedAtMs: now,
    totalStartedAtMs: now,
    completedStages: [],
    targetThinking: '',
    displayedThinking: '',
    targetContent: '',
    displayedContent: '',
    blocks: [],
    fileChanges: [],
    isFinishing: false,
  };
}

function convertSnapshotBlocks(blocks: TurnBlock[]): LiveTurnBlock[] {
  return blocks.map((block) => {
    if (block.type === 'thinking' || block.type === 'content') {
      return {
        type: block.type,
        targetContent: block.content,
        displayedContent: block.content,
      };
    }
    if (block.type === 'wakeup') {
      return {
        type: 'wakeup',
        wakeup_source: block.wakeup_source,
        content: block.content,
      };
    }
    if (block.type === 'retry') {
      return {
        type: 'retry',
        attempt: block.attempt,
        max_attempts: block.max_attempts ?? null,
        delay_ms: block.delay_ms,
        reason: block.reason,
        detail: block.detail ?? null,
      };
    }
    return {
      type: 'tool_call',
      id: block.id,
      name: block.name,
      summary: block.summary,
      arguments: block.arguments,
      result: block.result ?? null,
      is_error: block.is_error,
      duration_ms: block.duration_ms ?? null,
      image: block.image ?? null,
      ...(block.images && block.images.length > 0 ? { images: block.images } : {}),
      ...(block.truncated !== undefined ? { truncated: block.truncated } : {}),
    };
  });
}

function createLiveStreamFromSnapshot(
  snapshot: LiveTurnSnapshot,
  nowWallMs: number,
  _existing?: LiveStreamState,
): LiveStreamState {
  return {
    activeStage: snapshot.active_stage,
    stageStartedAtMs: Math.max(0, nowWallMs - snapshot.stage_elapsed_ms),
    totalStartedAtMs: Math.max(0, nowWallMs - snapshot.total_elapsed_ms),
    completedStages: snapshot.completed_stages,
    targetThinking: snapshot.thinking,
    displayedThinking: snapshot.thinking,
    targetContent: snapshot.content,
    displayedContent: snapshot.content,
    blocks: convertSnapshotBlocks(snapshot.blocks),
    fileChanges: snapshot.file_changes ?? [],
    isFinishing: false,
    ...(snapshot.pending_approvals ? { pending_approvals: snapshot.pending_approvals } : {}),
  };
}

function setChatPendingApprovals(
  map: Record<string, PendingApprovalInfo[]>,
  chatId: string,
  approvals: PendingApprovalInfo[] | undefined,
): Record<string, PendingApprovalInfo[]> {
  if (!approvals || approvals.length === 0) {
    if (!(chatId in map)) return map;
    const next = { ...map };
    delete next[chatId];
    return next;
  }
  const seen = new Set<string>();
  const deduped: PendingApprovalInfo[] = [];
  for (const item of approvals) {
    if (!item?.tool_call_id || seen.has(item.tool_call_id)) continue;
    seen.add(item.tool_call_id);
    deduped.push(item);
  }
  if (deduped.length === 0) {
    if (!(chatId in map)) return map;
    const next = { ...map };
    delete next[chatId];
    return next;
  }
  const existing = map[chatId];
  if (
    existing &&
    existing.length === deduped.length &&
    existing.every(
      (a, i) =>
        a.tool_call_id === deduped[i].tool_call_id &&
        a.command === deduped[i].command &&
        a.action === deduped[i].action,
    )
  ) {
    return map;
  }
  return {
    ...map,
    [chatId]: deduped,
  };
}

function upsertPendingApproval(
  map: Record<string, PendingApprovalInfo[]>,
  approval: PendingApprovalInfo,
): Record<string, PendingApprovalInfo[]> {
  const chatId = approval.chat_id;
  if (!chatId || !approval.tool_call_id) return map;
  const existing = map[chatId] ?? [];
  const idx = existing.findIndex((item) => item.tool_call_id === approval.tool_call_id);
  const nextList =
    idx >= 0
      ? existing.map((item, i) => (i === idx ? approval : item))
      : [...existing, approval];
  return {
    ...map,
    [chatId]: nextList,
  };
}

function removePendingApproval(
  map: Record<string, PendingApprovalInfo[]>,
  chatId: string,
  toolCallId: string,
): Record<string, PendingApprovalInfo[]> {
  const existing = map[chatId];
  if (!existing || existing.length === 0) return map;
  const nextList = existing.filter((item) => item.tool_call_id !== toolCallId);
  if (nextList.length === existing.length) return map;
  const next = { ...map };
  if (nextList.length === 0) {
    delete next[chatId];
  } else {
    next[chatId] = nextList;
  }
  return next;
}

function clearChatPendingApprovals(
  map: Record<string, PendingApprovalInfo[]>,
  chatId: string,
): Record<string, PendingApprovalInfo[]> {
  if (!(chatId in map)) return map;
  const next = { ...map };
  delete next[chatId];
  return next;
}

function clearChatsPendingApprovals(
  map: Record<string, PendingApprovalInfo[]>,
  chatIds: Iterable<string>,
): Record<string, PendingApprovalInfo[]> {
  let next: Record<string, PendingApprovalInfo[]> | null = null;
  for (const chatId of chatIds) {
    if (chatId in (next ?? map)) {
      if (!next) next = { ...map };
      delete next[chatId];
    }
  }
  return next ?? map;
}

function appendLiveTextBlock(
  blocks: LiveTurnBlock[],
  kind: 'thinking' | 'content',
  delta: string,
  snapImmediately = false,
): LiveTurnBlock[] {
  const last = blocks[blocks.length - 1];
  if (last && last.type === kind) {
    const nextTarget = last.targetContent + delta;
    const next = blocks.slice();
    next[next.length - 1] = {
      ...last,
      targetContent: nextTarget,
      ...(snapImmediately ? { displayedContent: nextTarget } : {}),
    };
    return next;
  }
  return [
    ...blocks,
    {
      type: kind,
      targetContent: delta,
      displayedContent: snapImmediately ? delta : '',
    },
  ];
}

function upsertToolCallStart(
  blocks: LiveTurnBlock[],
  payload: SseToolCallStartPayload,
): LiveTurnBlock[] {
  const idx = blocks.findIndex((b) => b.type === 'tool_call' && b.id === payload.id);
  const block: LiveTurnBlock = {
    type: 'tool_call',
    id: payload.id,
    name: payload.name,
    summary: payload.summary,
    arguments: payload.arguments,
    result: null,
    is_error: false,
    duration_ms: null,
    image: null,
  };
  if (idx !== -1) {
    const next = blocks.slice();
    next[idx] = block;
    return next;
  }
  return [...blocks, block];
}

function applyToolCallResult(
  blocks: LiveTurnBlock[],
  payload: SseToolCallResultPayload,
): LiveTurnBlock[] {
  let changed = false;
  const next = blocks.map((b) => {
    if (b.type !== 'tool_call' || b.id !== payload.id) return b;
    changed = true;
    return {
      ...b,
      result: payload.result,
      is_error: payload.is_error,
      duration_ms: payload.duration_ms,
      image: payload.image ?? null,
      ...(payload.images && payload.images.length > 0 ? { images: payload.images } : {}),
    };
  });
  return changed ? next : blocks;
}

function advanceText(target: string, currentLen: number, step: number): string {
  let nextLen = Math.min(target.length, currentLen + step);
  if (nextLen < target.length && nextLen > 0) {
    const code = target.charCodeAt(nextLen - 1);
    if (code >= 0xd800 && code <= 0xdbff) {
      nextLen += 1;
    }
  }
  return target.slice(0, nextLen);
}

function computeStep(remaining: number, isFinishing: boolean): number {
  if (remaining <= 0) return 0;
  if (isFinishing) {
    return Math.max(4, Math.ceil(remaining / 6));
  }
  return Math.max(MIN_CHARS_PER_FRAME, Math.ceil(remaining / 8));
}

function isStreamCaughtUp(stream: LiveStreamState): boolean {
  if (
    stream.displayedThinking.length < stream.targetThinking.length ||
    stream.displayedContent.length < stream.targetContent.length
  ) {
    return false;
  }
  for (const block of stream.blocks) {
    if (
      (block.type === 'thinking' || block.type === 'content') &&
      block.displayedContent.length < block.targetContent.length
    ) {
      return false;
    }
  }
  return true;
}

function appendUniqueMessage(existing: Message[] | undefined, msg: Message): Message[] {
  const list = existing ?? [];
  if (list.some((m) => m.id === msg.id)) {
    return list.map((m) => (m.id === msg.id ? msg : m));
  }
  if (list.length === 0 || list[list.length - 1].seq <= msg.seq) {
    return [...list, msg];
  }
  const next = [...list, msg];
  next.sort((a, b) => a.seq - b.seq);
  return next;
}

function appendUniqueCompaction(
  existing: Compaction[] | undefined,
  compaction: Compaction,
): Compaction[] {
  const list = existing ?? [];
  const next = list.some((c) => c.id === compaction.id)
    ? list.map((c) => (c.id === compaction.id ? { ...c, ...compaction } : c))
    : [...list, compaction];
  next.sort((a, b) => {
    if (a.after_seq !== b.after_seq) return a.after_seq - b.after_seq;
    const aIdx = a.after_block_idx ?? Number.MAX_SAFE_INTEGER;
    const bIdx = b.after_block_idx ?? Number.MAX_SAFE_INTEGER;
    if (aIdx !== bIdx) return aIdx - bIdx;
    return a.created_at.localeCompare(b.created_at);
  });
  return next;
}

function applyContextUsageToChatMap(
  map: Record<string, ChatSummary[]>,
  chatId: string,
  tokens: number,
): Record<string, ChatSummary[]> {
  for (const [rootId, list] of Object.entries(map)) {
    const idx = list.findIndex((s) => s.id === chatId);
    if (idx !== -1) {
      if (list[idx].context_tokens === tokens) return map;
      const nextList = list.slice();
      nextList[idx] = { ...list[idx], context_tokens: tokens };
      return { ...map, [rootId]: nextList };
    }
  }
  return map;
}

function applyContextUsageEvent(chatId: string, data: unknown): void {
  if (!chatId || deletedChatIds.has(chatId) || !isRecord(data)) return;
  const rawTokens = data.context_tokens;
  if (typeof rawTokens !== 'number' || !Number.isFinite(rawTokens)) return;
  const tokens = Math.max(0, Math.round(rawTokens));
  setStateBatched((prev) => {
    const prevTokens = prev.contextTokensByChat[chatId];
    const nextChats = prev.chats.some((c) => c.id === chatId && c.context_tokens !== tokens)
      ? prev.chats.map((c) => (c.id === chatId ? { ...c, context_tokens: tokens } : c))
      : prev.chats;
    const nextSubs = applyContextUsageToChatMap(prev.subagentsByRoot, chatId, tokens);
    const nextSides = applyContextUsageToChatMap(prev.sideChatsByRoot, chatId, tokens);
    if (
      prevTokens === tokens &&
      nextChats === prev.chats &&
      nextSubs === prev.subagentsByRoot &&
      nextSides === prev.sideChatsByRoot
    ) {
      return prev;
    }
    return {
      ...prev,
      chats: nextChats,
      subagentsByRoot: nextSubs,
      sideChatsByRoot: nextSides,
      contextTokensByChat:
        prevTokens === tokens
          ? prev.contextTokensByChat
          : { ...prev.contextTokensByChat, [chatId]: tokens },
    };
  });
}

function applyCompactedEvent(chatId: string, data: unknown): void {
  if (!chatId || deletedChatIds.has(chatId) || !isRecord(data)) return;
  const rawCompaction = isRecord(data.compaction) ? data.compaction : data;
  const compaction =
    isRecord(rawCompaction) && typeof rawCompaction.id === 'string'
      ? (rawCompaction as unknown as Compaction)
      : null;
  const targetChatId =
    compaction && typeof compaction.chat_id === 'string' && compaction.chat_id.length > 0
      ? compaction.chat_id
      : typeof data.chat_id === 'string' && data.chat_id.length > 0
        ? data.chat_id
        : chatId;
  if (!targetChatId || deletedChatIds.has(targetChatId)) return;
  const rawTokens =
    typeof data.context_tokens === 'number' && Number.isFinite(data.context_tokens)
      ? data.context_tokens
      : compaction && typeof compaction.tokens_after === 'number' && Number.isFinite(compaction.tokens_after)
        ? compaction.tokens_after
        : undefined;
  const tokens = rawTokens !== undefined ? Math.max(0, Math.round(rawTokens)) : undefined;

  if (!compaction && tokens === undefined) return;

  setState((prev) => {
    const nextCompactions = compaction
      ? {
          ...prev.compactionsByChat,
          [targetChatId]: appendUniqueCompaction(prev.compactionsByChat[targetChatId], compaction),
        }
      : prev.compactionsByChat;
    const nextTokensMap =
      tokens !== undefined && prev.contextTokensByChat[targetChatId] !== tokens
        ? { ...prev.contextTokensByChat, [targetChatId]: tokens }
        : prev.contextTokensByChat;
    const nextChats =
      tokens !== undefined &&
      prev.chats.some((c) => c.id === targetChatId && c.context_tokens !== tokens)
        ? prev.chats.map((c) => (c.id === targetChatId ? { ...c, context_tokens: tokens } : c))
        : prev.chats;
    const nextSubs =
      tokens !== undefined
        ? applyContextUsageToChatMap(prev.subagentsByRoot, targetChatId, tokens)
        : prev.subagentsByRoot;
    const nextSides =
      tokens !== undefined
        ? applyContextUsageToChatMap(prev.sideChatsByRoot, targetChatId, tokens)
        : prev.sideChatsByRoot;

    return {
      ...prev,
      chats: nextChats,
      subagentsByRoot: nextSubs,
      sideChatsByRoot: nextSides,
      compactionsByChat: nextCompactions,
      contextTokensByChat: nextTokensMap,
    };
  });
}

function appendUniqueAgentMessage(
  existing: AgentMessage[] | undefined,
  edge: AgentMessage,
): AgentMessage[] {
  const list = existing ?? [];
  if (list.some((e) => e.id === edge.id)) {
    return list;
  }
  return [...list, edge];
}

function moveChatToTop(
  chats: ChatSummary[],
  chatId: string,
  patch: Partial<ChatSummary>,
): ChatSummary[] {
  let updated: ChatSummary | null = null;
  const rest: ChatSummary[] = [];
  for (const chat of chats) {
    if (chat.id === chatId) {
      updated = { ...chat, ...patch };
    } else {
      rest.push(chat);
    }
  }
  return updated ? [updated, ...rest] : chats;
}

function touchAgentActivity(
  map: Record<string, { lastActivityAtMs: number; queued: boolean }>,
  chatId: string,
  nowMs: number,
  queued = false,
): Record<string, { lastActivityAtMs: number; queued: boolean }> {
  const existing = map[chatId];
  if (existing && existing.queued === queued && nowMs - existing.lastActivityAtMs < 1000) {
    return map;
  }
  return {
    ...map,
    [chatId]: { lastActivityAtMs: nowMs, queued },
  };
}

function clearAgentActivity(
  map: Record<string, { lastActivityAtMs: number; queued: boolean }>,
  chatId: string,
): Record<string, { lastActivityAtMs: number; queued: boolean }> {
  if (!(chatId in map)) return map;
  const next = { ...map };
  delete next[chatId];
  return next;
}

function bumpFileRevisions(
  prev: Record<string, number>,
  paths: string[],
): Record<string, number> {
  if (paths.length === 0) return prev;
  let next: Record<string, number> | null = null;
  const seenKeys = new Set<string>();
  for (const rawPath of paths) {
    const key = normalizeFilePathKey(rawPath);
    if (!key || seenKeys.has(key)) continue;
    seenKeys.add(key);
    if (!next) next = { ...prev };
    next[key] = (next[key] ?? 0) + 1;
  }
  return next ?? prev;
}

function applyTurnFileChangesToMessages(
  messages: Message[] | undefined,
  turnSeq: number,
  fileChanges: FileChange[],
): Message[] | undefined {
  if (!messages || messages.length === 0) return messages;
  const userIdx = messages.findIndex((m) => m.role === 'user' && m.seq === turnSeq);
  if (userIdx === -1) return messages;
  let targetIdx = -1;
  for (let i = userIdx + 1; i < messages.length; i += 1) {
    const msg = messages[i];
    if (msg.role === 'user') break;
    if (msg.role === 'assistant') {
      targetIdx = i;
    }
  }
  if (targetIdx === -1) return messages;
  const next = messages.slice();
  next[targetIdx] = {
    ...messages[targetIdx],
    file_changes: fileChanges,
  };
  return next;
}

function applyCompletedStream(
  prev: HarnessState,
  chatId: string,
  message: Message | null,
): HarnessState {
  const prevLive = prev.liveStreamsByChat[chatId];
  const finalizedMessage =
    message &&
    message.file_changes === undefined &&
    prevLive &&
    prevLive.fileChanges.length > 0
      ? { ...message, file_changes: prevLive.fileChanges }
      : message;
  const hasQueuedNextTurn =
    hasStreamControllers(chatId) && (prev.queuedSteersByChat[chatId]?.length ?? 0) > 0;
  const nextLive = { ...prev.liveStreamsByChat };
  if (hasQueuedNextTurn) {
    nextLive[chatId] = createInitialLiveStream(Date.now());
  } else {
    delete nextLive[chatId];
  }

  const canAppendMessage =
    prev.messagesByChat[chatId] !== undefined ||
    prev.activeChatId === chatId ||
    isSubagentViewed(prev, chatId);
  const nextMessagesByChat =
    finalizedMessage && canAppendMessage
      ? {
          ...prev.messagesByChat,
          [chatId]: appendUniqueMessage(prev.messagesByChat[chatId], finalizedMessage),
        }
      : prev.messagesByChat;

  const nextStatus: 'idle' | 'generating' = hasQueuedNextTurn ? 'generating' : 'idle';

  const completedUpdatedAt = message?.created_at ?? new Date().toISOString();
  const currentChat = prev.chats.find((c) => c.id === chatId);
  const nextChats = currentChat
    ? moveChatToTop(prev.chats, chatId, {
        status: nextStatus,
        updated_at: message?.created_at ?? currentChat.updated_at ?? completedUpdatedAt,
      })
    : prev.chats;

  const nextSubagents = updateSubagentStatusInMap(prev.subagentsByRoot, chatId, nextStatus);
  const nextSideChats = updateSubagentStatusInMap(
    prev.sideChatsByRoot,
    chatId,
    nextStatus,
    completedUpdatedAt,
  );

  return {
    ...prev,
    chats: nextChats,
    subagentsByRoot: nextSubagents,
    sideChatsByRoot: nextSideChats,
    messagesByChat: nextMessagesByChat,
    liveStreamsByChat: nextLive,
    pendingApprovalsByChat: clearChatPendingApprovals(prev.pendingApprovalsByChat, chatId),
    agentActivityByChat: hasQueuedNextTurn
      ? touchAgentActivity(prev.agentActivityByChat, chatId, Date.now(), false)
      : clearAgentActivity(prev.agentActivityByChat, chatId),
  };
}

function ensureAnimationLoop(): void {
  if (rafId !== null) return;
  rafId = requestAnimationFrame(tickAnimations);
}

function advanceLiveBlocks(
  blocks: LiveTurnBlock[],
  isFinishing: boolean,
  forceSnap: boolean,
): { nextBlocks: LiveTurnBlock[]; changed: boolean; caughtUp: boolean } {
  let changed = false;
  let caughtUp = true;
  let nextBlocks = blocks;

  for (let i = 0; i < blocks.length; i++) {
    const block = blocks[i];
    if (block.type !== 'thinking' && block.type !== 'content') continue;

    const rem = block.targetContent.length - block.displayedContent.length;
    if (rem <= 0) continue;

    const nextDisplayed = forceSnap
      ? block.targetContent
      : advanceText(
          block.targetContent,
          block.displayedContent.length,
          computeStep(rem, isFinishing),
        );

    if (nextDisplayed !== block.displayedContent) {
      if (!changed) {
        nextBlocks = blocks.slice();
        changed = true;
      }
      nextBlocks[i] = { ...block, displayedContent: nextDisplayed };
    }

    if (nextDisplayed.length < block.targetContent.length) {
      caughtUp = false;
    }
  }

  return { nextBlocks, changed, caughtUp };
}

function tickAnimations(now: number): void {
  rafId = null;

  const liveEntries = Object.entries(state.liveStreamsByChat);
  if (liveEntries.length === 0) return;

  const isMobile = isMobileViewport();
  let needsMoreFrames = false;
  const backfillChatIds: string[] = [];

  setState((prev) => {
    const viewedSet = new Set(getViewedChatIds(prev));
    let nextState = prev;
    let liveMap = prev.liveStreamsByChat;
    let liveMapCloned = false;

    for (const [chatId, stream] of Object.entries(prev.liveStreamsByChat)) {
      const pending = pendingDoneByChat.get(chatId);
      if (stream.isFinishing && (!pending || pending.runId !== streamRunIds.get(chatId))) {
        pendingDoneByChat.delete(chatId);
        if (
          pending?.message &&
          pending.message.seq > 1 &&
          nextState.messagesByChat[chatId] === undefined &&
          (nextState.activeChatId === chatId || isSubagentViewed(nextState, chatId))
        ) {
          backfillChatIds.push(chatId);
        }
        nextState = applyCompletedStream(
          {
            ...nextState,
            liveStreamsByChat: liveMapCloned ? liveMap : { ...liveMap },
          },
          chatId,
          pending?.message ?? null,
        );
        liveMap = nextState.liveStreamsByChat;
        liveMapCloned = true;
        continue;
      }

      const instantSnap = isMobile || !viewedSet.has(chatId);
      const remThinking = stream.targetThinking.length - stream.displayedThinking.length;
      const remContent = stream.targetContent.length - stream.displayedContent.length;

      const forceSnap =
        instantSnap ||
        (stream.isFinishing && pending !== undefined && (pending.stopped || now >= pending.snapAtMs));

      let nextDisplayedThinking = stream.displayedThinking;
      let nextDisplayedContent = stream.displayedContent;

      if (forceSnap) {
        nextDisplayedThinking = stream.targetThinking;
        nextDisplayedContent = stream.targetContent;
      } else {
        if (remThinking > 0) {
          const step = computeStep(remThinking, stream.isFinishing);
          nextDisplayedThinking = advanceText(
            stream.targetThinking,
            stream.displayedThinking.length,
            step,
          );
        }
        if (remContent > 0) {
          const step = computeStep(remContent, stream.isFinishing);
          nextDisplayedContent = advanceText(
            stream.targetContent,
            stream.displayedContent.length,
            step,
          );
        }
      }

      const blocksStep = advanceLiveBlocks(stream.blocks, stream.isFinishing, forceSnap);

      const caughtUp =
        nextDisplayedThinking.length >= stream.targetThinking.length &&
        nextDisplayedContent.length >= stream.targetContent.length &&
        blocksStep.caughtUp;

      if (
        stream.isFinishing &&
        pending !== undefined &&
        pending.runId === streamRunIds.get(chatId) &&
        (caughtUp || forceSnap)
      ) {
        pendingDoneByChat.delete(chatId);
        if (
          pending.message &&
          pending.message.seq > 1 &&
          nextState.messagesByChat[chatId] === undefined &&
          (nextState.activeChatId === chatId || isSubagentViewed(nextState, chatId))
        ) {
          backfillChatIds.push(chatId);
        }
        nextState = applyCompletedStream(
          {
            ...nextState,
            liveStreamsByChat: liveMapCloned ? liveMap : { ...liveMap },
          },
          chatId,
          pending.message,
        );
        liveMap = nextState.liveStreamsByChat;
        liveMapCloned = true;
        continue;
      }

      if (
        nextDisplayedThinking !== stream.displayedThinking ||
        nextDisplayedContent !== stream.displayedContent ||
        blocksStep.changed
      ) {
        if (!liveMapCloned) {
          liveMap = { ...liveMap };
          liveMapCloned = true;
        }
        liveMap[chatId] = {
          ...stream,
          displayedThinking: nextDisplayedThinking,
          displayedContent: nextDisplayedContent,
          blocks: blocksStep.nextBlocks,
        };
      }

      if (!instantSnap && (!caughtUp || stream.isFinishing)) {
        needsMoreFrames = true;
      }
    }

    if (!liveMapCloned && nextState === prev) {
      return prev;
    }

    return nextState === prev ? { ...prev, liveStreamsByChat: liveMap } : nextState;
  });

  for (const cid of backfillChatIds) {
    void refreshChatQuietly(cid);
  }

  if (needsMoreFrames) {
    ensureAnimationLoop();
  }
}

function pickDefaultProviderModel(providers: Provider[]): {
  providerId: string | null;
  model: string;
} {
  const configured = providers.find((p) => p.selected_models.length > 0);
  if (configured) {
    return { providerId: configured.id, model: configured.selected_models[0] };
  }
  return { providerId: providers[0]?.id ?? null, model: '' };
}

function applyChatTitleUpdate(chatId: string, title: string, onlyIfEmpty = false): void {
  const nextTitle = title.trim();
  if (!chatId || (onlyIfEmpty && !nextTitle) || deletedChatIds.has(chatId)) return;
  setState((prev) => {
    let changed = false;
    const nextChats = prev.chats.map((c) => {
      if (c.id !== chatId) return c;
      if (onlyIfEmpty && c.title.trim()) return c;
      if (c.title === nextTitle) return c;
      changed = true;
      return { ...c, title: nextTitle };
    });

    let sideChanged = false;
    const nextSideByRoot: Record<string, ChatSummary[]> = {};
    for (const [rootId, list] of Object.entries(prev.sideChatsByRoot)) {
      let rowChanged = false;
      const updatedList = list.map((sc) => {
        if (sc.id !== chatId) return sc;
        if (onlyIfEmpty && sc.title.trim()) return sc;
        if (sc.title === nextTitle) return sc;
        rowChanged = true;
        return { ...sc, title: nextTitle };
      });
      nextSideByRoot[rootId] = rowChanged ? updatedList : list;
      if (rowChanged) sideChanged = true;
    }

    let subChanged = false;
    const nextSubsByRoot: Record<string, ChatSummary[]> = {};
    for (const [rootId, list] of Object.entries(prev.subagentsByRoot)) {
      let rowChanged = false;
      const updatedList = list.map((sub) => {
        if (sub.id !== chatId) return sub;
        if (onlyIfEmpty && sub.title.trim()) return sub;
        if (sub.title === nextTitle) return sub;
        rowChanged = true;
        return { ...sub, title: nextTitle };
      });
      nextSubsByRoot[rootId] = rowChanged ? updatedList : list;
      if (rowChanged) subChanged = true;
    }

    if (!changed && !sideChanged && !subChanged) return prev;
    return {
      ...prev,
      chats: changed ? nextChats : prev.chats,
      sideChatsByRoot: sideChanged ? nextSideByRoot : prev.sideChatsByRoot,
      subagentsByRoot: subChanged ? nextSubsByRoot : prev.subagentsByRoot,
    };
  });
}

function handleSupersededRunEvent(
  chatId: string,
  serverRunId: string,
  event: string,
  data: unknown,
): void {
  if (event === 'user_saved' || event === 'wakeup_saved') {
    if (!isRecord(data)) return;
    if (data.unwatched === true) {
      if (!hasStreamControllers(chatId)) {
        setState((prev) => {
          if (
            isChatViewed(prev, chatId) ||
            (prev.messagesByChat[chatId] === undefined &&
              prev.compactionsByChat[chatId] === undefined)
          ) {
            return prev;
          }
          const nextMessages = { ...prev.messagesByChat };
          const nextCompactions = { ...prev.compactionsByChat };
          delete nextMessages[chatId];
          delete nextCompactions[chatId];
          return {
            ...prev,
            messagesByChat: nextMessages,
            compactionsByChat: nextCompactions,
          };
        });
      }
      return;
    }
    const userMsg = (
      'id' in data ? data : (data.message as Message | undefined)
    ) as Message | undefined;
    if (!userMsg || typeof userMsg.id !== 'string') return;
    const backfill = { needed: false };
    setState((prev) => {
      if (
        prev.messagesByChat[chatId] === undefined &&
        prev.activeChatId !== chatId &&
        !isSubagentViewed(prev, chatId)
      ) {
        return prev;
      }
      if (prev.messagesByChat[chatId] === undefined && userMsg.seq > 1) {
        backfill.needed = true;
      }
      return {
        ...prev,
        messagesByChat: {
          ...prev.messagesByChat,
          [chatId]: appendUniqueMessage(prev.messagesByChat[chatId], userMsg),
        },
      };
    });
    if (backfill.needed) {
      void refreshChatQuietly(chatId);
    }
    return;
  }

  if (event === 'done') {
    if (isRecord(data) && data.unwatched === true && hasStreamControllers(chatId)) {
      return;
    }
    markRunCompleted(serverRunId);
    supersededRunIds.delete(serverRunId);
    const payload = (isRecord(data) ? data : {}) as Partial<SseDonePayload>;
    if (payload.title_pending) {
      void awaitPendingTitle(chatId);
    }
    if (payload.unwatched) {
      setState((prev) => {
        if (
          isChatViewed(prev, chatId) ||
          (prev.messagesByChat[chatId] === undefined &&
            prev.compactionsByChat[chatId] === undefined)
        ) {
          return prev;
        }
        const nextMessages = { ...prev.messagesByChat };
        const nextCompactions = { ...prev.compactionsByChat };
        delete nextMessages[chatId];
        delete nextCompactions[chatId];
        return {
          ...prev,
          messagesByChat: nextMessages,
          compactionsByChat: nextCompactions,
        };
      });
      return;
    }
    const message = payload.message ?? null;
    if (!message) return;
    const backfill = { needed: false };
    setState((prev) => {
      if (
        prev.messagesByChat[chatId] === undefined &&
        prev.activeChatId !== chatId &&
        !isSubagentViewed(prev, chatId)
      ) {
        return prev;
      }
      if (prev.messagesByChat[chatId] === undefined && message.seq > 1) {
        backfill.needed = true;
      }
      return {
        ...prev,
        messagesByChat: {
          ...prev.messagesByChat,
          [chatId]: appendUniqueMessage(prev.messagesByChat[chatId], message),
        },
      };
    });
    if (backfill.needed) {
      void refreshChatQuietly(chatId);
    }
    return;
  }

  if (event === 'context_usage') {
    applyContextUsageEvent(chatId, data);
    return;
  }

  if (event === 'compacted') {
    applyCompactedEvent(chatId, data);
    return;
  }

  if (event === 'error') {
    markRunCompleted(serverRunId);
    supersededRunIds.delete(serverRunId);
    const savedMessage =
      isRecord(data) && isRecord(data.saved_message) && typeof data.saved_message.id === 'string'
        ? (data.saved_message as unknown as Message)
        : null;
    if (!savedMessage) return;
    const backfill = { needed: false };
    setState((prev) => {
      if (
        prev.messagesByChat[chatId] === undefined &&
        prev.activeChatId !== chatId &&
        !isSubagentViewed(prev, chatId)
      ) {
        return prev;
      }
      if (prev.messagesByChat[chatId] === undefined && savedMessage.seq > 1) {
        backfill.needed = true;
      }
      return {
        ...prev,
        messagesByChat: {
          ...prev.messagesByChat,
          [chatId]: appendUniqueMessage(prev.messagesByChat[chatId], savedMessage),
        },
      };
    });
    if (backfill.needed) {
      void refreshChatQuietly(chatId);
    }
  }
}

function registerAndCheckServerEvent(
  chatId: string,
  serverRunId: string,
  seq?: number,
  eventName?: string,
): boolean {
  if (completedRunIds.has(serverRunId)) {
    return false;
  }
  const prevServerRunId = serverRunIds.get(chatId);
  if (prevServerRunId !== serverRunId) {
    if (prevServerRunId !== undefined) {
      markRunSuperseded(prevServerRunId);
    }
    const sharingPendingDirectRun =
      prevServerRunId === undefined && pendingIdleDirectRunIds.has(chatId);
    pendingIdleDirectRunIds.delete(chatId);
    serverRunIds.set(chatId, serverRunId);
    if (seq !== undefined) {
      serverLastSeqs.set(chatId, seq);
    } else {
      serverLastSeqs.delete(chatId);
    }
    if (!sharingPendingDirectRun) {
      const pendingDone = pendingDoneByChat.get(chatId);
      pendingDoneByChat.delete(chatId);
      streamRunIds.set(chatId, nextRunId++);
      const shouldResetLive = !isNonStreamingTurnEvent(eventName);
      if (pendingDone?.message || shouldResetLive) {
        const now = Date.now();
        const backfill = { needed: false };
        setState((prev) => {
          const canAppend =
            prev.messagesByChat[chatId] !== undefined ||
            prev.activeChatId === chatId ||
            isSubagentViewed(prev, chatId);
          if (
            pendingDone?.message &&
            canAppend &&
            prev.messagesByChat[chatId] === undefined &&
            pendingDone.message.seq > 1
          ) {
            backfill.needed = true;
          }
          const nextMessages =
            pendingDone?.message && canAppend
              ? {
                  ...prev.messagesByChat,
                  [chatId]: appendUniqueMessage(prev.messagesByChat[chatId], pendingDone.message),
                }
              : prev.messagesByChat;
          const nextLive = shouldResetLive
            ? {
                ...prev.liveStreamsByChat,
                [chatId]: createInitialLiveStream(now),
              }
            : prev.liveStreamsByChat;
          return {
            ...prev,
            chats: shouldResetLive
              ? prev.chats.map((c) => (c.id === chatId ? { ...c, status: 'generating' } : c))
              : prev.chats,
            subagentsByRoot: shouldResetLive
              ? updateSubagentStatusInMap(prev.subagentsByRoot, chatId, 'generating')
              : prev.subagentsByRoot,
            sideChatsByRoot: shouldResetLive
              ? updateSubagentStatusInMap(prev.sideChatsByRoot, chatId, 'generating')
              : prev.sideChatsByRoot,
            messagesByChat: nextMessages,
            liveStreamsByChat: nextLive,
          };
        });
        if (backfill.needed) {
          void refreshChatQuietly(chatId);
        }
      }
    }
    return true;
  }
  if (seq !== undefined) {
    const lastSeq = serverLastSeqs.get(chatId) ?? 0;
    if (seq <= lastSeq) {
      return false;
    }
    serverLastSeqs.set(chatId, seq);
  }
  return true;
}

function preserveExpandedToolCalls(
  incoming: Message[],
  previous: Message[] | undefined,
): Message[] {
  if (!previous || previous.length === 0 || incoming.length === 0) return incoming;
  let expandedByMsgId: Map<string, Map<string, TurnBlock>> | null = null;
  for (const prevMsg of previous) {
    if (!Array.isArray(prevMsg.blocks)) continue;
    for (const b of prevMsg.blocks) {
      if (b.type === 'tool_call' && b.truncated === false) {
        if (!expandedByMsgId) expandedByMsgId = new Map();
        let byTool = expandedByMsgId.get(prevMsg.id);
        if (!byTool) {
          byTool = new Map();
          expandedByMsgId.set(prevMsg.id, byTool);
        }
        byTool.set(b.id, b);
      }
    }
  }
  if (!expandedByMsgId) return incoming;

  let anyChanged = false;
  const mapped = incoming.map((msg) => {
    const byTool = expandedByMsgId!.get(msg.id);
    if (!byTool || !Array.isArray(msg.blocks)) return msg;
    let blocksChanged = false;
    const nextBlocks = msg.blocks.map((b) => {
      if (b.type === 'tool_call' && b.truncated) {
        const expanded = byTool.get(b.id);
        if (expanded && expanded.type === 'tool_call') {
          blocksChanged = true;
          return {
            ...b,
            arguments: expanded.arguments,
            result: expanded.result,
            truncated: false,
          };
        }
      }
      return b;
    });
    if (!blocksChanged) return msg;
    anyChanged = true;
    return { ...msg, blocks: nextBlocks };
  });
  return anyChanged ? mapped : incoming;
}

function applyFetchedChatDetail(
  chatId: string,
  detail: ChatDetailResponse,
  options: {
    requireExistingChat?: boolean;
    updateActiveProject?: boolean;
    clearLoadingReqSeq?: number;
    clearSubagentLoadingSeq?: number;
    preFetchMessageIds?: Set<string>;
    preFetchCompactionIds?: Set<string>;
  } = {},
): boolean {
  if (deletedChatIds.has(chatId)) {
    if (options.clearLoadingReqSeq !== undefined) {
      const targetSeq = options.clearLoadingReqSeq;
      setState((prev) => ({
        ...prev,
        loadingMessages: targetSeq === selectRequestSeq ? false : prev.loadingMessages,
      }));
    }
    if (options.clearSubagentLoadingSeq !== undefined) {
      const targetSubSeq = options.clearSubagentLoadingSeq;
      setState((prev) => ({
        ...prev,
        loadingSubagentMessages:
          targetSubSeq === subagentSelectReqSeq ? false : prev.loadingSubagentMessages,
      }));
    }
    return false;
  }

  const lt = detail.live_turn ?? null;
  const liveActiveOnServer = Boolean(lt && !completedRunIds.has(lt.run_id));

  let hydrateSnap: LiveTurnSnapshot | null = null;
  if (lt && liveActiveOnServer) {
    const prevServerRunId = serverRunIds.get(chatId);
    const prevLastSeq = serverLastSeqs.get(chatId) ?? 0;
    const wasStub = unwatchedStubChatIds.has(chatId);
    const isAheadOrMissing =
      wasStub ||
      prevServerRunId !== lt.run_id ||
      prevLastSeq < lt.last_seq ||
      !state.liveStreamsByChat[chatId];
    if (isAheadOrMissing) {
      const sharingPendingDirectRun =
        prevServerRunId === undefined && pendingIdleDirectRunIds.has(chatId);
      pendingIdleDirectRunIds.delete(chatId);
      serverRunIds.set(chatId, lt.run_id);
      serverLastSeqs.set(
        chatId,
        prevServerRunId === lt.run_id ? Math.max(prevLastSeq, lt.last_seq) : lt.last_seq,
      );
      unwatchedStubChatIds.delete(chatId);
      if (!sharingPendingDirectRun && prevServerRunId !== lt.run_id) {
        if (prevServerRunId !== undefined) {
          markRunSuperseded(prevServerRunId);
        }
        streamRunIds.set(chatId, nextRunId++);
        pendingDoneByChat.delete(chatId);
      }
      hydrateSnap = lt;
    }
  } else if (
    !liveActiveOnServer &&
    detail.chat.status === 'idle' &&
    !hasStreamControllers(chatId) &&
    !pendingDoneByChat.has(chatId)
  ) {
    clearServerRunTracking(chatId);
  }

  const isSideChat = Boolean(detail.chat.is_side_chat);
  const isSubagent = Boolean(detail.chat.parent_chat_id);
  const isNonRoot = isSideChat || isSubagent;
  const now = Date.now();

  setState((prev) => {
    const clearLoading =
      options.clearLoadingReqSeq !== undefined &&
      options.clearLoadingReqSeq === selectRequestSeq;
    const clearSubLoading =
      options.clearSubagentLoadingSeq !== undefined &&
      options.clearSubagentLoadingSeq === subagentSelectReqSeq;

    if (deletedChatIds.has(chatId)) {
      if (!clearLoading && !clearSubLoading) return prev;
      return {
        ...prev,
        loadingMessages: clearLoading ? false : prev.loadingMessages,
        loadingSubagentMessages: clearSubLoading ? false : prev.loadingSubagentMessages,
      };
    }

    const chatExists = isNonRoot
      ? Boolean(findChatOrSubagent(prev, chatId))
      : prev.chats.some((c) => c.id === chatId);

    if (
      options.requireExistingChat &&
      !chatExists &&
      !(isNonRoot && detail.chat.root_chat_id && !deletedChatIds.has(chatId))
    ) {
      if (!clearLoading && !clearSubLoading) return prev;
      return {
        ...prev,
        loadingMessages: clearLoading ? false : prev.loadingMessages,
        loadingSubagentMessages: clearSubLoading ? false : prev.loadingSubagentMessages,
      };
    }

    let nextLive = prev.liveStreamsByChat;
    if (hydrateSnap) {
      nextLive = {
        ...prev.liveStreamsByChat,
        [chatId]: createLiveStreamFromSnapshot(
          hydrateSnap,
          now,
          prev.liveStreamsByChat[chatId],
        ),
      };
    } else if (
      !liveActiveOnServer &&
      detail.chat.status === 'idle' &&
      prev.liveStreamsByChat[chatId] &&
      !hasStreamControllers(chatId) &&
      !pendingDoneByChat.has(chatId)
    ) {
      nextLive = { ...prev.liveStreamsByChat };
      delete nextLive[chatId];
    }

    const resolvedContextTokens =
      typeof hydrateSnap?.context_tokens === 'number' && Number.isFinite(hydrateSnap.context_tokens)
        ? Math.max(0, Math.round(hydrateSnap.context_tokens))
        : typeof detail.chat.context_tokens === 'number' && Number.isFinite(detail.chat.context_tokens)
          ? Math.max(0, Math.round(detail.chat.context_tokens))
          : undefined;

    const isStreaming = Boolean(nextLive[chatId]);
    const syncedChat: ChatSummary = {
      ...detail.chat,
      ...(isStreaming ? { status: 'generating' as const } : {}),
      ...(resolvedContextTokens !== undefined ? { context_tokens: resolvedContextTokens } : {}),
    };

    const nextChats = isNonRoot
      ? prev.chats
      : chatExists
        ? prev.chats.map((c) => (c.id === chatId ? syncedChat : c))
        : [syncedChat, ...prev.chats];

    const nextSubagents = isSubagent
      ? upsertSubagentInMap(prev.subagentsByRoot, syncedChat, isStreaming)
      : prev.subagentsByRoot;

    const nextSideChats = isSideChat
      ? upsertSubagentInMap(prev.sideChatsByRoot, syncedChat, isStreaming)
      : prev.sideChatsByRoot;

    const nextContextTokens =
      resolvedContextTokens !== undefined
        ? {
            ...prev.contextTokensByChat,
            [chatId]: resolvedContextTokens,
          }
        : prev.contextTokensByChat;

    const maxDetailSeq = detail.messages.reduce((max, m) => (m.seq > max ? m.seq : max), 0);
    let mergedMessages = preserveExpandedToolCalls(detail.messages, prev.messagesByChat[chatId]);
    for (const m of prev.messagesByChat[chatId] ?? []) {
      if (
        m.seq > maxDetailSeq &&
        (!options.preFetchMessageIds || !options.preFetchMessageIds.has(m.id)) &&
        !(m.role === 'assistant' && !m.timings && liveActiveOnServer)
      ) {
        mergedMessages = appendUniqueMessage(mergedMessages, m);
      }
    }

    let mergedCompactions = detail.compactions ?? prev.compactionsByChat[chatId] ?? [];
    if (detail.compactions !== undefined) {
      const maxDetailCompSeq = detail.compactions.reduce(
        (max, c) => (c.after_seq > max ? c.after_seq : max),
        0,
      );
      mergedCompactions = detail.compactions;
      for (const c of prev.compactionsByChat[chatId] ?? []) {
        if (
          c.after_seq > maxDetailCompSeq &&
          (!options.preFetchCompactionIds || !options.preFetchCompactionIds.has(c.id))
        ) {
          mergedCompactions = appendUniqueCompaction(mergedCompactions, c);
        }
      }
    }

    const transientMsg = transientStreamErrorByChat.get(chatId);
    let nextErrors = prev.errorsByChat;
    if (transientMsg !== undefined && prev.errorsByChat[chatId] === transientMsg) {
      transientStreamErrorByChat.delete(chatId);
      pendingStreamResyncChatIds.delete(chatId);
      nextErrors = withChatError(prev.errorsByChat, chatId, null);
    }

    const nextPendingApprovals =
      lt && liveActiveOnServer
        ? setChatPendingApprovals(prev.pendingApprovalsByChat, chatId, lt.pending_approvals)
        : !lt
          ? clearChatPendingApprovals(prev.pendingApprovalsByChat, chatId)
          : prev.pendingApprovalsByChat;

    return {
      ...prev,
      activeProjectId: options.updateActiveProject
        ? (detail.chat.project_id ?? null)
        : prev.activeProjectId,
      chats: nextChats,
      subagentsByRoot: nextSubagents,
      sideChatsByRoot: nextSideChats,
      messagesByChat: {
        ...prev.messagesByChat,
        [chatId]: mergedMessages,
      },
      compactionsByChat: {
        ...prev.compactionsByChat,
        [chatId]: mergedCompactions,
      },
      contextTokensByChat: nextContextTokens,
      liveStreamsByChat: nextLive,
      pendingApprovalsByChat: nextPendingApprovals,
      errorsByChat: nextErrors,
      loadingMessages: clearLoading ? false : prev.loadingMessages,
      loadingSubagentMessages: clearSubLoading ? false : prev.loadingSubagentMessages,
    };
  });

  return liveActiveOnServer;
}

async function awaitPendingTitle(chatId: string): Promise<void> {
  if (deletedChatIds.has(chatId) || pendingTitleWaiters.has(chatId)) return;
  pendingTitleWaiters.add(chatId);
  try {
    const res = await api.waitChatTitle(chatId);
    if (deletedChatIds.has(chatId)) return;
    if (res.title) {
      applyChatTitleUpdate(chatId, res.title, true);
    }
  } catch {
    // Ignore background title wait failures
  } finally {
    pendingTitleWaiters.delete(chatId);
  }
}

async function refreshChatQuietly(chatId: string): Promise<boolean> {
  if (deletedChatIds.has(chatId)) return false;
  const preFetchMessageIds = new Set((state.messagesByChat[chatId] ?? []).map((m) => m.id));
  const preFetchCompactionIds = new Set((state.compactionsByChat[chatId] ?? []).map((c) => c.id));
  try {
    const detail = await api.getChat(chatId);
    return applyFetchedChatDetail(chatId, detail, {
      requireExistingChat: true,
      preFetchMessageIds,
      preFetchCompactionIds,
    });
  } catch {
    // Ignore background refresh failures after an error is already surfaced
    return false;
  }
}

async function reconcileChatAfterStreamDrop(
  chatId: string,
  isCurrentRun: () => boolean,
): Promise<StreamDropReconcileOutcome> {
  const isCancelled = (): boolean => isHmrDisposed || deletedChatIds.has(chatId) || !isCurrentRun();

  for (const delayMs of STREAM_DROP_RETRY_DELAYS_MS) {
    await waitForRetryOrNetworkResume(delayMs, isCancelled);
    if (isCancelled()) {
      return 'settled';
    }
    const preFetchMessageIds = new Set((state.messagesByChat[chatId] ?? []).map((m) => m.id));
    const preFetchCompactionIds = new Set((state.compactionsByChat[chatId] ?? []).map((c) => c.id));
    try {
      const detail = await api.getChat(chatId);
      if (isCancelled()) {
        return 'settled';
      }
      const liveActive = applyFetchedChatDetail(chatId, detail, {
        preFetchMessageIds,
        preFetchCompactionIds,
      });
      pendingStreamResyncChatIds.delete(chatId);
      clearTransientStreamError(chatId);
      return liveActive ? 'running' : 'settled';
    } catch {
      // Transient mobile/network drop — retry with backoff or immediately on online/visibility resume
    }
  }

  if (!isHmrDisposed && !deletedChatIds.has(chatId)) {
    pendingStreamResyncChatIds.add(chatId);
  }
  return 'unreachable';
}

function applyChatStreamEvent(
  chatId: string,
  runId: number,
  event: string,
  data: unknown,
  serverRunId?: string,
): void {
  if (streamRunIds.get(chatId) !== runId) return;

  switch (event) {
    case 'user_saved':
    case 'wakeup_saved': {
      if (!isRecord(data)) return;
      const userMsg = (
        'id' in data ? data : (data.message as Message | undefined)
      ) as Message | undefined;
      if (!userMsg || typeof userMsg.id !== 'string') return;
      const backfill = { needed: false };
      setState((prev) => {
        const nextErrors = withChatError(prev.errorsByChat, chatId, null);
        if (
          prev.messagesByChat[chatId] === undefined &&
          prev.activeChatId !== chatId &&
          !isSubagentViewed(prev, chatId)
        ) {
          return nextErrors === prev.errorsByChat
            ? prev
            : { ...prev, errorsByChat: nextErrors };
        }
        if (prev.messagesByChat[chatId] === undefined && userMsg.seq > 1) {
          backfill.needed = true;
        }
        return {
          ...prev,
          errorsByChat: nextErrors,
          messagesByChat: {
            ...prev.messagesByChat,
            [chatId]: appendUniqueMessage(prev.messagesByChat[chatId], userMsg),
          },
        };
      });
      if (backfill.needed) {
        void refreshChatQuietly(chatId);
      }
      return;
    }

    case 'stage': {
      if (!isRecord(data)) return;
      const payload = data as unknown as SseStagePayload;
      const now = Date.now();
      setStateBatched((prev) => {
        const current = prev.liveStreamsByChat[chatId];
        if (!current) return prev;
        const stageChanged = current.activeStage !== payload.stage;
        const totalStartedAtMs =
          typeof payload.elapsed_total_ms === 'number' &&
          Number.isFinite(payload.elapsed_total_ms)
            ? Math.max(0, now - payload.elapsed_total_ms)
            : current.totalStartedAtMs;
        return {
          ...prev,
          agentActivityByChat: touchAgentActivity(prev.agentActivityByChat, chatId, now, false),
          liveStreamsByChat: {
            ...prev.liveStreamsByChat,
            [chatId]: {
              ...current,
              activeStage: payload.stage,
              stageStartedAtMs: stageChanged ? now : current.stageStartedAtMs,
              totalStartedAtMs,
              completedStages: payload.completed ?? current.completedStages,
            },
          },
        };
      });
      return;
    }

    case 'thinking': {
      const delta =
        typeof data === 'string'
          ? data
          : isRecord(data) && typeof data.delta === 'string'
            ? data.delta
            : '';
      if (!delta) return;
      const isMobile = isMobileViewport();
      const now = Date.now();
      let needAnim = false;
      setStateBatched((prev) => {
        const current = prev.liveStreamsByChat[chatId];
        if (!current) return prev;
        const snapNow = isMobile || !isChatViewed(prev, chatId);
        if (!snapNow) needAnim = true;
        const nextTargetThinking = current.targetThinking + delta;
        return {
          ...prev,
          agentActivityByChat: touchAgentActivity(prev.agentActivityByChat, chatId, now, false),
          liveStreamsByChat: {
            ...prev.liveStreamsByChat,
            [chatId]: {
              ...current,
              targetThinking: nextTargetThinking,
              ...(snapNow ? { displayedThinking: nextTargetThinking } : {}),
              blocks: appendLiveTextBlock(current.blocks, 'thinking', delta, snapNow),
            },
          },
        };
      });
      if (needAnim) {
        ensureAnimationLoop();
      }
      return;
    }

    case 'content': {
      const delta =
        typeof data === 'string'
          ? data
          : isRecord(data) && typeof data.delta === 'string'
            ? data.delta
            : '';
      if (!delta) return;
      const isMobile = isMobileViewport();
      const now = Date.now();
      let needAnim = false;
      setStateBatched((prev) => {
        const current = prev.liveStreamsByChat[chatId];
        if (!current) return prev;
        const snapNow = isMobile || !isChatViewed(prev, chatId);
        if (!snapNow) needAnim = true;
        const afterTool =
          current.targetContent.length > 0 &&
          current.blocks[current.blocks.length - 1]?.type === 'tool_call';
        const nextTargetContent = afterTool
          ? `${current.targetContent}\n\n${delta}`
          : current.targetContent + delta;
        return {
          ...prev,
          agentActivityByChat: touchAgentActivity(prev.agentActivityByChat, chatId, now, false),
          liveStreamsByChat: {
            ...prev.liveStreamsByChat,
            [chatId]: {
              ...current,
              targetContent: nextTargetContent,
              ...(snapNow ? { displayedContent: nextTargetContent } : {}),
              blocks: appendLiveTextBlock(current.blocks, 'content', delta, snapNow),
            },
          },
        };
      });
      if (needAnim) {
        ensureAnimationLoop();
      }
      return;
    }

    case 'step_reset': {
      if (!isRecord(data)) return;
      const nextThinking = typeof data.thinking === 'string' ? data.thinking : '';
      const nextContent = typeof data.content === 'string' ? data.content : '';
      const rawBlocks = Array.isArray(data.blocks) ? (data.blocks as TurnBlock[]) : [];
      setState((prev) => {
        const current = prev.liveStreamsByChat[chatId];
        if (!current) return prev;
        return {
          ...prev,
          liveStreamsByChat: {
            ...prev.liveStreamsByChat,
            [chatId]: {
              ...current,
              targetThinking: nextThinking,
              displayedThinking: nextThinking,
              targetContent: nextContent,
              displayedContent: nextContent,
              blocks: convertSnapshotBlocks(rawBlocks),
            },
          },
        };
      });
      if (!isMobileViewport() && isChatViewed(state, chatId)) {
        ensureAnimationLoop();
      }
      return;
    }

    case 'tool_call_start': {
      if (!isRecord(data)) return;
      const payload = data as unknown as SseToolCallStartPayload;
      const now = Date.now();
      setStateBatched((prev) => {
        const current = prev.liveStreamsByChat[chatId];
        if (!current) return prev;
        return {
          ...prev,
          agentActivityByChat: touchAgentActivity(prev.agentActivityByChat, chatId, now, false),
          liveStreamsByChat: {
            ...prev.liveStreamsByChat,
            [chatId]: {
              ...current,
              blocks: upsertToolCallStart(current.blocks, payload),
            },
          },
        };
      });
      return;
    }

    case 'tool_call_result': {
      if (!isRecord(data)) return;
      const payload = data as unknown as SseToolCallResultPayload;
      const now = Date.now();
      setStateBatched((prev) => {
        const nextPendingApprovals =
          typeof payload.id === 'string' && payload.id
            ? removePendingApproval(prev.pendingApprovalsByChat, chatId, payload.id)
            : prev.pendingApprovalsByChat;
        const current = prev.liveStreamsByChat[chatId];
        if (!current) {
          if (nextPendingApprovals === prev.pendingApprovalsByChat) return prev;
          return {
            ...prev,
            pendingApprovalsByChat: nextPendingApprovals,
          };
        }
        return {
          ...prev,
          agentActivityByChat: touchAgentActivity(prev.agentActivityByChat, chatId, now, false),
          pendingApprovalsByChat: nextPendingApprovals,
          liveStreamsByChat: {
            ...prev.liveStreamsByChat,
            [chatId]: {
              ...current,
              blocks: applyToolCallResult(current.blocks, payload),
            },
          },
        };
      });
      return;
    }

    case 'wakeup_block': {
      if (!isRecord(data)) return;
      const wakeup_source = typeof data.wakeup_source === 'string' ? data.wakeup_source : '';
      const content = typeof data.content === 'string' ? data.content : '';
      if (!wakeup_source && !content) return;
      setState((prev) => {
        const current = prev.liveStreamsByChat[chatId];
        if (!current) return prev;
        return {
          ...prev,
          liveStreamsByChat: {
            ...prev.liveStreamsByChat,
            [chatId]: {
              ...current,
              blocks: [
                ...current.blocks,
                { type: 'wakeup', wakeup_source, content },
              ],
            },
          },
        };
      });
      return;
    }

    case 'title_updated': {
      const title =
        typeof data === 'string'
          ? data
          : isRecord(data) && typeof data.title === 'string'
            ? data.title
            : '';
      const targetId =
        isRecord(data) && typeof data.chat_id === 'string' ? data.chat_id : chatId;
      applyChatTitleUpdate(targetId, title);
      return;
    }

    case 'context_usage': {
      applyContextUsageEvent(chatId, data);
      return;
    }

    case 'compacted': {
      applyCompactedEvent(chatId, data);
      return;
    }

    case 'done': {
      if (serverRunId) {
        markRunCompleted(serverRunId);
        clearServerRunTracking(chatId, serverRunId);
      }
      unwatchedStubChatIds.delete(chatId);
      const payload = (isRecord(data) ? data : {}) as Partial<SseDonePayload>;
      if (payload.title_pending) {
        void awaitPendingTitle(chatId);
      }
      const message = payload.message ?? null;
      const stopped = Boolean(payload.stopped);
      if (stopped) {
        suppressUnreadForChat(chatId);
      }
      const stream = state.liveStreamsByChat[chatId];
      const alreadyCaughtUp =
        !stream ||
        isMobileViewport() ||
        !isChatViewed(state, chatId) ||
        isStreamCaughtUp(stream);

      if (stopped || alreadyCaughtUp) {
        pendingDoneByChat.delete(chatId);
        const backfill = { needed: false };
        setState((prev) => {
          if (
            message &&
            message.seq > 1 &&
            prev.messagesByChat[chatId] === undefined &&
            (prev.activeChatId === chatId || isSubagentViewed(prev, chatId))
          ) {
            backfill.needed = true;
          }
          return applyCompletedStream(prev, chatId, message);
        });
        if (backfill.needed) {
          void refreshChatQuietly(chatId);
        }
        return;
      }

      pendingDoneByChat.set(chatId, {
        runId,
        message,
        stopped,
        snapAtMs: performance.now() + STREAM_FINISH_WINDOW_MS,
      });
      const backfill = { needed: false };
      setState((prev) => {
        const current = prev.liveStreamsByChat[chatId];
        if (!current) {
          pendingDoneByChat.delete(chatId);
          if (
            message &&
            message.seq > 1 &&
            prev.messagesByChat[chatId] === undefined &&
            (prev.activeChatId === chatId || isSubagentViewed(prev, chatId))
          ) {
            backfill.needed = true;
          }
          return applyCompletedStream(prev, chatId, message);
        }
        return {
          ...prev,
          pendingApprovalsByChat: clearChatPendingApprovals(prev.pendingApprovalsByChat, chatId),
          liveStreamsByChat: {
            ...prev.liveStreamsByChat,
            [chatId]: {
              ...current,
              isFinishing: true,
            },
          },
        };
      });
      if (backfill.needed) {
        void refreshChatQuietly(chatId);
      }
      ensureAnimationLoop();
      return;
    }

    case 'error': {
      if (serverRunId) {
        markRunCompleted(serverRunId);
        clearServerRunTracking(chatId, serverRunId);
      }
      const message =
        typeof data === 'string'
          ? data
          : isRecord(data) && typeof data.message === 'string'
            ? data.message
            : 'Generation failed';
      const savedMessage =
        isRecord(data) && isRecord(data.saved_message) && typeof data.saved_message.id === 'string'
          ? (data.saved_message as unknown as Message)
          : null;
      pendingDoneByChat.delete(chatId);
      let shouldRefresh = false;
      setState((prev) => {
        const viewed = isChatViewed(prev, chatId);
        const needsBackfill = Boolean(
          savedMessage &&
            savedMessage.seq > 1 &&
            prev.messagesByChat[chatId] === undefined &&
            viewed,
        );
        if (viewed && (!savedMessage || needsBackfill)) {
          shouldRefresh = true;
        }
        const completed = applyCompletedStream(prev, chatId, savedMessage);
        const shouldEvictCache =
          !viewed &&
          !savedMessage &&
          (completed.messagesByChat[chatId] !== undefined ||
            completed.compactionsByChat[chatId] !== undefined);
        const nextMessages = shouldEvictCache
          ? { ...completed.messagesByChat }
          : completed.messagesByChat;
        const nextCompactions = shouldEvictCache
          ? { ...completed.compactionsByChat }
          : completed.compactionsByChat;
        if (shouldEvictCache) {
          delete nextMessages[chatId];
          delete nextCompactions[chatId];
        }
        return {
          ...completed,
          messagesByChat: nextMessages,
          compactionsByChat: nextCompactions,
          errorsByChat: withChatError(
            completed.errorsByChat,
            chatId,
            message || 'Generation failed',
          ),
        };
      });
      if (shouldRefresh) {
        void refreshChatQuietly(chatId);
      }
      return;
    }

    default:
      return;
  }
}

function handleGlobalTurnEvent(payload: SseScopedTurnEventPayload): void {
  const { chat_id: chatId, run_id: serverRunId, seq, event, data } = payload;
  if (!chatId || !serverRunId || deletedChatIds.has(chatId)) return;

  const isUnwatchedPayload = isRecord(data) && data.unwatched === true;
  if (isUnwatchedPayload && hasStreamControllers(chatId)) {
    return;
  }

  if (supersededRunIds.has(serverRunId)) {
    handleSupersededRunEvent(chatId, serverRunId, event, data);
    return;
  }

  if (isUnwatchedPayload) {
    if (!registerAndCheckServerEvent(chatId, serverRunId, seq, event)) {
      return;
    }

    if (event === 'user_saved' || event === 'wakeup_saved') {
      unwatchedStubChatIds.add(chatId);
      const now = Date.now();
      let shouldRefreshViewed = false;
      setState((prev) => {
        const viewed = isChatViewed(prev, chatId);
        if (viewed) {
          shouldRefreshViewed = true;
        }
        const shouldEvictCache =
          !viewed &&
          (prev.messagesByChat[chatId] !== undefined ||
            prev.compactionsByChat[chatId] !== undefined);
        const nextMessages = shouldEvictCache ? { ...prev.messagesByChat } : prev.messagesByChat;
        const nextCompactions = shouldEvictCache
          ? { ...prev.compactionsByChat }
          : prev.compactionsByChat;
        if (shouldEvictCache) {
          delete nextMessages[chatId];
          delete nextCompactions[chatId];
        }
        const nextLive = prev.liveStreamsByChat[chatId]
          ? prev.liveStreamsByChat
          : {
              ...prev.liveStreamsByChat,
              [chatId]: createInitialLiveStream(now),
            };
        return {
          ...prev,
          chats: prev.chats.some((c) => c.id === chatId && c.status !== 'generating')
            ? prev.chats.map((c) => (c.id === chatId ? { ...c, status: 'generating' } : c))
            : prev.chats,
          subagentsByRoot: updateSubagentStatusInMap(prev.subagentsByRoot, chatId, 'generating'),
          sideChatsByRoot: updateSubagentStatusInMap(prev.sideChatsByRoot, chatId, 'generating'),
          messagesByChat: nextMessages,
          compactionsByChat: nextCompactions,
          liveStreamsByChat: nextLive,
          errorsByChat: withChatError(prev.errorsByChat, chatId, null),
        };
      });
      if (shouldRefreshViewed) {
        void refreshChatQuietly(chatId);
      }
      return;
    }

    if (event === 'done') {
      markRunCompleted(serverRunId);
      clearServerRunTracking(chatId, serverRunId);
      pendingDoneByChat.delete(chatId);
      unwatchedStubChatIds.delete(chatId);
      const donePayload = data as Partial<SseDonePayload>;
      if (donePayload.stopped) {
        suppressUnreadForChat(chatId);
      }
      if (donePayload.title_pending) {
        void awaitPendingTitle(chatId);
      }
      let shouldRefreshViewed = false;
      setState((prev) => {
        const viewed = isChatViewed(prev, chatId);
        if (viewed) {
          shouldRefreshViewed = true;
        }
        const nextLive = prev.liveStreamsByChat[chatId]
          ? { ...prev.liveStreamsByChat }
          : prev.liveStreamsByChat;
        if (prev.liveStreamsByChat[chatId]) {
          delete nextLive[chatId];
        }
        const shouldEvictCache =
          !viewed &&
          (prev.messagesByChat[chatId] !== undefined ||
            prev.compactionsByChat[chatId] !== undefined);
        const nextMessages = shouldEvictCache ? { ...prev.messagesByChat } : prev.messagesByChat;
        const nextCompactions = shouldEvictCache
          ? { ...prev.compactionsByChat }
          : prev.compactionsByChat;
        if (shouldEvictCache) {
          delete nextMessages[chatId];
          delete nextCompactions[chatId];
        }
        const nowIso = new Date().toISOString();
        const currentChat = prev.chats.find((c) => c.id === chatId);
        const nextChats = currentChat
          ? moveChatToTop(prev.chats, chatId, {
              status: 'idle',
              updated_at: nowIso,
            })
          : prev.chats;
        return {
          ...prev,
          chats: nextChats,
          subagentsByRoot: updateSubagentStatusInMap(prev.subagentsByRoot, chatId, 'idle'),
          sideChatsByRoot: updateSubagentStatusInMap(prev.sideChatsByRoot, chatId, 'idle', nowIso),
          messagesByChat: nextMessages,
          compactionsByChat: nextCompactions,
          liveStreamsByChat: nextLive,
        };
      });
      if (shouldRefreshViewed) {
        void refreshChatQuietly(chatId);
      }
      return;
    }

    if (event === 'error') {
      markRunCompleted(serverRunId);
      clearServerRunTracking(chatId, serverRunId);
      pendingDoneByChat.delete(chatId);
      unwatchedStubChatIds.delete(chatId);
      const errMessage =
        typeof data === 'string'
          ? data
          : isRecord(data) && typeof data.message === 'string' && data.message.trim().length > 0
            ? data.message
            : 'Generation failed';
      let shouldRefreshViewed = false;
      setState((prev) => {
        const viewed = isChatViewed(prev, chatId);
        if (viewed) {
          shouldRefreshViewed = true;
        }
        const nextLive = prev.liveStreamsByChat[chatId]
          ? { ...prev.liveStreamsByChat }
          : prev.liveStreamsByChat;
        if (prev.liveStreamsByChat[chatId]) {
          delete nextLive[chatId];
        }
        const shouldEvictCache =
          !viewed &&
          (prev.messagesByChat[chatId] !== undefined ||
            prev.compactionsByChat[chatId] !== undefined);
        const nextMessages = shouldEvictCache ? { ...prev.messagesByChat } : prev.messagesByChat;
        const nextCompactions = shouldEvictCache
          ? { ...prev.compactionsByChat }
          : prev.compactionsByChat;
        if (shouldEvictCache) {
          delete nextMessages[chatId];
          delete nextCompactions[chatId];
        }
        const currentChat = prev.chats.find((c) => c.id === chatId);
        const nextChats = currentChat
          ? prev.chats.map((c) => (c.id === chatId ? { ...c, status: 'idle' as const } : c))
          : prev.chats;
        return {
          ...prev,
          chats: nextChats,
          subagentsByRoot: updateSubagentStatusInMap(prev.subagentsByRoot, chatId, 'idle'),
          sideChatsByRoot: updateSubagentStatusInMap(prev.sideChatsByRoot, chatId, 'idle'),
          messagesByChat: nextMessages,
          compactionsByChat: nextCompactions,
          liveStreamsByChat: nextLive,
          errorsByChat: withChatError(prev.errorsByChat, chatId, errMessage),
        };
      });
      if (shouldRefreshViewed) {
        void refreshChatQuietly(chatId);
      }
      return;
    }
  }

  if (!registerAndCheckServerEvent(chatId, serverRunId, seq, event)) {
    return;
  }

  let runId = streamRunIds.get(chatId);
  if (runId === undefined) {
    runId = nextRunId++;
    streamRunIds.set(chatId, runId);
  }

  const activelyTracked = isChatViewed(state, chatId) || hasStreamControllers(chatId);
  if (!activelyTracked && isHeavyStreamPayloadEvent(event)) {
    unwatchedStubChatIds.add(chatId);
    if (!state.liveStreamsByChat[chatId]) {
      const now = Date.now();
      setStateBatched((prev) => {
        if (prev.liveStreamsByChat[chatId]) return prev;
        return {
          ...prev,
          chats: prev.chats.some((c) => c.id === chatId && c.status !== 'generating')
            ? prev.chats.map((c) => (c.id === chatId ? { ...c, status: 'generating' } : c))
            : prev.chats,
          subagentsByRoot: updateSubagentStatusInMap(prev.subagentsByRoot, chatId, 'generating'),
          sideChatsByRoot: updateSubagentStatusInMap(prev.sideChatsByRoot, chatId, 'generating'),
          liveStreamsByChat: {
            ...prev.liveStreamsByChat,
            [chatId]: createInitialLiveStream(now),
          },
        };
      });
    }
    return;
  }

  if (!activelyTracked && event === 'stage' && !state.liveStreamsByChat[chatId]) {
    unwatchedStubChatIds.add(chatId);
  }

  if (!isNonStreamingTurnEvent(event) && !state.liveStreamsByChat[chatId]) {
    const now = Date.now();
    const updateFn =
      event === 'user_saved' || event === 'wakeup_saved' ? setState : setStateBatched;
    updateFn((prev) => {
      if (prev.liveStreamsByChat[chatId]) {
        return prev;
      }
      return {
        ...prev,
        chats: prev.chats.map((c) => (c.id === chatId ? { ...c, status: 'generating' } : c)),
        subagentsByRoot: updateSubagentStatusInMap(prev.subagentsByRoot, chatId, 'generating'),
        sideChatsByRoot: updateSubagentStatusInMap(prev.sideChatsByRoot, chatId, 'generating'),
        liveStreamsByChat: {
          ...prev.liveStreamsByChat,
          [chatId]: createInitialLiveStream(now),
        },
      };
    });
  }

  applyChatStreamEvent(chatId, runId, event, data, serverRunId);
}

function hydrateWatchedLiveTurns(turns: LiveTurnSnapshot[]): void {
  const now = Date.now();
  const snapshotsToHydrate = new Map<string, LiveTurnSnapshot>();
  const tokensByChat = new Map<string, number>();
  const approvalsByChat = new Map<string, PendingApprovalInfo[] | undefined>();

  for (const snap of turns) {
    if (!snap?.chat_id || deletedChatIds.has(snap.chat_id)) continue;
    if (completedRunIds.has(snap.run_id) || supersededRunIds.has(snap.run_id)) continue;

    approvalsByChat.set(snap.chat_id, snap.pending_approvals);

    const prevServerRunId = serverRunIds.get(snap.chat_id);
    const prevLastSeq = serverLastSeqs.get(snap.chat_id) ?? 0;
    const wasStub = unwatchedStubChatIds.has(snap.chat_id);
    const isAlreadyAhead =
      !wasStub &&
      prevServerRunId === snap.run_id &&
      prevLastSeq > snap.last_seq &&
      Boolean(state.liveStreamsByChat[snap.chat_id]);
    if (isAlreadyAhead) continue;

    const sharingPendingDirectRun =
      prevServerRunId === undefined && pendingIdleDirectRunIds.has(snap.chat_id);
    pendingIdleDirectRunIds.delete(snap.chat_id);
    serverRunIds.set(snap.chat_id, snap.run_id);
    serverLastSeqs.set(
      snap.chat_id,
      prevServerRunId === snap.run_id ? Math.max(prevLastSeq, snap.last_seq) : snap.last_seq,
    );
    unwatchedStubChatIds.delete(snap.chat_id);

    if (!sharingPendingDirectRun && prevServerRunId !== snap.run_id) {
      if (prevServerRunId !== undefined) {
        markRunSuperseded(prevServerRunId);
      }
      streamRunIds.set(snap.chat_id, nextRunId++);
      pendingDoneByChat.delete(snap.chat_id);
    }
    snapshotsToHydrate.set(snap.chat_id, snap);
    if (typeof snap.context_tokens === 'number' && Number.isFinite(snap.context_tokens)) {
      tokensByChat.set(snap.chat_id, Math.max(0, Math.round(snap.context_tokens)));
    }
  }

  if (snapshotsToHydrate.size === 0 && approvalsByChat.size === 0) return;

  setState((prev) => {
    let nextPendingApprovals = prev.pendingApprovalsByChat;
    for (const [chatId, approvals] of approvalsByChat) {
      nextPendingApprovals = setChatPendingApprovals(nextPendingApprovals, chatId, approvals);
    }
    const approvalsChanged = nextPendingApprovals !== prev.pendingApprovalsByChat;

    if (snapshotsToHydrate.size === 0) {
      if (!approvalsChanged) return prev;
      return {
        ...prev,
        pendingApprovalsByChat: nextPendingApprovals,
      };
    }

    const nextLive = { ...prev.liveStreamsByChat };
    for (const [chatId, snap] of snapshotsToHydrate) {
      nextLive[chatId] = createLiveStreamFromSnapshot(
        snap,
        now,
        prev.liveStreamsByChat[chatId],
      );
    }
    let nextContextTokens = prev.contextTokensByChat;
    let tokensChanged = false;
    for (const [chatId, tokens] of tokensByChat) {
      if (prev.contextTokensByChat[chatId] !== tokens) {
        if (!tokensChanged) {
          nextContextTokens = { ...prev.contextTokensByChat };
          tokensChanged = true;
        }
        nextContextTokens[chatId] = tokens;
      }
    }
    let chatsChanged = false;
    const nextChats = prev.chats.map((c) => {
      if (!snapshotsToHydrate.has(c.id)) return c;
      const tok = tokensByChat.get(c.id);
      const needStatus = c.status !== 'generating';
      const needTok = tok !== undefined && c.context_tokens !== tok;
      if (!needStatus && !needTok) return c;
      chatsChanged = true;
      return {
        ...c,
        status: 'generating' as const,
        ...(needTok ? { context_tokens: tok } : {}),
      };
    });
    let nextSubs = prev.subagentsByRoot;
    let nextSides = prev.sideChatsByRoot;
    for (const [chatId] of snapshotsToHydrate) {
      nextSubs = updateSubagentStatusInMap(nextSubs, chatId, 'generating');
      nextSides = updateSubagentStatusInMap(nextSides, chatId, 'generating');
      const tok = tokensByChat.get(chatId);
      if (tok !== undefined) {
        nextSubs = applyContextUsageToChatMap(nextSubs, chatId, tok);
        nextSides = applyContextUsageToChatMap(nextSides, chatId, tok);
      }
    }
    return {
      ...prev,
      chats: chatsChanged ? nextChats : prev.chats,
      subagentsByRoot: nextSubs,
      sideChatsByRoot: nextSides,
      contextTokensByChat: tokensChanged ? nextContextTokens : prev.contextTokensByChat,
      liveStreamsByChat: nextLive,
      pendingApprovalsByChat: approvalsChanged
        ? nextPendingApprovals
        : prev.pendingApprovalsByChat,
    };
  });
}

async function syncWatchedChatsWithBackend(): Promise<void> {
  const subscriberId = activeEventsSubscriberId;
  if (!subscriberId || isHmrDisposed) return;
  const chatIds = getViewedChatIds(state);
  const watchKey = getCanonicalWatchKey(state);
  if (watchKey === lastSyncedWatchKey) return;

  const reqSeq = ++watchSyncReqSeq;
  lastSyncedWatchKey = watchKey;

  try {
    const res = await api.updateEventsWatch(subscriberId, chatIds);
    if (isHmrDisposed || reqSeq !== watchSyncReqSeq || activeEventsSubscriberId !== subscriberId) {
      return;
    }
    if (Array.isArray(res?.live_turns) && res.live_turns.length > 0) {
      hydrateWatchedLiveTurns(res.live_turns);
    }
  } catch (err) {
    if (isHmrDisposed) return;
    const status = (err as { status?: number } | null)?.status;
    if (status === 404) {
      if (activeEventsSubscriberId === subscriberId) {
        activeEventsSubscriberId = null;
        lastSyncedWatchKey = '';
      }
      return;
    }
    if (reqSeq === watchSyncReqSeq && activeEventsSubscriberId === subscriberId) {
      lastSyncedWatchKey = '';
    }
  }
}

function handleActiveTurnsSync(payload: SseActiveTurnsSyncPayload): void {
  const isReconnect = hasGlobalSyncOnce;
  const needsFullResync = isReconnect || Boolean(payload.resync_required);
  hasGlobalSyncOnce = true;

  const isSelectiveSync =
    typeof payload.subscriber_id === 'string' && payload.subscriber_id.length > 0;
  if (isSelectiveSync) {
    activeEventsSubscriberId = payload.subscriber_id!;
    lastSyncedWatchKey = pendingConnectWatchKey;
  } else {
    activeEventsSubscriberId = null;
    lastSyncedWatchKey = '';
  }

  const viewedSet = new Set(getViewedChatIds(state));
  const activeChatIds = new Set<string>();
  const snapshotsToHydrate = new Map<string, LiveTurnSnapshot>();
  const approvalsByChat = new Map<string, PendingApprovalInfo[] | undefined>();
  const now = Date.now();

  for (const snap of payload.turns) {
    if (!snap?.chat_id || deletedChatIds.has(snap.chat_id)) continue;
    if (completedRunIds.has(snap.run_id) || supersededRunIds.has(snap.run_id)) continue;

    activeChatIds.add(snap.chat_id);

    const isUnwatchedMetaSnap = isSelectiveSync && !viewedSet.has(snap.chat_id);
    if (!isUnwatchedMetaSnap || (snap.pending_approvals && snap.pending_approvals.length > 0)) {
      approvalsByChat.set(snap.chat_id, snap.pending_approvals);
    }
    if (
      isUnwatchedMetaSnap &&
      hasStreamControllers(snap.chat_id) &&
      Boolean(state.liveStreamsByChat[snap.chat_id])
    ) {
      continue;
    }

    const prevServerRunId = serverRunIds.get(snap.chat_id);
    const prevLastSeq = serverLastSeqs.get(snap.chat_id) ?? 0;
    const wasStub = unwatchedStubChatIds.has(snap.chat_id);
    const isAlreadyAhead =
      !wasStub &&
      prevServerRunId === snap.run_id &&
      prevLastSeq > snap.last_seq &&
      Boolean(state.liveStreamsByChat[snap.chat_id]);
    if (isAlreadyAhead) {
      continue;
    }

    if (isUnwatchedMetaSnap) {
      unwatchedStubChatIds.add(snap.chat_id);
    } else {
      unwatchedStubChatIds.delete(snap.chat_id);
    }

    const sharingPendingDirectRun =
      prevServerRunId === undefined && pendingIdleDirectRunIds.has(snap.chat_id);
    pendingIdleDirectRunIds.delete(snap.chat_id);
    serverRunIds.set(snap.chat_id, snap.run_id);
    serverLastSeqs.set(snap.chat_id, snap.last_seq);
    if (!sharingPendingDirectRun && prevServerRunId !== snap.run_id) {
      if (prevServerRunId !== undefined) {
        markRunSuperseded(prevServerRunId);
      }
      streamRunIds.set(snap.chat_id, nextRunId++);
      pendingDoneByChat.delete(snap.chat_id);
    }
    snapshotsToHydrate.set(snap.chat_id, snap);
  }

  const tokensByChat = new Map<string, number>();
  for (const [chatId, snap] of snapshotsToHydrate) {
    if (typeof snap.context_tokens === 'number' && Number.isFinite(snap.context_tokens)) {
      tokensByChat.set(chatId, Math.max(0, Math.round(snap.context_tokens)));
    }
  }

  const chatsToReconcile: string[] = [];
  const unknownTurnTracker = { hasUnknown: false };

  setState((prev) => {
    for (const chatId of activeChatIds) {
      if (!findChatOrSubagent(prev, chatId)) {
        unknownTurnTracker.hasUnknown = true;
        break;
      }
    }

    let chatsChanged = false;
    let subsChanged = false;
    let liveChanged = false;
    const nextLive = { ...prev.liveStreamsByChat };

    for (const [chatId, snap] of snapshotsToHydrate) {
      nextLive[chatId] = createLiveStreamFromSnapshot(
        snap,
        now,
        prev.liveStreamsByChat[chatId],
      );
      liveChanged = true;
    }

    for (const chatId of Object.keys(prev.liveStreamsByChat)) {
      if (activeChatIds.has(chatId)) continue;
      if (pendingDoneByChat.has(chatId)) continue;
      if (hasStreamControllers(chatId) && !serverRunIds.has(chatId)) continue;

      delete nextLive[chatId];
      liveChanged = true;
      clearServerRunTracking(chatId);
      chatsToReconcile.push(chatId);
    }

    let tokensChanged = false;
    let nextContextTokens = prev.contextTokensByChat;
    for (const [chatId, tokens] of tokensByChat) {
      if (prev.contextTokensByChat[chatId] !== tokens) {
        if (!tokensChanged) {
          nextContextTokens = { ...prev.contextTokensByChat };
          tokensChanged = true;
        }
        nextContextTokens[chatId] = tokens;
      }
    }

    const nextChats = prev.chats.map((chat) => {
      if (activeChatIds.has(chat.id)) {
        const nextTokens = tokensByChat.get(chat.id);
        const needStatus = chat.status !== 'generating';
        const needTokens = nextTokens !== undefined && chat.context_tokens !== nextTokens;
        if (needStatus || needTokens) {
          chatsChanged = true;
          return {
            ...chat,
            status: 'generating' as const,
            ...(needTokens ? { context_tokens: nextTokens } : {}),
          };
        }
        return chat;
      }
      if (chat.status === 'generating' && !nextLive[chat.id] && !hasStreamControllers(chat.id)) {
        chatsChanged = true;
        chatsToReconcile.push(chat.id);
        return { ...chat, status: 'idle' as const };
      }
      return chat;
    });

    const nextSubs: Record<string, ChatSummary[]> = {};
    for (const [rootId, list] of Object.entries(prev.subagentsByRoot)) {
      let rowChanged = false;
      const updatedList = list.map((sub) => {
        if (activeChatIds.has(sub.id)) {
          const nextTokens = tokensByChat.get(sub.id);
          const needStatus = sub.status !== 'generating';
          const needTokens = nextTokens !== undefined && sub.context_tokens !== nextTokens;
          if (needStatus || needTokens) {
            rowChanged = true;
            return {
              ...sub,
              status: 'generating' as const,
              ...(needTokens ? { context_tokens: nextTokens } : {}),
            };
          }
          return sub;
        }
        if (sub.status === 'generating' && !nextLive[sub.id] && !hasStreamControllers(sub.id)) {
          rowChanged = true;
          chatsToReconcile.push(sub.id);
          return { ...sub, status: 'idle' as const };
        }
        return sub;
      });
      nextSubs[rootId] = rowChanged ? updatedList : list;
      if (rowChanged) subsChanged = true;
    }

    let sideChatsChanged = false;
    const nextSideChats: Record<string, ChatSummary[]> = {};
    for (const [rootId, list] of Object.entries(prev.sideChatsByRoot)) {
      let rowChanged = false;
      const updatedList = list.map((sc) => {
        if (activeChatIds.has(sc.id)) {
          const nextTokens = tokensByChat.get(sc.id);
          const needStatus = sc.status !== 'generating';
          const needTokens = nextTokens !== undefined && sc.context_tokens !== nextTokens;
          if (needStatus || needTokens) {
            rowChanged = true;
            return {
              ...sc,
              status: 'generating' as const,
              ...(needTokens ? { context_tokens: nextTokens } : {}),
            };
          }
          return sc;
        }
        if (sc.status === 'generating' && !nextLive[sc.id] && !hasStreamControllers(sc.id)) {
          rowChanged = true;
          chatsToReconcile.push(sc.id);
          return { ...sc, status: 'idle' as const };
        }
        return sc;
      });
      nextSideChats[rootId] = rowChanged ? updatedList : list;
      if (rowChanged) sideChatsChanged = true;
    }

    let messagesEvicted = false;
    let nextMessages = prev.messagesByChat;
    let compactionsEvicted = false;
    let nextCompactions = prev.compactionsByChat;
    if (needsFullResync) {
      for (const id of Object.keys(prev.messagesByChat)) {
        if (
          id !== prev.activeChatId &&
          !isSubagentViewed(prev, id) &&
          !nextLive[id] &&
          !hasStreamControllers(id)
        ) {
          if (!messagesEvicted) {
            nextMessages = { ...prev.messagesByChat };
            messagesEvicted = true;
          }
          delete nextMessages[id];
        }
      }
      for (const id of Object.keys(prev.compactionsByChat)) {
        if (
          id !== prev.activeChatId &&
          !isSubagentViewed(prev, id) &&
          !nextLive[id] &&
          !hasStreamControllers(id)
        ) {
          if (!compactionsEvicted) {
            nextCompactions = { ...prev.compactionsByChat };
            compactionsEvicted = true;
          }
          delete nextCompactions[id];
        }
      }
    }

    let nextPendingApprovals = prev.pendingApprovalsByChat;
    for (const [chatId, approvals] of approvalsByChat) {
      nextPendingApprovals = setChatPendingApprovals(nextPendingApprovals, chatId, approvals);
    }
    for (const chatId of Object.keys(prev.pendingApprovalsByChat)) {
      if (activeChatIds.has(chatId)) continue;
      if (pendingDoneByChat.has(chatId)) continue;
      if (hasStreamControllers(chatId) && !serverRunIds.has(chatId)) continue;
      nextPendingApprovals = clearChatPendingApprovals(nextPendingApprovals, chatId);
    }
    const approvalsChanged = nextPendingApprovals !== prev.pendingApprovalsByChat;

    if (
      !chatsChanged &&
      !subsChanged &&
      !sideChatsChanged &&
      !liveChanged &&
      !tokensChanged &&
      !messagesEvicted &&
      !compactionsEvicted &&
      !approvalsChanged
    ) {
      return prev;
    }
    return {
      ...prev,
      chats: chatsChanged ? nextChats : prev.chats,
      subagentsByRoot: subsChanged ? nextSubs : prev.subagentsByRoot,
      sideChatsByRoot: sideChatsChanged ? nextSideChats : prev.sideChatsByRoot,
      contextTokensByChat: tokensChanged ? nextContextTokens : prev.contextTokensByChat,
      messagesByChat: messagesEvicted ? nextMessages : prev.messagesByChat,
      compactionsByChat: compactionsEvicted ? nextCompactions : prev.compactionsByChat,
      liveStreamsByChat: liveChanged ? nextLive : prev.liveStreamsByChat,
      pendingApprovalsByChat: approvalsChanged
        ? nextPendingApprovals
        : prev.pendingApprovalsByChat,
    };
  });

  for (const chatId of new Set(chatsToReconcile)) {
    if (
      chatId === state.activeChatId ||
      state.messagesByChat[chatId] !== undefined ||
      isSubagentViewed(state, chatId)
    ) {
      void refreshChatQuietly(chatId);
    }
  }

  if (
    activeEventsSubscriberId !== null &&
    getCanonicalWatchKey(state) !== lastSyncedWatchKey
  ) {
    void syncWatchedChatsWithBackend();
  }

  if (!hasInitialized || needsFullResync || unknownTurnTracker.hasUnknown) {
    void harnessActions.init();
    if (hasInitialized && !needsFullResync && unknownTurnTracker.hasUnknown && state.activeChatId) {
      void harnessActions.loadChatSubagents(state.activeChatId);
    }
  }
}

const BACKEND_RESTART_POLL_INTERVAL_MS = 750;
const BACKEND_RESTART_FIRST_PROBE_DELAY_MS = 350;
const BACKEND_RESTART_PROBE_TIMEOUT_MS = 2_500;
const BACKEND_RESTART_STUCK_TIMEOUT_MS = 20_000;
const BACKEND_RESTART_RECOVERY_INTERVAL_MS = 2_500;
const BACKEND_RESTART_TIMEOUT_ERROR =
  'Backend restart timed out — check the backend window or run start.bat';

let backendRestartPollTimer: number | null = null;
let backendRestartFirstProbeTimer: number | null = null;
let backendRestartRecoveryTimer: number | null = null;
let backendRestartProbeController: AbortController | null = null;
let backendRestartStartedAtMs: number | null = null;

function isStatusActivelyRestarting(status: SystemUpdateStatus | null | undefined): boolean {
  if (!status) return false;
  return (
    Boolean(status.restarting) ||
    Boolean(status.restart_pending && status.active_generating_chats === 0 && !status.stt_recording)
  );
}

function stopBackendTimeoutRecoveryPoll(): void {
  if (backendRestartRecoveryTimer !== null) {
    window.clearInterval(backendRestartRecoveryTimer);
    backendRestartRecoveryTimer = null;
  }
}

function stopBackendRestartMonitor(): void {
  if (backendRestartFirstProbeTimer !== null) {
    window.clearTimeout(backendRestartFirstProbeTimer);
    backendRestartFirstProbeTimer = null;
  }
  if (backendRestartPollTimer !== null) {
    window.clearInterval(backendRestartPollTimer);
    backendRestartPollTimer = null;
  }
  stopBackendTimeoutRecoveryPoll();
  if (backendRestartProbeController) {
    backendRestartProbeController.abort();
    backendRestartProbeController = null;
  }
  backendRestartStartedAtMs = null;
}

function startBackendTimeoutRecoveryPoll(): void {
  if (isHmrDisposed || backendRestartRecoveryTimer !== null) return;
  backendRestartRecoveryTimer = window.setInterval(() => {
    if (isHmrDisposed || state.error !== BACKEND_RESTART_TIMEOUT_ERROR) {
      stopBackendTimeoutRecoveryPoll();
      return;
    }
    if (typeof api.getSystemUpdateStatus !== 'function') {
      stopBackendTimeoutRecoveryPoll();
      return;
    }
    const controller = new AbortController();
    const timeoutId = window.setTimeout(() => controller.abort(), BACKEND_RESTART_PROBE_TIMEOUT_MS);
    void api
      .getSystemUpdateStatus(controller.signal)
      .then((status) => {
        if (isHmrDisposed) return;
        if (!isStatusActivelyRestarting(status)) {
          applyRecoveredSystemStatus(status);
          refreshNativeSttStatus();
          refreshSystemActivity();
          if (activeEventsSubscriberId === null) {
            restartGlobalEventSubscription();
          }
        }
      })
      .catch(() => {})
      .finally(() => {
        window.clearTimeout(timeoutId);
      });
  }, BACKEND_RESTART_RECOVERY_INTERVAL_MS);
}

function clearStaleRestartUiState(errorMessage?: string): void {
  setState((prev) => {
    const prevStatus = prev.systemUpdateStatus;
    const nextStatus =
      prevStatus && isStatusActivelyRestarting(prevStatus)
        ? {
            ...prevStatus,
            restarting: false,
            restart_pending: false,
          }
        : prevStatus;
    const nextError = errorMessage ?? prev.error;
    if (!prev.backendRestarting && nextStatus === prevStatus && nextError === prev.error) {
      return prev;
    }
    return {
      ...prev,
      backendRestarting: false,
      systemUpdateStatus: nextStatus,
      error: nextError,
    };
  });
}

function applyRecoveredSystemStatus(status: SystemUpdateStatus): void {
  stopBackendRestartMonitor();
  setState((prev) => ({
    ...prev,
    systemUpdateStatus: status,
    backendRestarting: false,
    error: prev.error === BACKEND_RESTART_TIMEOUT_ERROR ? null : prev.error,
  }));
}

function probeBackendRestartRecovery(): void {
  if (isHmrDisposed || typeof api.getSystemUpdateStatus !== 'function') {
    stopBackendRestartMonitor();
    return;
  }
  const startedAt = backendRestartStartedAtMs ?? Date.now();
  const elapsedMs = Date.now() - startedAt;

  if (backendRestartProbeController) {
    backendRestartProbeController.abort();
    backendRestartProbeController = null;
  }

  const controller = new AbortController();
  backendRestartProbeController = controller;
  const probeTimeout = window.setTimeout(() => controller.abort(), BACKEND_RESTART_PROBE_TIMEOUT_MS);

  void api
    .getSystemUpdateStatus(controller.signal)
    .then((status) => {
      if (isHmrDisposed || backendRestartProbeController !== controller) return;
      if (!isStatusActivelyRestarting(status)) {
        applyRecoveredSystemStatus(status);
        refreshNativeSttStatus();
        refreshSystemActivity();
        if (activeEventsSubscriberId === null) {
          restartGlobalEventSubscription();
        }
        return;
      }
      if (Date.now() - startedAt >= BACKEND_RESTART_STUCK_TIMEOUT_MS) {
        stopBackendRestartMonitor();
        clearStaleRestartUiState(BACKEND_RESTART_TIMEOUT_ERROR);
        restartGlobalEventSubscription();
        startBackendTimeoutRecoveryPoll();
      }
    })
    .catch(() => {
      if (isHmrDisposed || backendRestartProbeController !== controller) return;
      if (elapsedMs >= BACKEND_RESTART_STUCK_TIMEOUT_MS || Date.now() - startedAt >= BACKEND_RESTART_STUCK_TIMEOUT_MS) {
        stopBackendRestartMonitor();
        clearStaleRestartUiState(BACKEND_RESTART_TIMEOUT_ERROR);
        restartGlobalEventSubscription();
        startBackendTimeoutRecoveryPoll();
      }
    })
    .finally(() => {
      window.clearTimeout(probeTimeout);
      if (backendRestartProbeController === controller) {
        backendRestartProbeController = null;
      }
    });
}

function startBackendRestartMonitor(): void {
  if (isHmrDisposed) return;
  if (backendRestartStartedAtMs === null) {
    backendRestartStartedAtMs = Date.now();
  }
  if (backendRestartPollTimer === null) {
    backendRestartPollTimer = window.setInterval(() => {
      probeBackendRestartRecovery();
    }, BACKEND_RESTART_POLL_INTERVAL_MS);
  }
  if (backendRestartFirstProbeTimer === null) {
    backendRestartFirstProbeTimer = window.setTimeout(() => {
      backendRestartFirstProbeTimer = null;
      if (backendRestartStartedAtMs !== null) {
        probeBackendRestartRecovery();
      }
    }, BACKEND_RESTART_FIRST_PROBE_DELAY_MS);
  }
}

function refreshNativeSttStatus(): void {
  if (typeof api.getSttStatus !== 'function') return;
  if (!state.usageStatus || (state.usageStatus.enabled && state.usageStatus.mode === 'locked')) {
    return;
  }
  const requestedAtMs = Date.now();
  void api
    .getSttStatus()
    .then((status) => {
      const syncedAtMs = Date.now();
      setState((prev) => {
        if (prev.nativeSttSnapshot && prev.nativeSttSnapshot.requestedAtMs > requestedAtMs) {
          return prev;
        }
        return {
          ...prev,
          nativeSttSnapshot: { status, requestedAtMs, syncedAtMs },
        };
      });
    })
    .catch(() => {});
}

function refreshSystemActivity(): void {
  if (typeof api.getSystemActivity !== 'function') return;
  if (!state.usageStatus || (state.usageStatus.enabled && state.usageStatus.mode !== 'normal')) {
    return;
  }
  void api
    .getSystemActivity()
    .then((resp) => {
      if (!resp || !Array.isArray(resp.generating)) return;
      setState((prev) => {
        const nextActivity: Record<string, { lastActivityAtMs: number; queued: boolean }> = {};
        for (const entry of resp.generating) {
          if (!entry?.chat_id) continue;
          const prevEntry = prev.agentActivityByChat[entry.chat_id];
          const lastActivityAtMs =
            prevEntry && prevEntry.lastActivityAtMs > entry.last_activity_at_ms
              ? prevEntry.lastActivityAtMs
              : entry.last_activity_at_ms;
          nextActivity[entry.chat_id] = {
            lastActivityAtMs,
            queued: Boolean(entry.queued),
          };
        }
        for (const liveChatId of Object.keys(prev.liveStreamsByChat)) {
          if (!nextActivity[liveChatId] && prev.agentActivityByChat[liveChatId]) {
            nextActivity[liveChatId] = prev.agentActivityByChat[liveChatId];
          }
        }
        return {
          ...prev,
          agentActivityByChat: nextActivity,
        };
      });
    })
    .catch(() => {});
}

function refreshSystemStatusAndActivity(): void {
  refreshNativeSttStatus();
  if (typeof api.getSystemUpdateStatus === 'function') {
    void api
      .getSystemUpdateStatus()
      .then((status) => {
        const isRestarting = isStatusActivelyRestarting(status);
        if (isRestarting) {
          startBackendRestartMonitor();
          setState((prev) => ({
            ...prev,
            systemUpdateStatus: status,
            backendRestarting: true,
          }));
        } else {
          applyRecoveredSystemStatus(status);
        }
      })
      .catch(() => {});
  }

  refreshSystemActivity();
}

function restartGlobalEventSubscription(): void {
  if (isHmrDisposed) return;
  if (globalEventsController) {
    globalEventsController.abort();
    globalEventsController = null;
  }
  activeEventsSubscriberId = null;
  lastSyncedWatchKey = '';
  startGlobalEventSubscription();
}

function startGlobalEventSubscription(): void {
  if (globalEventsController || isHmrDisposed) return;
  const controller = new AbortController();
  globalEventsController = controller;

  void api
    .subscribeGlobalEvents(
      {
        onTerminalUpdated: (terminal) => {
          setState((prev) => {
            const exists = prev.terminals.some((t) => t.id === terminal.id);
            const nextTerminals = exists
              ? prev.terminals.map((t) => (t.id === terminal.id ? terminal : t))
              : [...prev.terminals, terminal];
            return { ...prev, terminals: nextTerminals };
          });
        },
        onTerminalRemoved: ({ id }) => {
          setState((prev) => {
            if (!prev.terminals.some((t) => t.id === id)) return prev;
            return {
              ...prev,
              terminals: prev.terminals.filter((t) => t.id !== id),
            };
          });
        },
        onProjectsChanged: () => {
          void harnessActions.refreshProjects();
        },
        onTitleUpdated: (payload) => {
          applyChatTitleUpdate(payload.chat_id, payload.title);
        },
        onChatCreated: (chat) => {
          if (!chat?.id || deletedChatIds.has(chat.id)) return;
          setState((prev) => {
            const isStreaming = Boolean(prev.liveStreamsByChat[chat.id]);
            const normalized: ChatSummary =
              isStreaming && chat.status !== 'generating'
                ? { ...chat, status: 'generating' }
                : chat;
            const nextContextTokens =
              typeof chat.context_tokens === 'number' && Number.isFinite(chat.context_tokens)
                ? {
                    ...prev.contextTokensByChat,
                    [chat.id]: Math.max(0, Math.round(chat.context_tokens)),
                  }
                : prev.contextTokensByChat;
            if (chat.is_side_chat) {
              return {
                ...prev,
                sideChatsByRoot: upsertSubagentInMap(prev.sideChatsByRoot, normalized, isStreaming),
                contextTokensByChat: nextContextTokens,
              };
            }
            if (chat.parent_chat_id) {
              return {
                ...prev,
                subagentsByRoot: upsertSubagentInMap(prev.subagentsByRoot, normalized, isStreaming),
                contextTokensByChat: nextContextTokens,
              };
            }
            const exists = prev.chats.some((c) => c.id === chat.id);
            return {
              ...prev,
              chats: exists
                ? prev.chats.map((c) => (c.id === chat.id ? normalized : c))
                : [normalized, ...prev.chats],
              contextTokensByChat: nextContextTokens,
            };
          });
        },
        onChatUpdated: (chat) => {
          if (!chat?.id || deletedChatIds.has(chat.id)) return;
          setState((prev) => {
            const isStreaming = Boolean(prev.liveStreamsByChat[chat.id]);
            const synced: ChatSummary =
              isStreaming && chat.status !== 'generating'
                ? { ...chat, status: 'generating' }
                : chat;
            const nextContextTokens =
              typeof chat.context_tokens === 'number' && Number.isFinite(chat.context_tokens)
                ? {
                    ...prev.contextTokensByChat,
                    [chat.id]: Math.max(0, Math.round(chat.context_tokens)),
                  }
                : prev.contextTokensByChat;
            const nextActivity =
              synced.status !== 'generating' && !isStreaming
                ? clearAgentActivity(prev.agentActivityByChat, chat.id)
                : prev.agentActivityByChat;
            if (chat.is_side_chat) {
              return {
                ...prev,
                sideChatsByRoot: upsertSubagentInMap(prev.sideChatsByRoot, synced, isStreaming),
                contextTokensByChat: nextContextTokens,
                agentActivityByChat: nextActivity,
              };
            }
            if (chat.parent_chat_id) {
              return {
                ...prev,
                subagentsByRoot: upsertSubagentInMap(prev.subagentsByRoot, synced, isStreaming),
                contextTokensByChat: nextContextTokens,
                agentActivityByChat: nextActivity,
              };
            }
            const exists = prev.chats.some((c) => c.id === chat.id);
            return {
              ...prev,
              chats: exists
                ? prev.chats.map((c) => (c.id === chat.id ? synced : c))
                : [synced, ...prev.chats],
              contextTokensByChat: nextContextTokens,
              agentActivityByChat: nextActivity,
            };
          });
        },
        onChatDeleted: ({ id }) => {
          if (!id) return;
          const childSubIds = (state.subagentsByRoot[id] ?? []).map((s) => s.id);
          const childSideIds = (state.sideChatsByRoot[id] ?? []).map((s) => s.id);
          const allRemoved = [id, ...childSubIds, ...childSideIds];
          for (const rid of allRemoved) {
            deletedChatIds.add(rid);
            abortStreamControllers(rid);
            streamRunIds.delete(rid);
            clearServerRunTracking(rid);
            pendingDoneByChat.delete(rid);
          }

          const followUp: { nextChatId: string | null } = { nextChatId: null };
          setState((prev) => {
            const extraSubIds = (prev.subagentsByRoot[id] ?? []).map((s) => s.id);
            const extraSideIds = (prev.sideChatsByRoot[id] ?? []).map((s) => s.id);
            const fullRemoved = new Set([...allRemoved, ...extraSubIds, ...extraSideIds]);
            for (const rid of fullRemoved) {
              deletedChatIds.add(rid);
              viewedChatLru.delete(rid);
              unwatchedStubChatIds.delete(rid);
            }

            const remainingChats = prev.chats.filter((c) => c.id !== id);
            const nextMessages = { ...prev.messagesByChat };
            const nextCompactions = { ...prev.compactionsByChat };
            const nextContextTokens = { ...prev.contextTokensByChat };
            const nextQueued = { ...prev.queuedSteersByChat };
            const nextLive = { ...prev.liveStreamsByChat };
            const nextActivity = { ...prev.agentActivityByChat };
            const nextDrafts = { ...prev.composerDraftByChat };
            const nextDraftImages = { ...prev.composerImagesByChat };
            const nextTasks = { ...prev.tasksByChat };
            const nextTaskStates = { ...prev.taskStateByChat };
            for (const rid of fullRemoved) {
              delete nextMessages[rid];
              delete nextCompactions[rid];
              delete nextContextTokens[rid];
              delete nextQueued[rid];
              delete nextLive[rid];
              delete nextActivity[rid];
              delete nextDrafts[rid];
              delete nextDraftImages[rid];
              delete nextTasks[rid];
              delete nextTaskStates[rid];
            }

            const nextSubsByRoot = { ...prev.subagentsByRoot };
            const nextSideByRoot = { ...prev.sideChatsByRoot };
            const nextAgentMsgs = { ...prev.agentMessagesByRoot };
            const nextActiveSub = { ...prev.activeSubagentIdByRoot };
            const nextTabsByRoot = { ...prev.rightPanelTabsByRoot };
            const nextActiveTabByRoot = { ...prev.activeRightTabIdByRoot };

            delete nextSubsByRoot[id];
            delete nextSideByRoot[id];
            delete nextAgentMsgs[id];
            delete nextActiveSub[id];
            delete nextTabsByRoot[id];
            delete nextActiveTabByRoot[id];

            let nextActive = prev.activeChatId;
            if (prev.activeChatId === id) {
              nextActive = remainingChats[0]?.id ?? null;
              followUp.nextChatId = nextActive;
            }

            return {
              ...prev,
              chats: remainingChats,
              activeChatId: nextActive,
              subagentsByRoot: nextSubsByRoot,
              sideChatsByRoot: nextSideByRoot,
              agentMessagesByRoot: nextAgentMsgs,
              tasksByChat: nextTasks,
              taskStateByChat: nextTaskStates,
              activeSubagentIdByRoot: nextActiveSub,
              rightPanelTabsByRoot: nextTabsByRoot,
              activeRightTabIdByRoot: nextActiveTabByRoot,
              messagesByChat: nextMessages,
              compactionsByChat: nextCompactions,
              contextTokensByChat: nextContextTokens,
              queuedSteersByChat: nextQueued,
              liveStreamsByChat: nextLive,
              pendingApprovalsByChat: clearChatsPendingApprovals(
                prev.pendingApprovalsByChat,
                fullRemoved,
              ),
              agentActivityByChat: nextActivity,
              composerDraftByChat: nextDrafts,
              composerImagesByChat: nextDraftImages,
              errorsByChat: withoutChatErrors(prev.errorsByChat, fullRemoved),
            };
          });

          if (followUp.nextChatId !== null) {
            void harnessActions.selectChat(followUp.nextChatId);
          }
        },
        onSubagentUpdated: (subagent) => {
          if (deletedChatIds.has(subagent.id)) return;
          const applyUpdate =
            Boolean(state.liveStreamsByChat[subagent.id]) ||
            subagent.status === 'generating' ||
            Object.keys(state.liveStreamsByChat).length > 0
              ? setStateBatched
              : setState;
          applyUpdate((prev) => {
            const isStreaming = Boolean(prev.liveStreamsByChat[subagent.id]);
            const nextContextTokens =
              typeof subagent.context_tokens === 'number' &&
              Number.isFinite(subagent.context_tokens)
                ? {
                    ...prev.contextTokensByChat,
                    [subagent.id]: Math.max(0, Math.round(subagent.context_tokens)),
                  }
                : prev.contextTokensByChat;
            const nextActivity =
              subagent.status !== 'generating' && !isStreaming
                ? clearAgentActivity(prev.agentActivityByChat, subagent.id)
                : prev.agentActivityByChat;
            if (subagent.is_side_chat) {
              return {
                ...prev,
                sideChatsByRoot: upsertSubagentInMap(prev.sideChatsByRoot, subagent, isStreaming),
                contextTokensByChat: nextContextTokens,
                agentActivityByChat: nextActivity,
              };
            }
            return {
              ...prev,
              subagentsByRoot: upsertSubagentInMap(prev.subagentsByRoot, subagent, isStreaming),
              contextTokensByChat: nextContextTokens,
              agentActivityByChat: nextActivity,
            };
          });
        },
        onSubagentsRemoved: ({ root_chat_id: rootId, chat_ids: removedIds }) => {
          const removedSet = new Set(removedIds);
          for (const rid of removedIds) {
            deletedChatIds.add(rid);
            viewedChatLru.delete(rid);
            unwatchedStubChatIds.delete(rid);
            abortStreamControllers(rid);
            streamRunIds.delete(rid);
            clearServerRunTracking(rid);
            pendingDoneByChat.delete(rid);
          }

          const tabToLoadRef: {
            value: { rootId: string; chatId: string; kind: 'side_chat' | 'subagent' } | null;
          } = { value: null };

          setState((prev) => {
            const prevSubs = prev.subagentsByRoot[rootId] ?? [];
            const nextSubsForRoot = prevSubs.filter((s) => !removedSet.has(s.id));
            const prevSide = prev.sideChatsByRoot[rootId] ?? [];
            const nextSideForRoot = prevSide.filter((s) => !removedSet.has(s.id));
            const prevEdges = prev.agentMessagesByRoot[rootId] ?? [];
            const nextEdgesForRoot = prevEdges.filter(
              (e) => !removedSet.has(e.sender_chat_id) && !removedSet.has(e.recipient_chat_id),
            );

            const nextMessages = { ...prev.messagesByChat };
            const nextCompactions = { ...prev.compactionsByChat };
            const nextContextTokens = { ...prev.contextTokensByChat };
            const nextQueued = { ...prev.queuedSteersByChat };
            const nextLive = { ...prev.liveStreamsByChat };
            const nextDrafts = { ...prev.composerDraftByChat };
            const nextDraftImages = { ...prev.composerImagesByChat };
            for (const rid of removedIds) {
              delete nextMessages[rid];
              delete nextCompactions[rid];
              delete nextContextTokens[rid];
              delete nextQueued[rid];
              delete nextLive[rid];
              delete nextDrafts[rid];
              delete nextDraftImages[rid];
            }

            const { nextTabs, nextActiveTabId } = removeTabsAndPickActive(
              prev.rightPanelTabsByRoot[rootId],
              prev.activeRightTabIdByRoot[rootId],
              removedSet,
            );

            const nextActiveSubId = isChatRightTabId(nextActiveTabId) ? nextActiveTabId : null;
            const nextActiveSubByRoot =
              (prev.activeSubagentIdByRoot[rootId] ?? null) !== nextActiveSubId
                ? { ...prev.activeSubagentIdByRoot, [rootId]: nextActiveSubId }
                : prev.activeSubagentIdByRoot;

            if (
              rootId === prev.activeChatId &&
              isChatRightTabId(nextActiveTabId) &&
              nextMessages[nextActiveTabId] === undefined
            ) {
              const nextTab = nextTabs.find((t) => t.id === nextActiveTabId);
              const kind: 'side_chat' | 'subagent' =
                nextTab?.kind === 'side_chat'
                  ? 'side_chat'
                  : nextTab?.kind === 'subagent'
                    ? 'subagent'
                    : nextSideForRoot.some((s) => s.id === nextActiveTabId)
                      ? 'side_chat'
                      : 'subagent';
              tabToLoadRef.value = { rootId, chatId: nextActiveTabId, kind };
            }

            return {
              ...prev,
              subagentsByRoot: { ...prev.subagentsByRoot, [rootId]: nextSubsForRoot },
              sideChatsByRoot: { ...prev.sideChatsByRoot, [rootId]: nextSideForRoot },
              agentMessagesByRoot: { ...prev.agentMessagesByRoot, [rootId]: nextEdgesForRoot },
              activeSubagentIdByRoot: nextActiveSubByRoot,
              rightPanelTabsByRoot: { ...prev.rightPanelTabsByRoot, [rootId]: nextTabs },
              activeRightTabIdByRoot: {
                ...prev.activeRightTabIdByRoot,
                [rootId]: nextActiveTabId,
              },
              messagesByChat: nextMessages,
              compactionsByChat: nextCompactions,
              contextTokensByChat: nextContextTokens,
              queuedSteersByChat: nextQueued,
              liveStreamsByChat: nextLive,
              pendingApprovalsByChat: clearChatsPendingApprovals(
                prev.pendingApprovalsByChat,
                removedIds,
              ),
              composerDraftByChat: nextDrafts,
              composerImagesByChat: nextDraftImages,
              errorsByChat: withoutChatErrors(prev.errorsByChat, removedIds),
            };
          });

          const tabToLoad = tabToLoadRef.value;
          if (tabToLoad && !inFlightRightTabLoads.has(tabToLoad.chatId)) {
            void harnessActions.openRightPanelChatTab(tabToLoad.chatId, tabToLoad.kind, {
              preservePanelOpen: true,
              explicitRootId: tabToLoad.rootId,
            });
          }
        },
        onSubagentMessagesRewound: ({ root_chat_id: rootId, chat_id: subId, from_seq: fromSeq }) => {
          setState((prev) => {
            const existingMsgs = prev.messagesByChat[subId];
            const existingCompactions = prev.compactionsByChat[subId];
            if (!existingMsgs && !existingCompactions) return prev;
            return {
              ...prev,
              messagesByChat: existingMsgs
                ? {
                    ...prev.messagesByChat,
                    [subId]: existingMsgs.filter((m) => m.seq < fromSeq),
                  }
                : prev.messagesByChat,
              compactionsByChat: existingCompactions
                ? {
                    ...prev.compactionsByChat,
                    [subId]: existingCompactions.filter((c) => c.after_seq < fromSeq),
                  }
                : prev.compactionsByChat,
            };
          });
          void harnessActions.loadChatSubagents(rootId);
        },
        onAgentMessageSent: (edge) => {
          if (!edge.root_chat_id) return;
          setStateBatched((prev) => ({
            ...prev,
            agentMessagesByRoot: {
              ...prev.agentMessagesByRoot,
              [edge.root_chat_id]: appendUniqueAgentMessage(
                prev.agentMessagesByRoot[edge.root_chat_id],
                edge,
              ),
            },
          }));
        },
        onChatTasksUpdated: ({ chat_id, tasks, state: taskState }) => {
          if (!chat_id || deletedChatIds.has(chat_id)) return;
          setState((prev) => ({
            ...prev,
            tasksByChat: {
              ...prev.tasksByChat,
              [chat_id]: tasks,
            },
            taskStateByChat: {
              ...prev.taskStateByChat,
              [chat_id]: taskState ?? null,
            },
          }));
        },
        onTurnFileChangesUpdated: (payload) => {
          if (!payload.chat_id || deletedChatIds.has(payload.chat_id)) return;
          setState((prev) => {
            const pathsToBump = [
              ...payload.touched_paths,
              ...payload.file_changes.map((f) => f.path),
            ];
            const nextRevisions = bumpFileRevisions(prev.fileRevisionByPath, pathsToBump);
            const existingLive = prev.liveStreamsByChat[payload.chat_id];
            const nextLiveByChat = existingLive
              ? {
                  ...prev.liveStreamsByChat,
                  [payload.chat_id]: {
                    ...existingLive,
                    fileChanges: payload.file_changes,
                  },
                }
              : prev.liveStreamsByChat;
            const existingMessages = prev.messagesByChat[payload.chat_id];
            const updatedMessages = applyTurnFileChangesToMessages(
              existingMessages,
              payload.turn_seq,
              payload.file_changes,
            );
            const nextMessagesByChat =
              updatedMessages && updatedMessages !== existingMessages
                ? {
                    ...prev.messagesByChat,
                    [payload.chat_id]: updatedMessages,
                  }
                : prev.messagesByChat;
            if (
              nextRevisions === prev.fileRevisionByPath &&
              nextLiveByChat === prev.liveStreamsByChat &&
              nextMessagesByChat === prev.messagesByChat
            ) {
              return prev;
            }
            return {
              ...prev,
              fileRevisionByPath: nextRevisions,
              liveStreamsByChat: nextLiveByChat,
              messagesByChat: nextMessagesByChat,
            };
          });
        },
        onFilesChanged: (payload) => {
          if (!payload.paths || payload.paths.length === 0) return;
          setState((prev) => {
            const nextRevisions = bumpFileRevisions(prev.fileRevisionByPath, payload.paths);
            if (nextRevisions === prev.fileRevisionByPath) return prev;
            return {
              ...prev,
              fileRevisionByPath: nextRevisions,
            };
          });
        },
        onActiveTurnsSync: (payload) => {
          handleActiveTurnsSync(payload);
        },
        onTurnEvent: (payload) => {
          handleGlobalTurnEvent(payload);
        },
        onWakeupTurnEvent: (payload) => {
          handleGlobalTurnEvent(payload);
        },
        onSystemUpdateChanged: (status) => {
          let nextRestarting = false;
          setState((prev) => {
            nextRestarting =
              typeof status.restarting === 'boolean'
                ? isStatusActivelyRestarting(status)
                : isStatusActivelyRestarting(status) ||
                  (prev.backendRestarting && status.restart_pending);
            return {
              ...prev,
              systemUpdateStatus: status,
              backendRestarting: nextRestarting,
              error:
                !nextRestarting && prev.error === BACKEND_RESTART_TIMEOUT_ERROR
                  ? null
                  : prev.error,
            };
          });
          if (nextRestarting) {
            startBackendRestartMonitor();
          } else {
            stopBackendRestartMonitor();
          }
        },
        onAgentActivity: (ev) => {
          setStateBatched((prev) => ({
            ...prev,
            agentActivityByChat: {
              ...prev.agentActivityByChat,
              [ev.chat_id]: {
                lastActivityAtMs: ev.last_activity_at_ms,
                queued: ev.queued,
              },
            },
          }));
        },
        onChatWorkCompleted: (payload) => {
          handleBrowserCompletionNotification(payload);
        },
        onChatFocusRequested: (payload) => {
          harnessActions.focusChatFromNotification(payload);
        },
        onUsageGuardUpdated: (status) => {
          harnessActions.applyUsageStatus(status);
        },
        onUrgentOwnerAlert: (payload) => {
          handleBrowserUrgentAlert(payload);
        },
        onToolApprovalRequired: (approval) => {
          if (!approval?.chat_id || !approval.tool_call_id || deletedChatIds.has(approval.chat_id)) {
            return;
          }
          setState((prev) => ({
            ...prev,
            pendingApprovalsByChat: upsertPendingApproval(prev.pendingApprovalsByChat, approval),
          }));
        },
        onToolApprovalResolved: (payload) => {
          if (!payload?.chat_id || !payload.tool_call_id) return;
          setState((prev) => {
            const nextApprovals = removePendingApproval(
              prev.pendingApprovalsByChat,
              payload.chat_id,
              payload.tool_call_id,
            );
            if (nextApprovals === prev.pendingApprovalsByChat) return prev;
            return {
              ...prev,
              pendingApprovalsByChat: nextApprovals,
            };
          });
        },
        onConnect: () => {
          refreshSystemStatusAndActivity();
        },
        onDisconnect: () => {
          activeEventsSubscriberId = null;
          lastSyncedWatchKey = '';
        },
      },
      controller.signal,
      {
        selective: true,
        getInitialWatchIds: () => {
          activeEventsSubscriberId = null;
          lastSyncedWatchKey = '';
          const ids = getViewedChatIds(state);
          pendingConnectWatchKey = getCanonicalWatchKey(state);
          return ids;
        },
      },
    )
    .catch(() => {})
    .finally(() => {
      if (globalEventsController === controller) {
        globalEventsController = null;
        activeEventsSubscriberId = null;
        lastSyncedWatchKey = '';
      }
    });
}

export const harnessActions = {
  async init(): Promise<void> {
    if (activeInitPromise) {
      initQueuedAfterCurrent = true;
      return activeInitPromise;
    }

    const run = (async () => {
      startGlobalEventSubscription();

      let usageStatus = state.usageStatus;
      if (typeof api.getUsageStatus === 'function') {
        try {
          usageStatus = await api.getUsageStatus();
          if (usageStatus) {
            harnessActions.applyUsageStatus(usageStatus, { skipAutoInit: true });
          }
        } catch {
          // Keep previous usage status if endpoint temporarily fails during startup.
        }
      }

      if (usageStatus?.enabled && usageStatus.mode === 'locked') {
        setState((prev) => ({
          ...prev,
          loadingChats: false,
          loadingMessages: false,
          settingsOpen: false,
          rightPanelOpen: false,
          error: null,
        }));
        return;
      }

      if (usageStatus?.enabled && usageStatus.mode === 'urgent' && usageStatus.urgent_session) {
        const urgentChatId = usageStatus.urgent_session.chat_id;
        setState((prev) => ({
          ...prev,
          loadingChats: false,
          settingsOpen: false,
          rightPanelOpen: false,
          error: null,
        }));
        await harnessActions.loadUrgentChatOnly(urgentChatId);
        return;
      }

      refreshSystemStatusAndActivity();
      const showInitialLoader = !hasInitialized && state.chats.length === 0;
      setState((prev) => ({
        ...prev,
        loadingChats: showInitialLoader ? true : prev.loadingChats,
        error: null,
      }));
      try {
        const [providers, projects, chats, sideChats, terminals] = await Promise.all([
          api.listProviders(),
          api.listProjects(),
          api.listChats(),
          typeof api.listSideChats === 'function'
            ? api.listSideChats().catch((err) => {
                if ((err as { status?: number })?.status === 404) {
                  return null;
                }
                throw err;
              })
            : Promise.resolve(null),
          api.listTerminals(),
        ]);
        hasInitialized = true;
        if (sideChats !== null) {
          hasLoadedAllSideChats = true;
        }
        let chatToOpen: string | null = null;
        let refreshExistingActive = false;
        const storedSelection =
          readPersistedActiveChatSelection() ?? initialStoredSelection;
        const storedProjectId = readPersistedActiveProjectId() ?? initialStoredProjectId;

        setState((prev) => {
          const visibleChats = chats.filter((c) => !deletedChatIds.has(c.id));
          const mergedChats = [
            ...prev.chats.filter(
              (existing) =>
                !deletedChatIds.has(existing.id) &&
                !visibleChats.some((c) => c.id === existing.id) &&
                hasStreamControllers(existing.id),
            ),
            ...visibleChats,
          ].map((chat) =>
            prev.liveStreamsByChat[chat.id] && chat.status !== 'generating'
              ? { ...chat, status: 'generating' as const }
              : chat,
          );

          let nextSideChatsByRoot = prev.sideChatsByRoot;
          if (sideChats !== null) {
            const grouped: Record<string, ChatSummary[]> = {};
            const seenSideIds = new Set<string>();
            for (const sc of sideChats) {
              if (!sc.root_chat_id || deletedChatIds.has(sc.id) || deletedChatIds.has(sc.root_chat_id)) {
                continue;
              }
              seenSideIds.add(sc.id);
              const synced =
                prev.liveStreamsByChat[sc.id] && sc.status !== 'generating'
                  ? { ...sc, status: 'generating' as const }
                  : sc;
              const bucket = grouped[sc.root_chat_id];
              if (bucket) {
                bucket.push(synced);
              } else {
                grouped[sc.root_chat_id] = [synced];
              }
            }
            for (const [rootId, existingList] of Object.entries(prev.sideChatsByRoot)) {
              if (deletedChatIds.has(rootId)) continue;
              for (const existing of existingList) {
                if (
                  !deletedChatIds.has(existing.id) &&
                  !seenSideIds.has(existing.id) &&
                  hasStreamControllers(existing.id)
                ) {
                  const synced =
                    prev.liveStreamsByChat[existing.id] && existing.status !== 'generating'
                      ? { ...existing, status: 'generating' as const }
                      : existing;
                  const bucket = grouped[rootId];
                  if (bucket) {
                    bucket.push(synced);
                  } else {
                    grouped[rootId] = [synced];
                  }
                }
              }
            }
            nextSideChatsByRoot = grouped;
          }

          const hasNewChatDraft = (prev.composerDraftByChat['']?.length ?? 0) > 0;
          const shouldStayOnNewChat =
            prev.activeChatId === null &&
            (storedSelection === '' || (storedSelection === undefined && hasNewChatDraft));

          const candidateActive = shouldStayOnNewChat
            ? null
            : (prev.activeChatId ?? (storedSelection || null));
          const preservedActive =
            candidateActive &&
            !deletedChatIds.has(candidateActive) &&
            mergedChats.some((c) => c.id === candidateActive)
              ? candidateActive
              : null;

          let nextActiveChatId = preservedActive;
          if (!shouldStayOnNewChat && nextActiveChatId === null && mergedChats.length > 0) {
            nextActiveChatId = mergedChats[0].id;
          }

          if (nextActiveChatId !== null) {
            chatToOpen = nextActiveChatId;
            refreshExistingActive = prev.messagesByChat[nextActiveChatId] !== undefined;
          }

          const nextContextTokens = { ...prev.contextTokensByChat };
          for (const chat of mergedChats) {
            if (typeof chat.context_tokens === 'number' && Number.isFinite(chat.context_tokens)) {
              nextContextTokens[chat.id] = Math.max(0, Math.round(chat.context_tokens));
            }
          }
          if (sideChats !== null) {
            for (const list of Object.values(nextSideChatsByRoot)) {
              for (const sc of list) {
                if (typeof sc.context_tokens === 'number' && Number.isFinite(sc.context_tokens)) {
                  nextContextTokens[sc.id] = Math.max(0, Math.round(sc.context_tokens));
                }
              }
            }
          }

          const activeChatSummary =
            nextActiveChatId !== null
              ? (mergedChats.find((c) => c.id === nextActiveChatId) ?? null)
              : null;
          const candidateProjectId =
            nextActiveChatId !== null
              ? (activeChatSummary ? (activeChatSummary.project_id ?? null) : prev.activeProjectId)
              : (prev.activeProjectId ?? storedProjectId);
          const nextActiveProjectId =
            candidateProjectId && projects.some((p) => p.id === candidateProjectId)
              ? candidateProjectId
              : null;

          return {
            ...prev,
            providers,
            projects,
            activeProjectId: nextActiveProjectId,
            chats: mergedChats,
            sideChatsByRoot: nextSideChatsByRoot,
            activeChatId: nextActiveChatId,
            contextTokensByChat: nextContextTokens,
            terminals,
            loadingChats: false,
            loadingMessages: nextActiveChatId === null ? false : prev.loadingMessages,
            error: null,
          };
        });

        persistActiveChatId(state.activeChatId);
        persistActiveProjectId(state.activeProjectId);

        if (chatToOpen !== null) {
          if (refreshExistingActive) {
            await Promise.all([
              refreshChatQuietly(chatToOpen),
              harnessActions.loadChatSubagents(chatToOpen),
              harnessActions.loadChatTasks(chatToOpen),
            ]);
            if (state.activeChatId === chatToOpen) {
              const openTabId = state.activeRightTabIdByRoot[chatToOpen];
              if (isChatRightTabId(openTabId) && !deletedChatIds.has(openTabId)) {
                if (state.messagesByChat[openTabId] === undefined) {
                  if (!inFlightRightTabLoads.has(openTabId)) {
                    const existingTab = (state.rightPanelTabsByRoot[chatToOpen] ?? []).find(
                      (t) => t.id === openTabId,
                    );
                    const isSide =
                      existingTab?.kind === 'side_chat' ||
                      (state.sideChatsByRoot[chatToOpen] ?? []).some((s) => s.id === openTabId);
                    void harnessActions.openRightPanelChatTab(
                      openTabId,
                      isSide ? 'side_chat' : 'subagent',
                      { preservePanelOpen: true, explicitRootId: chatToOpen },
                    );
                  }
                } else {
                  void refreshChatQuietly(openTabId);
                }
              }
            }
          } else {
            await harnessActions.selectChat(chatToOpen);
          }
        }
      } catch (err) {
        setState((prev) => ({
          ...prev,
          loadingChats: false,
          error: toErrorMessage(err),
        }));
      }
    })();

    activeInitPromise = run.finally(() => {
      if (activeInitPromise === run) {
        activeInitPromise = null;
      }
      if (initQueuedAfterCurrent && !isHmrDisposed) {
        initQueuedAfterCurrent = false;
        void harnessActions.init();
      }
    });
    return activeInitPromise;
  },

  async loadChatSubagents(rootChatId: string): Promise<void> {
    if (!rootChatId || deletedChatIds.has(rootChatId)) return;
    try {
      const swarm = await api.getChatSubagents(rootChatId);
      if (deletedChatIds.has(rootChatId)) return;
      const sideIds = new Set((swarm.side_chats ?? []).map((sc) => sc.id));
      const subIds = new Set(swarm.subagents.map((sub) => sub.id));
      setState((prev) => {
        const syncedSubs = swarm.subagents.map((sub) =>
          prev.liveStreamsByChat[sub.id] && sub.status !== 'generating'
            ? { ...sub, status: 'generating' as const }
            : sub,
        );
        const syncedSides = (swarm.side_chats ?? []).map((sc) =>
          prev.liveStreamsByChat[sc.id] && sc.status !== 'generating'
            ? { ...sc, status: 'generating' as const }
            : sc,
        );
        const existingTabs = prev.rightPanelTabsByRoot[swarm.root_chat_id];
        let nextTabsByRoot = prev.rightPanelTabsByRoot;
        if (existingTabs && existingTabs.length > 0) {
          let tabsChanged = false;
          const reconciledTabs = existingTabs.map((tab) => {
            if (
              tab.kind === 'graph' ||
              tab.kind === 'tasks' ||
              tab.kind === 'file' ||
              tab.kind === 'browser'
            ) {
              return tab;
            }
            const resolvedKind: 'side_chat' | 'subagent' = sideIds.has(tab.chatId)
              ? 'side_chat'
              : subIds.has(tab.chatId)
                ? 'subagent'
                : tab.kind;
            if (resolvedKind !== tab.kind) {
              tabsChanged = true;
              return { ...tab, kind: resolvedKind };
            }
            return tab;
          });
          if (tabsChanged) {
            nextTabsByRoot = {
              ...prev.rightPanelTabsByRoot,
              [swarm.root_chat_id]: reconciledTabs,
            };
          }
        }
        const nextContextTokens = { ...prev.contextTokensByChat };
        for (const sub of syncedSubs) {
          if (typeof sub.context_tokens === 'number' && Number.isFinite(sub.context_tokens)) {
            nextContextTokens[sub.id] = Math.max(0, Math.round(sub.context_tokens));
          }
        }
        for (const sc of syncedSides) {
          if (typeof sc.context_tokens === 'number' && Number.isFinite(sc.context_tokens)) {
            nextContextTokens[sc.id] = Math.max(0, Math.round(sc.context_tokens));
          }
        }
        return {
          ...prev,
          subagentsByRoot: {
            ...prev.subagentsByRoot,
            [swarm.root_chat_id]: syncedSubs,
          },
          sideChatsByRoot: {
            ...prev.sideChatsByRoot,
            [swarm.root_chat_id]: syncedSides,
          },
          agentMessagesByRoot: {
            ...prev.agentMessagesByRoot,
            [swarm.root_chat_id]: swarm.messages,
          },
          contextTokensByChat: nextContextTokens,
          rightPanelTabsByRoot: nextTabsByRoot,
        };
      });
      if (state.activeChatId === swarm.root_chat_id) {
        const openTabId = state.activeRightTabIdByRoot[swarm.root_chat_id];
        if (
          isChatRightTabId(openTabId) &&
          state.messagesByChat[openTabId] === undefined &&
          !inFlightRightTabLoads.has(openTabId) &&
          (sideIds.has(openTabId) || subIds.has(openTabId))
        ) {
          void harnessActions.openRightPanelChatTab(
            openTabId,
            sideIds.has(openTabId) ? 'side_chat' : 'subagent',
            { preservePanelOpen: true, explicitRootId: swarm.root_chat_id },
          );
        }
      }
    } catch {
      // Ignore transient swarm load errors
    }
  },

  setRightPanelOpen(open: boolean): void {
    setState((prev) => (prev.rightPanelOpen === open ? prev : { ...prev, rightPanelOpen: open }));
  },

  toggleRightPanel(): void {
    setState((prev) => ({ ...prev, rightPanelOpen: !prev.rightPanelOpen }));
  },

  setRightPanelView(view: RightPanelView): void {
    setState((prev) => (prev.rightPanelView === view ? prev : { ...prev, rightPanelView: view }));
  },

  openRightPanelLauncher(): void {
    setState((prev) => {
      const rootKey = prev.activeChatId ?? LANDING_RIGHT_PANEL_KEY;
      return {
        ...prev,
        rightPanelOpen: true,
        rightPanelView: 'home',
        activeRightTabIdByRoot: { ...prev.activeRightTabIdByRoot, [rootKey]: null },
      };
    });
  },

  openSubagentsGraph(): void {
    setState((prev) => {
      const rootKey = prev.activeChatId ?? LANDING_RIGHT_PANEL_KEY;
      const existingTabs = prev.rightPanelTabsByRoot[rootKey] ?? [];
      const hasGraph = existingTabs.some((t) => t.id === 'graph');
      const nextTabs: RightPanelTab[] = hasGraph
        ? existingTabs
        : [...existingTabs, { id: 'graph', kind: 'graph' }];
      return {
        ...prev,
        rightPanelOpen: true,
        rightPanelView: 'subagents',
        rightPanelTabsByRoot: { ...prev.rightPanelTabsByRoot, [rootKey]: nextTabs },
        activeRightTabIdByRoot: { ...prev.activeRightTabIdByRoot, [rootKey]: 'graph' },
        activeSubagentIdByRoot: prev.activeChatId
          ? { ...prev.activeSubagentIdByRoot, [prev.activeChatId]: null }
          : prev.activeSubagentIdByRoot,
      };
    });
  },

  openTasksTab(): void {
    const activeId = state.activeChatId;
    setState((prev) => {
      const rootKey = prev.activeChatId ?? LANDING_RIGHT_PANEL_KEY;
      const existingTabs = prev.rightPanelTabsByRoot[rootKey] ?? [];
      const hasTasks = existingTabs.some((t) => t.id === 'tasks');
      const nextTabs: RightPanelTab[] = hasTasks
        ? existingTabs
        : [...existingTabs, { id: 'tasks', kind: 'tasks' }];
      return {
        ...prev,
        rightPanelOpen: true,
        rightPanelView: 'subagents',
        rightPanelTabsByRoot: { ...prev.rightPanelTabsByRoot, [rootKey]: nextTabs },
        activeRightTabIdByRoot: { ...prev.activeRightTabIdByRoot, [rootKey]: 'tasks' },
        activeSubagentIdByRoot: prev.activeChatId
          ? { ...prev.activeSubagentIdByRoot, [prev.activeChatId]: null }
          : prev.activeSubagentIdByRoot,
      };
    });
    if (activeId) {
      void harnessActions.loadChatTasks(activeId);
    }
  },

  openFileTab(req: OpenFileRequest): void {
    const trimmedPath = req.path.trim();
    if (!trimmedPath) return;
    const tabId = makeFileTabId(trimmedPath);
    const pathKey = normalizeFilePathKey(trimmedPath);
    setState((prev) => {
      const rootKey = prev.activeChatId ?? LANDING_RIGHT_PANEL_KEY;
      const existingTabs = prev.rightPanelTabsByRoot[rootKey] ?? [];
      const existingIdx = existingTabs.findIndex((t) => t.id === tabId);
      let nextTabs: RightPanelTab[];
      if (existingIdx !== -1) {
        const existing = existingTabs[existingIdx];
        const nextFocusSeq =
          existing.kind === 'file' ? (existing.focusSeq ?? 0) + 1 : 1;
        nextTabs = existingTabs.slice();
        nextTabs[existingIdx] = {
          id: tabId,
          kind: 'file',
          path: trimmedPath,
          lineStart: req.lineStart ?? null,
          lineEnd: req.lineEnd ?? null,
          focusSeq: nextFocusSeq,
        };
      } else {
        nextTabs = [
          ...existingTabs,
          {
            id: tabId,
            kind: 'file',
            path: trimmedPath,
            lineStart: req.lineStart ?? null,
            lineEnd: req.lineEnd ?? null,
            focusSeq: 1,
          },
        ];
      }
      const nextRevisions = pathKey
        ? {
            ...prev.fileRevisionByPath,
            [pathKey]: (prev.fileRevisionByPath[pathKey] ?? 0) + 1,
          }
        : prev.fileRevisionByPath;
      return {
        ...prev,
        rightPanelOpen: true,
        rightPanelView: 'subagents',
        rightPanelTabsByRoot: { ...prev.rightPanelTabsByRoot, [rootKey]: nextTabs },
        activeRightTabIdByRoot: { ...prev.activeRightTabIdByRoot, [rootKey]: tabId },
        activeSubagentIdByRoot: prev.activeChatId
          ? { ...prev.activeSubagentIdByRoot, [prev.activeChatId]: null }
          : prev.activeSubagentIdByRoot,
        fileRevisionByPath: nextRevisions,
      };
    });
  },

  openBrowserTab(rawUrl?: string): void {
    const hasExplicitUrl = rawUrl !== undefined && rawUrl.trim() !== '';
    const normalized = hasExplicitUrl ? parseLocalhostUrl(rawUrl) : '';
    if (hasExplicitUrl && !normalized) return;

    setState((prev) => {
      const rootKey = prev.activeChatId ?? LANDING_RIGHT_PANEL_KEY;
      const existingTabs = prev.rightPanelTabsByRoot[rootKey] ?? [];

      if (hasExplicitUrl && normalized) {
        const existing = existingTabs.find((t) => t.kind === 'browser' && t.url === normalized);
        if (existing) {
          return {
            ...prev,
            rightPanelOpen: true,
            rightPanelView: 'subagents',
            activeRightTabIdByRoot: { ...prev.activeRightTabIdByRoot, [rootKey]: existing.id },
            activeSubagentIdByRoot: prev.activeChatId
              ? { ...prev.activeSubagentIdByRoot, [prev.activeChatId]: null }
              : prev.activeSubagentIdByRoot,
          };
        }
      }

      const tabId = makeBrowserTabId();
      const nextTabs: RightPanelTab[] = [
        ...existingTabs,
        {
          id: tabId,
          kind: 'browser',
          url: normalized || '',
          viewport: 'desktop',
        },
      ];
      return {
        ...prev,
        rightPanelOpen: true,
        rightPanelView: 'subagents',
        rightPanelTabsByRoot: { ...prev.rightPanelTabsByRoot, [rootKey]: nextTabs },
        activeRightTabIdByRoot: { ...prev.activeRightTabIdByRoot, [rootKey]: tabId },
        activeSubagentIdByRoot: prev.activeChatId
          ? { ...prev.activeSubagentIdByRoot, [prev.activeChatId]: null }
          : prev.activeSubagentIdByRoot,
      };
    });
  },

  updateBrowserTab(tabId: string, patch: { url?: string; viewport?: 'desktop' | 'mobile' }): void {
    let nextUrl: string | undefined;
    if (patch.url !== undefined) {
      if (patch.url.trim() === '') {
        nextUrl = '';
      } else {
        const parsed = parseLocalhostUrl(patch.url);
        if (parsed !== null) {
          nextUrl = parsed;
        }
      }
    }

    const nextViewport =
      patch.viewport === 'desktop' || patch.viewport === 'mobile' ? patch.viewport : undefined;

    if (nextUrl === undefined && nextViewport === undefined) return;

    setState((prev) => {
      const rootKey = prev.activeChatId ?? LANDING_RIGHT_PANEL_KEY;
      const existingTabs = prev.rightPanelTabsByRoot[rootKey] ?? [];
      const idx = existingTabs.findIndex((t) => t.id === tabId && t.kind === 'browser');
      if (idx === -1) return prev;

      const current = existingTabs[idx];
      if (current.kind !== 'browser') return prev;

      const updated: RightPanelTab = {
        ...current,
        ...(nextUrl !== undefined ? { url: nextUrl } : {}),
        ...(nextViewport !== undefined ? { viewport: nextViewport } : {}),
      };
      if (updated.url === current.url && updated.viewport === current.viewport) {
        return prev;
      }

      const nextTabs = existingTabs.slice();
      nextTabs[idx] = updated;
      return {
        ...prev,
        rightPanelTabsByRoot: { ...prev.rightPanelTabsByRoot, [rootKey]: nextTabs },
      };
    });
  },

  async loadChatTasks(chatId: string): Promise<void> {
    if (!chatId || deletedChatIds.has(chatId)) return;
    try {
      const [tasks, taskState] = await Promise.all([
        api.listChatTasks(chatId),
        api.getChatTaskState(chatId),
      ]);
      if (deletedChatIds.has(chatId)) return;
      setState((prev) => ({
        ...prev,
        tasksByChat: { ...prev.tasksByChat, [chatId]: tasks },
        taskStateByChat: { ...prev.taskStateByChat, [chatId]: taskState },
      }));
    } catch {
      // Ignore transient load errors
    }
  },

  async createTaskInChat(chatId: string, content: string): Promise<ChatTask | null> {
    const trimmed = content.trim();
    if (!chatId || !trimmed || deletedChatIds.has(chatId)) return null;
    try {
      const created = await api.createChatTask(chatId, trimmed);
      if (deletedChatIds.has(chatId)) return created;
      setState((prev) => {
        const existing = prev.tasksByChat[chatId] ?? [];
        const hasExisting = existing.some((t) => t.id === created.id);
        const nextList = hasExisting
          ? existing.map((t) => (t.id === created.id ? created : t))
          : [...existing, created];
        return {
          ...prev,
          tasksByChat: { ...prev.tasksByChat, [chatId]: nextList },
        };
      });
      return created;
    } catch (err) {
      setState((prev) => ({
        ...prev,
        errorsByChat: withChatError(prev.errorsByChat, chatId, toErrorMessage(err)),
      }));
      return null;
    }
  },

  async updateTaskInChat(
    chatId: string,
    taskId: string,
    patch: { content?: string; completed?: boolean },
  ): Promise<void> {
    if (!chatId || !taskId || deletedChatIds.has(chatId)) return;
    const prevTasks = state.tasksByChat[chatId] ?? [];
    setState((prev) => {
      const list = prev.tasksByChat[chatId];
      if (!list) return prev;
      return {
        ...prev,
        tasksByChat: {
          ...prev.tasksByChat,
          [chatId]: list.map((t) =>
            t.id === taskId
              ? {
                  ...t,
                  ...(patch.content !== undefined ? { content: patch.content } : {}),
                  ...(patch.completed !== undefined ? { completed: patch.completed } : {}),
                }
              : t,
          ),
        },
      };
    });
    try {
      const updated = await api.updateChatTask(chatId, taskId, patch);
      if (deletedChatIds.has(chatId)) return;
      setState((prev) => {
        const list = prev.tasksByChat[chatId] ?? [];
        return {
          ...prev,
          tasksByChat: {
            ...prev.tasksByChat,
            [chatId]: list.map((t) => (t.id === taskId ? updated : t)),
          },
        };
      });
    } catch (err) {
      if (deletedChatIds.has(chatId)) return;
      setState((prev) => ({
        ...prev,
        tasksByChat: { ...prev.tasksByChat, [chatId]: prevTasks },
        errorsByChat: withChatError(prev.errorsByChat, chatId, toErrorMessage(err)),
      }));
    }
  },

  async deleteTaskInChat(chatId: string, taskId: string): Promise<void> {
    if (!chatId || !taskId || deletedChatIds.has(chatId)) return;
    const prevTasks = state.tasksByChat[chatId] ?? [];
    const prevTaskState = state.taskStateByChat[chatId] ?? null;
    setState((prev) => {
      const list = prev.tasksByChat[chatId];
      if (!list) return prev;
      const filtered = list.filter((t) => t.id !== taskId);
      return {
        ...prev,
        tasksByChat: {
          ...prev.tasksByChat,
          [chatId]: filtered,
        },
        taskStateByChat:
          filtered.length === 0
            ? { ...prev.taskStateByChat, [chatId]: null }
            : prev.taskStateByChat,
      };
    });
    try {
      await api.deleteChatTask(chatId, taskId);
    } catch (err) {
      if (deletedChatIds.has(chatId)) return;
      setState((prev) => ({
        ...prev,
        tasksByChat: { ...prev.tasksByChat, [chatId]: prevTasks },
        taskStateByChat: { ...prev.taskStateByChat, [chatId]: prevTaskState },
        errorsByChat: withChatError(prev.errorsByChat, chatId, toErrorMessage(err)),
      }));
    }
  },

  async clearCompletedTasksInChat(chatId: string): Promise<void> {
    if (!chatId || deletedChatIds.has(chatId)) return;
    const prevTasks = state.tasksByChat[chatId] ?? [];
    const prevTaskState = state.taskStateByChat[chatId] ?? null;
    setState((prev) => {
      const list = prev.tasksByChat[chatId];
      if (!list) return prev;
      const filtered = list.filter((t) => !t.completed);
      return {
        ...prev,
        tasksByChat: {
          ...prev.tasksByChat,
          [chatId]: filtered,
        },
        taskStateByChat:
          filtered.length === 0
            ? { ...prev.taskStateByChat, [chatId]: null }
            : prev.taskStateByChat,
      };
    });
    try {
      await api.clearCompletedChatTasks(chatId);
    } catch (err) {
      if (deletedChatIds.has(chatId)) return;
      setState((prev) => ({
        ...prev,
        tasksByChat: { ...prev.tasksByChat, [chatId]: prevTasks },
        taskStateByChat: { ...prev.taskStateByChat, [chatId]: prevTaskState },
        errorsByChat: withChatError(prev.errorsByChat, chatId, toErrorMessage(err)),
      }));
    }
  },

  async openRightPanelChatTab(
    targetChatId: string,
    kind: 'side_chat' | 'subagent',
    options?: { preservePanelOpen?: boolean; explicitRootId?: string },
  ): Promise<void> {
    if (state.usageStatus?.enabled && state.usageStatus.mode !== 'normal') {
      return;
    }
    if (!targetChatId || deletedChatIds.has(targetChatId)) return;
    touchViewedChat(targetChatId);
    const reqSeq = ++subagentSelectReqSeq;
    inFlightRightTabLoads.set(targetChatId, reqSeq);
    const rootId =
      options?.explicitRootId ??
      findChatOrSubagent(state, targetChatId)?.root_chat_id ??
      state.activeChatId;

    setState((prev) => {
      const existingTabs = rootId ? (prev.rightPanelTabsByRoot[rootId] ?? []) : [];
      const hasTab = existingTabs.some((t) => t.id === targetChatId);
      const nextTabs: RightPanelTab[] = hasTab
        ? existingTabs
        : [...existingTabs, { id: targetChatId, kind, chatId: targetChatId }];
      return {
        ...prev,
        rightPanelOpen: options?.preservePanelOpen ? prev.rightPanelOpen : true,
        rightPanelView: 'subagents',
        rightPanelTabsByRoot: rootId
          ? { ...prev.rightPanelTabsByRoot, [rootId]: nextTabs }
          : prev.rightPanelTabsByRoot,
        activeRightTabIdByRoot: rootId
          ? { ...prev.activeRightTabIdByRoot, [rootId]: targetChatId }
          : prev.activeRightTabIdByRoot,
        activeSubagentIdByRoot: rootId
          ? { ...prev.activeSubagentIdByRoot, [rootId]: targetChatId }
          : prev.activeSubagentIdByRoot,
        sideChatFocusSeq: options?.preservePanelOpen
          ? prev.sideChatFocusSeq
          : prev.sideChatFocusSeq + 1,
        loadingSubagentMessages:
          prev.messagesByChat[targetChatId] === undefined
            ? true
            : reqSeq === subagentSelectReqSeq
              ? false
              : prev.loadingSubagentMessages,
      };
    });

    const preFetchMessageIds = new Set(
      (state.messagesByChat[targetChatId] ?? []).map((m) => m.id),
    );
    const preFetchCompactionIds = new Set(
      (state.compactionsByChat[targetChatId] ?? []).map((c) => c.id),
    );

    try {
      const detail = await api.getChat(targetChatId);
      applyFetchedChatDetail(targetChatId, detail, {
        clearSubagentLoadingSeq: reqSeq,
        preFetchMessageIds,
        preFetchCompactionIds,
      });
    } catch (err) {
      setState((prev) => ({
        ...prev,
        loadingSubagentMessages:
          reqSeq === subagentSelectReqSeq ? false : prev.loadingSubagentMessages,
        errorsByChat: deletedChatIds.has(targetChatId)
          ? prev.errorsByChat
          : withChatError(prev.errorsByChat, targetChatId, toErrorMessage(err)),
      }));
    } finally {
      if (inFlightRightTabLoads.get(targetChatId) === reqSeq) {
        inFlightRightTabLoads.delete(targetChatId);
      }
    }
  },

  ensureRightTabLoaded(chatId: string, kind: 'side_chat' | 'subagent'): void {
    if (
      !chatId ||
      deletedChatIds.has(chatId) ||
      state.messagesByChat[chatId] !== undefined ||
      inFlightRightTabLoads.has(chatId)
    ) {
      return;
    }
    void harnessActions.openRightPanelChatTab(chatId, kind, { preservePanelOpen: true });
  },

  async openSubagentSideChat(subagentId: string): Promise<void> {
    return harnessActions.openRightPanelChatTab(subagentId, 'subagent');
  },

  selectRightPanelTab(tabId: string): void {
    const rootKey = state.activeChatId ?? LANDING_RIGHT_PANEL_KEY;
    const tab = (state.rightPanelTabsByRoot[rootKey] ?? []).find((t) => t.id === tabId);
    if (!tab) return;
    if (tab.kind === 'graph') {
      harnessActions.openSubagentsGraph();
      return;
    }
    if (tab.kind === 'tasks') {
      harnessActions.openTasksTab();
      return;
    }
    if (tab.kind === 'file' || tab.kind === 'browser') {
      setState((prev) => {
        const currentRootKey = prev.activeChatId ?? LANDING_RIGHT_PANEL_KEY;
        return {
          ...prev,
          rightPanelOpen: true,
          rightPanelView: 'subagents',
          activeRightTabIdByRoot: { ...prev.activeRightTabIdByRoot, [currentRootKey]: tab.id },
          activeSubagentIdByRoot: prev.activeChatId
            ? { ...prev.activeSubagentIdByRoot, [prev.activeChatId]: null }
            : prev.activeSubagentIdByRoot,
        };
      });
      return;
    }
    void harnessActions.openRightPanelChatTab(tab.chatId, tab.kind);
  },

  closeRightPanelTab(tabId: string): void {
    const tabToLoadRef: {
      value: { rootId: string; chatId: string; kind: 'side_chat' | 'subagent' } | null;
    } = { value: null };
    setState((prev) => {
      const rootId = prev.activeChatId;
      const rootKey = rootId ?? LANDING_RIGHT_PANEL_KEY;
      const removedSet = new Set([tabId]);
      const { nextTabs, nextActiveTabId } = removeTabsAndPickActive(
        prev.rightPanelTabsByRoot[rootKey],
        prev.activeRightTabIdByRoot[rootKey],
        removedSet,
      );
      if (
        rootId &&
        isChatRightTabId(nextActiveTabId) &&
        prev.messagesByChat[nextActiveTabId] === undefined
      ) {
        const nextTab = nextTabs.find((t) => t.id === nextActiveTabId);
        const kind: 'side_chat' | 'subagent' =
          nextTab?.kind === 'side_chat'
            ? 'side_chat'
            : nextTab?.kind === 'subagent'
              ? 'subagent'
              : (prev.sideChatsByRoot[rootId] ?? []).some((s) => s.id === nextActiveTabId)
                ? 'side_chat'
                : 'subagent';
        tabToLoadRef.value = { rootId, chatId: nextActiveTabId, kind };
      }
      return {
        ...prev,
        rightPanelTabsByRoot: { ...prev.rightPanelTabsByRoot, [rootKey]: nextTabs },
        activeRightTabIdByRoot: { ...prev.activeRightTabIdByRoot, [rootKey]: nextActiveTabId },
        activeSubagentIdByRoot: rootId
          ? {
              ...prev.activeSubagentIdByRoot,
              [rootId]: isChatRightTabId(nextActiveTabId) ? nextActiveTabId : null,
            }
          : prev.activeSubagentIdByRoot,
      };
    });
    const tabToLoad = tabToLoadRef.value;
    if (tabToLoad && !inFlightRightTabLoads.has(tabToLoad.chatId)) {
      void harnessActions.openRightPanelChatTab(tabToLoad.chatId, tabToLoad.kind, {
        preservePanelOpen: true,
        explicitRootId: tabToLoad.rootId,
      });
    }
  },

  async createAndOpenSideChat(options?: {
    sourceChatId?: string | null;
    initialDraft?: ComposerSegment[];
    sendSegments?: ComposerSegment[];
    sendImages?: ComposerImage[];
    config?: CreateSideChatRequest & { project_id?: string | null };
  }): Promise<ChatSummary | null> {
    let sourceId =
      options && options.sourceChatId !== undefined
        ? options.sourceChatId
        : state.activeChatId;
    if (!sourceId) {
      const createdRoot = await harnessActions.createNewChat(options?.config);
      if (!createdRoot) return null;
      sourceId = createdRoot.id;
    }

    try {
      const sideChat = await api.createSideChat(sourceId, {
        provider_id: options?.config?.provider_id,
        model: options?.config?.model,
        reasoning: options?.config?.reasoning,
        access_mode: options?.config?.access_mode,
      });
      deletedChatIds.delete(sideChat.id);
      touchViewedChat(sideChat.id);
      const rootId = sideChat.root_chat_id ?? sourceId;

      setState((prev) => {
        const existingTabs = prev.rightPanelTabsByRoot[rootId] ?? [];
        const nextTabs: RightPanelTab[] = existingTabs.some((t) => t.id === sideChat.id)
          ? existingTabs
          : [...existingTabs, { id: sideChat.id, kind: 'side_chat', chatId: sideChat.id }];
        const nextDrafts =
          options?.initialDraft && options.initialDraft.length > 0
            ? { ...prev.composerDraftByChat, [sideChat.id]: options.initialDraft }
            : prev.composerDraftByChat;

        const isViewingTargetRoot = prev.activeChatId === rootId;

        return {
          ...prev,
          rightPanelOpen: isViewingTargetRoot ? true : prev.rightPanelOpen,
          rightPanelView: isViewingTargetRoot ? 'subagents' : prev.rightPanelView,
          sideChatsByRoot: upsertSubagentInMap(prev.sideChatsByRoot, sideChat, false),
          rightPanelTabsByRoot: { ...prev.rightPanelTabsByRoot, [rootId]: nextTabs },
          activeRightTabIdByRoot: { ...prev.activeRightTabIdByRoot, [rootId]: sideChat.id },
          activeSubagentIdByRoot: { ...prev.activeSubagentIdByRoot, [rootId]: sideChat.id },
          messagesByChat: { ...prev.messagesByChat, [sideChat.id]: [] },
          compactionsByChat: { ...prev.compactionsByChat, [sideChat.id]: [] },
          contextTokensByChat: {
            ...prev.contextTokensByChat,
            [sideChat.id]:
              typeof sideChat.context_tokens === 'number' &&
              Number.isFinite(sideChat.context_tokens)
                ? Math.max(0, Math.round(sideChat.context_tokens))
                : (prev.contextTokensByChat[sourceId] ?? 0),
          },
          composerDraftByChat: nextDrafts,
          sideChatFocusSeq: isViewingTargetRoot
            ? prev.sideChatFocusSeq + 1
            : prev.sideChatFocusSeq,
          loadingSubagentMessages: isViewingTargetRoot ? false : prev.loadingSubagentMessages,
          errorsByChat: withChatError(prev.errorsByChat, sourceId, null),
        };
      });

      const sendSegs = options?.sendSegments ?? [];
      const sendImgs = options?.sendImages ?? [];
      if (hasSendableDraftContent(sendSegs) || sendImgs.length > 0) {
        void harnessActions.sendMessage(sideChat.id, sendSegs, sendImgs);
      }

      return sideChat;
    } catch (err) {
      setState((prev) => ({
        ...prev,
        errorsByChat: withChatError(prev.errorsByChat, sourceId, toErrorMessage(err)),
      }));
      return null;
    }
  },

  closeSubagentSideChat(): void {
    setState((prev) => {
      const rootId = prev.activeChatId;
      if (!rootId) return prev;
      return {
        ...prev,
        activeRightTabIdByRoot: { ...prev.activeRightTabIdByRoot, [rootId]: null },
        activeSubagentIdByRoot: {
          ...prev.activeSubagentIdByRoot,
          [rootId]: null,
        },
      };
    });
  },

  async refreshProviders(): Promise<void> {
    try {
      const providers = await api.listProviders();
      const defaultChoice = pickDefaultProviderModel(providers);
      const pendingSyncs: Array<{ id: string; providerId: string | null; model: string }> = [];

      setState((prev) => {
        const nextChats = prev.chats.map((chat) => {
          const isBusy =
            chat.status === 'generating' || Boolean(prev.liveStreamsByChat[chat.id]);
          if (isBusy) return chat;

          const matched = chat.provider_id
            ? providers.find((p) => p.id === chat.provider_id)
            : undefined;

          let nextProviderId = chat.provider_id;
          let nextModel = chat.model;

          if (!matched) {
            nextProviderId = defaultChoice.providerId;
            nextModel = defaultChoice.model;
          } else if (!chat.model || !matched.selected_models.includes(chat.model)) {
            nextModel = matched.selected_models[0] ?? '';
          }

          if (nextProviderId !== chat.provider_id || nextModel !== chat.model) {
            pendingSyncs.push({
              id: chat.id,
              providerId: nextProviderId,
              model: nextModel,
            });
            return {
              ...chat,
              provider_id: nextProviderId,
              model: nextModel,
            };
          }
          return chat;
        });

        return {
          ...prev,
          providers,
          chats: nextChats,
        };
      });

      if (pendingSyncs.length > 0) {
        await Promise.allSettled(
          pendingSyncs.map((item) =>
            api.updateChat(item.id, {
              provider_id: item.providerId ?? '',
              model: item.model,
            }),
          ),
        );
      }
    } catch (err) {
      setState((prev) => ({ ...prev, error: toErrorMessage(err) }));
    }
  },

  async refreshProjects(): Promise<void> {
    try {
      const projects = await api.listProjects();
      setState((prev) => ({
        ...prev,
        projects,
        activeProjectId:
          prev.activeProjectId && !projects.some((p) => p.id === prev.activeProjectId)
            ? null
            : prev.activeProjectId,
      }));
    } catch (err) {
      setState((prev) => ({ ...prev, error: toErrorMessage(err) }));
    }
  },

  stopGlobalEvents(): void {
    globalEventsController?.abort();
    globalEventsController = null;
    activeEventsSubscriberId = null;
    lastSyncedWatchKey = '';
  },

  async createProjectOrThrow(path: string, name?: string): Promise<Project> {
    const trimmed = path.trim();
    if (!trimmed) {
      throw new Error('Folder path is required.');
    }
    setState((prev) => ({ ...prev, error: null }));
    const created = await api.createProject({ path: trimmed, name });
    setState((prev) => {
      const exists = prev.projects.some((p) => p.id === created.id);
      return {
        ...prev,
        projects: exists
          ? prev.projects.map((p) => (p.id === created.id ? created : p))
          : [...prev.projects, created],
        activeProjectId: created.id,
      };
    });
    return created;
  },

  async createProject(path: string, name?: string): Promise<Project | null> {
    const trimmed = path.trim();
    if (!trimmed) return null;
    setState((prev) => ({ ...prev, error: null }));
    try {
      const created = await api.createProject({ path: trimmed, name });
      setState((prev) => {
        const exists = prev.projects.some((p) => p.id === created.id);
        return {
          ...prev,
          projects: exists
            ? prev.projects.map((p) => (p.id === created.id ? created : p))
            : [...prev.projects, created],
          activeProjectId: created.id,
        };
      });
      return created;
    } catch (err) {
      setState((prev) => ({ ...prev, error: toErrorMessage(err) }));
      return null;
    }
  },

  async pickAndCreateProject(): Promise<Project | null> {
    setState((prev) => ({ ...prev, error: null }));
    try {
      const res = await api.pickProjectFolder();
      if (!res.path) return null;
      return await harnessActions.createProject(res.path);
    } catch (err) {
      setState((prev) => ({ ...prev, error: toErrorMessage(err) }));
      return null;
    }
  },

  async renameProject(id: string, name: string): Promise<void> {
    const trimmed = name.trim();
    if (!trimmed) return;
    setState((prev) => ({ ...prev, error: null }));
    try {
      const updated = await api.updateProject(id, { name: trimmed });
      setState((prev) => ({
        ...prev,
        projects: prev.projects.map((p) => (p.id === id ? updated : p)),
      }));
    } catch (err) {
      setState((prev) => ({ ...prev, error: toErrorMessage(err) }));
    }
  },

  async deleteProject(id: string): Promise<void> {
    setState((prev) => ({ ...prev, error: null }));
    try {
      await api.deleteProject(id);
      setState((prev) => ({
        ...prev,
        projects: prev.projects.filter((p) => p.id !== id),
        activeProjectId: prev.activeProjectId === id ? null : prev.activeProjectId,
        chats: prev.chats.map((c) => (c.project_id === id ? { ...c, project_id: null } : c)),
      }));
    } catch (err) {
      setState((prev) => ({ ...prev, error: toErrorMessage(err) }));
    }
  },

  selectProject(id: string | null): void {
    setState((prev) => (prev.activeProjectId === id ? prev : { ...prev, activeProjectId: id }));
  },

  newChat(projectId?: string | null): void {
    persistActiveChatId(null);
    const nextProjectId = projectId !== undefined ? projectId : state.activeProjectId;
    persistActiveProjectId(nextProjectId);
    setState((prev) => {
      const targetProjectId = projectId !== undefined ? projectId : prev.activeProjectId;
      if (
        prev.activeChatId === null &&
        prev.activeProjectId === targetProjectId &&
        prev.draftRuleProfile === null &&
        prev.draftRuleOverrides === null &&
        !prev.loadingMessages &&
        prev.error === null
      ) {
        return prev;
      }
      return {
        ...prev,
        activeChatId: null,
        activeProjectId: targetProjectId,
        draftRuleProfile: null,
        draftRuleOverrides: null,
        loadingMessages: false,
        error: null,
      };
    });
  },

  setDraftRuleConfig(patch: {
    rule_profile?: string | null;
    rule_overrides?: RuleOverrides | null;
  }): void {
    setState((prev) => {
      const nextProfile =
        patch.rule_profile !== undefined
          ? patch.rule_profile && patch.rule_profile.trim()
            ? patch.rule_profile.trim()
            : null
          : prev.draftRuleProfile;
      const nextOverrides =
        patch.rule_overrides !== undefined
          ? patch.rule_overrides &&
            ((patch.rule_overrides.add?.length ?? 0) > 0 ||
              (patch.rule_overrides.exclude?.length ?? 0) > 0)
            ? {
                add: patch.rule_overrides.add ?? [],
                exclude: patch.rule_overrides.exclude ?? [],
              }
            : null
          : prev.draftRuleOverrides;
      if (
        prev.draftRuleProfile === nextProfile &&
        prev.draftRuleOverrides === nextOverrides
      ) {
        return prev;
      }
      return {
        ...prev,
        draftRuleProfile: nextProfile,
        draftRuleOverrides: nextOverrides,
      };
    });
  },

  async createNewChat(req?: CreateChatRequest): Promise<ChatSummary | null> {
    if (state.usageStatus?.enabled && state.usageStatus.mode !== 'normal') {
      return null;
    }
    if (creatingChat) return null;
    creatingChat = true;
    setState((prev) => ({ ...prev, error: null }));
    try {
      const created = await api.createChat(req);
      deletedChatIds.delete(created.id);
      touchViewedChat(created.id);
      setState((prev) => {
        // Only switch the active view to the newly created chat if the user is still
        // on the same New Chat landing screen; otherwise let it run in the background
        // without yanking focus away from the chat/project they switched to.
        const shouldActivate =
          prev.activeChatId === null &&
          (prev.activeProjectId ?? null) === (created.project_id ?? null);
        const landingTabs = shouldActivate
          ? prev.rightPanelTabsByRoot[LANDING_RIGHT_PANEL_KEY]
          : undefined;
        const landingActiveTab = shouldActivate
          ? prev.activeRightTabIdByRoot[LANDING_RIGHT_PANEL_KEY]
          : undefined;
        let nextTabsByRoot = prev.rightPanelTabsByRoot;
        let nextActiveTabByRoot = prev.activeRightTabIdByRoot;
        if (landingTabs && landingTabs.length > 0) {
          nextTabsByRoot = { ...prev.rightPanelTabsByRoot, [created.id]: landingTabs };
          delete nextTabsByRoot[LANDING_RIGHT_PANEL_KEY];
          nextActiveTabByRoot = {
            ...prev.activeRightTabIdByRoot,
            [created.id]: landingActiveTab ?? landingTabs[0].id,
          };
          delete nextActiveTabByRoot[LANDING_RIGHT_PANEL_KEY];
        }
        return {
          ...prev,
          chats: [created, ...prev.chats.filter((c) => c.id !== created.id)],
          activeChatId: shouldActivate ? created.id : prev.activeChatId,
          activeProjectId: shouldActivate ? (created.project_id ?? null) : prev.activeProjectId,
          draftRuleProfile: null,
          draftRuleOverrides: null,
          subagentsByRoot: {
            ...prev.subagentsByRoot,
            [created.id]: [],
          },
          sideChatsByRoot: {
            ...prev.sideChatsByRoot,
            [created.id]: [],
          },
          agentMessagesByRoot: {
            ...prev.agentMessagesByRoot,
            [created.id]: [],
          },
          tasksByChat: {
            ...prev.tasksByChat,
            [created.id]: prev.tasksByChat[created.id] ?? [],
          },
          rightPanelTabsByRoot: nextTabsByRoot,
          activeRightTabIdByRoot: nextActiveTabByRoot,
          messagesByChat: {
            ...prev.messagesByChat,
            [created.id]: prev.messagesByChat[created.id] ?? [],
          },
          compactionsByChat: {
            ...prev.compactionsByChat,
            [created.id]: prev.compactionsByChat[created.id] ?? [],
          },
          contextTokensByChat: {
            ...prev.contextTokensByChat,
            [created.id]:
              typeof created.context_tokens === 'number' && Number.isFinite(created.context_tokens)
                ? Math.max(0, Math.round(created.context_tokens))
                : 0,
          },
          loadingMessages: shouldActivate ? false : prev.loadingMessages,
        };
      });
      return created;
    } catch (err) {
      setState((prev) => ({ ...prev, error: toErrorMessage(err) }));
      return null;
    } finally {
      creatingChat = false;
    }
  },

  applyUsageStatus(
    nextStatus: UsageGuardStatus,
    options?: { skipAutoInit?: boolean },
  ): void {
    const prevStatus = state.usageStatus;
    const prevMode = prevStatus?.mode ?? null;
    const prevUrgentChatId = prevStatus?.urgent_session?.chat_id ?? null;
    const nextUrgentChatId = nextStatus.urgent_session?.chat_id ?? null;

    setState((prev) => ({
      ...prev,
      usageStatus: nextStatus,
      usageStatusReceivedAtMs: Date.now(),
      urgentAlertError: nextStatus.mode === 'urgent' ? null : prev.urgentAlertError,
      settingsOpen: nextStatus.enabled && nextStatus.mode !== 'normal' ? false : prev.settingsOpen,
      rightPanelOpen:
        nextStatus.enabled && nextStatus.mode !== 'normal' ? false : prev.rightPanelOpen,
    }));

    if (!nextStatus.enabled) {
      if (prevStatus === null || prevMode === 'locked') {
        refreshNativeSttStatus();
        refreshSystemActivity();
      }
      if (!options?.skipAutoInit && prevMode && prevMode !== 'normal') {
        void harnessActions.init();
      }
      return;
    }

    if (nextStatus.mode === 'urgent' && nextUrgentChatId) {
      startGlobalEventSubscription();
      if (prevStatus === null || prevMode === 'locked') {
        refreshNativeSttStatus();
      }
      if (
        !options?.skipAutoInit &&
        (prevMode !== 'urgent' ||
          prevUrgentChatId !== nextUrgentChatId ||
          state.activeChatId !== nextUrgentChatId ||
          state.messagesByChat[nextUrgentChatId] === undefined)
      ) {
        void harnessActions.loadUrgentChatOnly(nextUrgentChatId);
      }
      return;
    }

    if (nextStatus.mode === 'normal') {
      if (prevStatus === null || prevMode !== 'normal') {
        refreshNativeSttStatus();
        refreshSystemActivity();
      }
      if (!options?.skipAutoInit && (prevMode === 'locked' || prevMode === 'urgent' || !hasInitialized)) {
        void harnessActions.init();
      }
    }
  },

  async loadUsageStatus(): Promise<UsageGuardStatus | null> {
    try {
      const status = await api.getUsageStatus();
      harnessActions.applyUsageStatus(status);
      return status;
    } catch {
      return state.usageStatus;
    }
  },

  async sendUsageHeartbeat(clientId: string, visible: boolean): Promise<UsageGuardStatus | null> {
    try {
      const status = await api.postUsageHeartbeat(clientId, visible);
      harnessActions.applyUsageStatus(status);
      return status;
    } catch {
      return state.usageStatus;
    }
  },

  async loadUrgentChatOnly(urgentChatId: string): Promise<void> {
    if (!urgentChatId) return;
    touchViewedChat(urgentChatId);
    const reqSeq = ++selectRequestSeq;
    setState((prev) => ({
      ...prev,
      activeChatId: urgentChatId,
      rightPanelOpen: false,
      settingsOpen: false,
      loadingMessages: prev.messagesByChat[urgentChatId] === undefined,
      error: null,
    }));

    try {
      const [providers, detail] = await Promise.all([
        state.providers.length > 0
          ? Promise.resolve(state.providers)
          : api.listProviders().catch(() => state.providers),
        api.getChat(urgentChatId),
      ]);
      const preFetchMessageIds = new Set(
        (state.messagesByChat[urgentChatId] ?? []).map((m) => m.id),
      );
      const preFetchCompactionIds = new Set(
        (state.compactionsByChat[urgentChatId] ?? []).map((c) => c.id),
      );
      setState((prev) => ({
        ...prev,
        providers,
        chats: prev.chats.some((c) => c.id === detail.chat.id)
          ? prev.chats.map((c) => (c.id === detail.chat.id ? detail.chat : c))
          : [detail.chat, ...prev.chats],
      }));
      applyFetchedChatDetail(urgentChatId, detail, {
        updateActiveProject: false,
        clearLoadingReqSeq: reqSeq,
        preFetchMessageIds,
        preFetchCompactionIds,
      });
      void harnessActions.loadChatTasks(urgentChatId);
    } catch (err) {
      if (reqSeq === selectRequestSeq) {
        setState((prev) => ({
          ...prev,
          loadingMessages: false,
          errorsByChat: withChatError(prev.errorsByChat, urgentChatId, toErrorMessage(err)),
        }));
      }
    }
  },

  async claimUrgentAlert(alertId: string): Promise<boolean> {
    const trimmed = alertId.trim();
    if (!trimmed) return false;
    setState((prev) => ({ ...prev, urgentAlertError: null }));
    try {
      const resp = await api.claimUrgentAlert(trimmed);
      harnessActions.applyUsageStatus(resp.status, { skipAutoInit: true });
      if (resp.opened_in_normal_mode) {
        if (!hasInitialized) {
          await harnessActions.init();
        }
        harnessActions.focusChatFromNotification({
          chat_id: resp.chat_id,
          root_chat_id: resp.root_chat_id ?? null,
          is_side_chat: resp.is_side_chat,
        });
      } else {
        startGlobalEventSubscription();
        await harnessActions.loadUrgentChatOnly(resp.chat_id);
      }
      return true;
    } catch (err) {
      setState((prev) => ({
        ...prev,
        urgentAlertError: toErrorMessage(err),
      }));
      void harnessActions.loadUsageStatus();
      return false;
    }
  },

  async dismissUrgentSession(): Promise<void> {
    try {
      const status = await api.dismissUrgentSession();
      harnessActions.applyUsageStatus(status);
    } catch {
      void harnessActions.loadUsageStatus();
    }
  },

  focusChatFromNotification(target: SseChatFocusRequestedPayload): void {
    const urgentAlertId = target.urgent_alert_id?.trim();
    if (urgentAlertId) {
      if (typeof window !== 'undefined') {
        window.focus();
      }
      void harnessActions.claimUrgentAlert(urgentAlertId);
      return;
    }

    if (state.usageStatus?.enabled && state.usageStatus.mode !== 'normal') {
      return;
    }

    const cid = target.chat_id?.trim();
    if (!cid || deletedChatIds.has(cid)) return;
    if (typeof window !== 'undefined') {
      window.focus();
    }
    if (target.is_side_chat && target.root_chat_id) {
      const rootId = target.root_chat_id;
      if (state.activeChatId !== rootId) {
        void harnessActions.selectChat(rootId);
      }
      void harnessActions.openRightPanelChatTab(cid, 'side_chat', {
        explicitRootId: rootId,
      });
      return;
    }
    if (state.activeChatId !== cid) {
      void harnessActions.selectChat(cid);
    }
  },

  async selectChat(id: string): Promise<void> {
    if (state.usageStatus?.enabled) {
      if (state.usageStatus.mode === 'locked') {
        return;
      }
      if (
        state.usageStatus.mode === 'urgent' &&
        state.usageStatus.urgent_session?.chat_id !== id
      ) {
        return;
      }
    }
    if (deletedChatIds.has(id)) return;
    const isUrgentRestricted =
      state.usageStatus?.enabled && state.usageStatus.mode === 'urgent';
    touchViewedChat(id);
    const reqSeq = ++selectRequestSeq;
    setState((prev) => {
      const summary = prev.chats.find((c) => c.id === id);
      return {
        ...prev,
        activeChatId: id,
        activeProjectId: summary ? (summary.project_id ?? null) : prev.activeProjectId,
        loadingMessages: prev.messagesByChat[id] === undefined,
        error: null,
      };
    });

    if (!isUrgentRestricted) {
      void harnessActions.loadChatSubagents(id);
    }
    void harnessActions.loadChatTasks(id);

    const preFetchMessageIds = new Set((state.messagesByChat[id] ?? []).map((m) => m.id));
    const preFetchCompactionIds = new Set((state.compactionsByChat[id] ?? []).map((c) => c.id));

    try {
      const detail = await api.getChat(id);
      const isCurrentSelect = reqSeq === selectRequestSeq && state.activeChatId === id;
      applyFetchedChatDetail(id, detail, {
        updateActiveProject: isCurrentSelect,
        clearLoadingReqSeq: reqSeq,
        preFetchMessageIds,
        preFetchCompactionIds,
      });
      if (!isCurrentSelect) return;

      const openTabId = state.activeRightTabIdByRoot[id];
      if (isChatRightTabId(openTabId) && !deletedChatIds.has(openTabId)) {
        if (state.messagesByChat[openTabId] === undefined) {
          if (!inFlightRightTabLoads.has(openTabId)) {
            const existingTab = (state.rightPanelTabsByRoot[id] ?? []).find(
              (t) => t.id === openTabId,
            );
            const isSide =
              existingTab?.kind === 'side_chat' ||
              (state.sideChatsByRoot[id] ?? []).some((s) => s.id === openTabId);
            void harnessActions.openRightPanelChatTab(
              openTabId,
              isSide ? 'side_chat' : 'subagent',
              { preservePanelOpen: true, explicitRootId: id },
            );
          }
        } else {
          void refreshChatQuietly(openTabId);
        }
      }
    } catch (err) {
      if (deletedChatIds.has(id)) return;
      setState((prev) => ({
        ...prev,
        loadingMessages: reqSeq === selectRequestSeq ? false : prev.loadingMessages,
        errorsByChat:
          reqSeq === selectRequestSeq
            ? withChatError(prev.errorsByChat, id, toErrorMessage(err))
            : prev.errorsByChat,
      }));
    }
  },

  async deleteChat(id: string): Promise<void> {
    const targetSummary = findChatOrSubagent(state, id);
    const isRootTarget = !targetSummary || (!targetSummary.parent_chat_id && !targetSummary.is_side_chat);
    const childSubIds = isRootTarget ? (state.subagentsByRoot[id] ?? []).map((s) => s.id) : [];
    const childSideIds = isRootTarget ? (state.sideChatsByRoot[id] ?? []).map((s) => s.id) : [];
    const allRemoved = [id, ...childSubIds, ...childSideIds];
    const removedSet = new Set(allRemoved);
    for (const rid of allRemoved) {
      deletedChatIds.add(rid);
      viewedChatLru.delete(rid);
      unwatchedStubChatIds.delete(rid);
      abortStreamControllers(rid);
      streamRunIds.delete(rid);
      clearServerRunTracking(rid);
      pendingDoneByChat.delete(rid);
    }

    try {
      await api.deleteChat(id);
      let nextChatId: string | null = null;
      let shouldLoadNext = false;

      setState((prev) => {
        const remainingChats = prev.chats.filter((c) => c.id !== id);
        const nextMessages = { ...prev.messagesByChat };
        const nextCompactions = { ...prev.compactionsByChat };
        const nextContextTokens = { ...prev.contextTokensByChat };
        const nextQueued = { ...prev.queuedSteersByChat };
        const nextLive = { ...prev.liveStreamsByChat };
        const nextDrafts = { ...prev.composerDraftByChat };
        const nextDraftImages = { ...prev.composerImagesByChat };
        const nextTasks = { ...prev.tasksByChat };
        const nextTaskStates = { ...prev.taskStateByChat };
        for (const rid of allRemoved) {
          delete nextMessages[rid];
          delete nextCompactions[rid];
          delete nextContextTokens[rid];
          delete nextQueued[rid];
          delete nextLive[rid];
          delete nextDrafts[rid];
          delete nextDraftImages[rid];
          delete nextTasks[rid];
          delete nextTaskStates[rid];
        }
        const nextSubsByRoot = { ...prev.subagentsByRoot };
        const nextSideByRoot = { ...prev.sideChatsByRoot };
        const nextAgentMsgs = { ...prev.agentMessagesByRoot };
        const nextActiveSub = { ...prev.activeSubagentIdByRoot };
        const nextTabsByRoot = { ...prev.rightPanelTabsByRoot };
        const nextActiveTabByRoot = { ...prev.activeRightTabIdByRoot };

        if (isRootTarget) {
          delete nextSubsByRoot[id];
          delete nextSideByRoot[id];
          delete nextAgentMsgs[id];
          delete nextActiveSub[id];
          delete nextTabsByRoot[id];
          delete nextActiveTabByRoot[id];
        } else if (targetSummary?.root_chat_id) {
          const rId = targetSummary.root_chat_id;
          nextSubsByRoot[rId] = (nextSubsByRoot[rId] ?? []).filter((s) => !removedSet.has(s.id));
          nextSideByRoot[rId] = (nextSideByRoot[rId] ?? []).filter((s) => !removedSet.has(s.id));
          const { nextTabs, nextActiveTabId } = removeTabsAndPickActive(
            nextTabsByRoot[rId],
            nextActiveTabByRoot[rId],
            removedSet,
          );
          nextTabsByRoot[rId] = nextTabs;
          nextActiveTabByRoot[rId] = nextActiveTabId;
          if (nextActiveSub[rId] && removedSet.has(nextActiveSub[rId]!)) {
            nextActiveSub[rId] = null;
          }
        }

        let nextActive = prev.activeChatId;
        if (prev.activeChatId === id) {
          nextActive = remainingChats[0]?.id ?? null;
          nextChatId = nextActive;
          shouldLoadNext = nextActive !== null;
        }

        return {
          ...prev,
          chats: remainingChats,
          activeChatId: nextActive,
          subagentsByRoot: nextSubsByRoot,
          sideChatsByRoot: nextSideByRoot,
          agentMessagesByRoot: nextAgentMsgs,
          tasksByChat: nextTasks,
          taskStateByChat: nextTaskStates,
          activeSubagentIdByRoot: nextActiveSub,
          rightPanelTabsByRoot: nextTabsByRoot,
          activeRightTabIdByRoot: nextActiveTabByRoot,
          messagesByChat: nextMessages,
          compactionsByChat: nextCompactions,
          contextTokensByChat: nextContextTokens,
          queuedSteersByChat: nextQueued,
          liveStreamsByChat: nextLive,
          pendingApprovalsByChat: clearChatsPendingApprovals(
            prev.pendingApprovalsByChat,
            allRemoved,
          ),
          composerDraftByChat: nextDrafts,
          composerImagesByChat: nextDraftImages,
          errorsByChat: withoutChatErrors(prev.errorsByChat, allRemoved),
        };
      });

      if (shouldLoadNext && nextChatId !== null) {
        await harnessActions.selectChat(nextChatId);
      }
    } catch (err) {
      for (const rid of allRemoved) {
        deletedChatIds.delete(rid);
      }
      setState((prev) => ({ ...prev, error: toErrorMessage(err) }));
    }
  },

  async updateChatConfig(chatId: string, patch: ChatConfigPatch): Promise<void> {
    const previousChat = findChatOrSubagent(state, chatId);
    if (!previousChat) return;
    const isSideChat = Boolean(previousChat.is_side_chat);
    const isSubagent = Boolean(previousChat.parent_chat_id);
    const isNonRoot = isSideChat || isSubagent;

    const applyPatch = (c: ChatSummary): ChatSummary => ({
      ...c,
      title: patch.title !== undefined ? patch.title : c.title,
      project_id: patch.project_id !== undefined ? patch.project_id : c.project_id,
      provider_id:
        patch.provider_id !== undefined
          ? patch.provider_id === ''
            ? null
            : patch.provider_id
          : c.provider_id,
      model: patch.model !== undefined ? patch.model : c.model,
      reasoning: patch.reasoning !== undefined ? patch.reasoning : c.reasoning,
      access_mode: patch.access_mode !== undefined ? patch.access_mode : c.access_mode,
      pinned_at:
        patch.pinned !== undefined
          ? patch.pinned
            ? (c.pinned_at ?? new Date().toISOString())
            : null
          : c.pinned_at,
      rule_profile:
        patch.rule_profile !== undefined
          ? patch.rule_profile === ''
            ? null
            : patch.rule_profile
          : c.rule_profile,
      rule_overrides:
        patch.rule_overrides !== undefined
          ? patch.rule_overrides &&
            ((patch.rule_overrides.add?.length ?? 0) > 0 ||
              (patch.rule_overrides.exclude?.length ?? 0) > 0)
            ? patch.rule_overrides
            : null
          : c.rule_overrides,
    });

    setState((prev) => ({
      ...prev,
      chats: isNonRoot
        ? prev.chats
        : prev.chats.map((c) => (c.id === chatId ? applyPatch(c) : c)),
      subagentsByRoot: isSubagent
        ? upsertSubagentInMap(
            prev.subagentsByRoot,
            applyPatch(previousChat),
            Boolean(prev.liveStreamsByChat[chatId]),
          )
        : prev.subagentsByRoot,
      sideChatsByRoot: isSideChat
        ? upsertSubagentInMap(
            prev.sideChatsByRoot,
            applyPatch(previousChat),
            Boolean(prev.liveStreamsByChat[chatId]),
          )
        : prev.sideChatsByRoot,
    }));

    try {
      const apiPatch: {
        title?: string;
        project_id?: string | null;
        provider_id?: string;
        model?: string;
        reasoning?: ReasoningLevel;
        access_mode?: AccessMode;
        pinned?: boolean;
        rule_profile?: string;
        rule_overrides?: RuleOverrides;
      } = {};
      if (patch.title !== undefined) apiPatch.title = patch.title;
      if (patch.project_id !== undefined) apiPatch.project_id = patch.project_id;
      if (patch.provider_id !== undefined) {
        apiPatch.provider_id = patch.provider_id ?? '';
      }
      if (patch.model !== undefined) apiPatch.model = patch.model;
      if (patch.reasoning !== undefined) apiPatch.reasoning = patch.reasoning;
      if (patch.access_mode !== undefined) apiPatch.access_mode = patch.access_mode;
      if (patch.pinned !== undefined) apiPatch.pinned = patch.pinned;
      if (patch.rule_profile !== undefined) {
        apiPatch.rule_profile = patch.rule_profile ?? '';
      }
      if (patch.rule_overrides !== undefined) {
        apiPatch.rule_overrides = patch.rule_overrides ?? { add: [], exclude: [] };
      }

      const updated = await api.updateChat(chatId, apiPatch);
      setState((prev) => {
        const isStreaming = Boolean(prev.liveStreamsByChat[chatId]);
        const synced = isStreaming ? { ...updated, status: 'generating' as const } : updated;
        return {
          ...prev,
          chats: isNonRoot
            ? prev.chats
            : prev.chats.map((c) => (c.id === chatId ? synced : c)),
          subagentsByRoot: isSubagent
            ? upsertSubagentInMap(prev.subagentsByRoot, synced, isStreaming)
            : prev.subagentsByRoot,
          sideChatsByRoot: isSideChat
            ? upsertSubagentInMap(prev.sideChatsByRoot, synced, isStreaming)
            : prev.sideChatsByRoot,
        };
      });
    } catch (err) {
      setState((prev) => ({
        ...prev,
        chats: isNonRoot
          ? prev.chats
          : prev.chats.map((c) => (c.id === chatId ? previousChat : c)),
        subagentsByRoot: isSubagent
          ? upsertSubagentInMap(
              prev.subagentsByRoot,
              previousChat,
              Boolean(prev.liveStreamsByChat[chatId]),
            )
          : prev.subagentsByRoot,
        sideChatsByRoot: isSideChat
          ? upsertSubagentInMap(
              prev.sideChatsByRoot,
              previousChat,
              Boolean(prev.liveStreamsByChat[chatId]),
            )
          : prev.sideChatsByRoot,
        errorsByChat: withChatError(prev.errorsByChat, chatId, toErrorMessage(err)),
      }));
    }
  },

  async compactChat(
    chatId: string,
    focus = '',
    restoreDraft?: { segments: ComposerSegment[]; images?: ComposerImage[] },
  ): Promise<void> {
    if (!chatId || deletedChatIds.has(chatId)) return;
    const targetChat = findChatOrSubagent(state, chatId);
    const wasAlreadyGenerating =
      Boolean(state.liveStreamsByChat[chatId]) ||
      targetChat?.status === 'generating' ||
      hasStreamControllers(chatId);
    if (wasAlreadyGenerating) {
      if (restoreDraft) {
        setState((prev) => ({
          ...prev,
          errorsByChat: withChatError(
            prev.errorsByChat,
            chatId,
            'Cannot compact while a response is generating.',
          ),
          ...withRestoredComposerDraftIfEmpty(
            prev,
            chatId,
            restoreDraft.segments,
            restoreDraft.images ?? [],
          ),
        }));
      }
      return;
    }

    const localRunId = nextRunId++;
    streamRunIds.set(chatId, localRunId);
    pendingIdleDirectRunIds.set(chatId, localRunId);
    clearServerRunTracking(chatId);
    pendingDoneByChat.delete(chatId);

    const controller = new AbortController();
    compactControllers.set(chatId, controller);
    addStreamController(chatId, controller);

    const now = Date.now();

    setState((prev) => ({
      ...prev,
      error: prev.activeChatId === chatId ? null : prev.error,
      errorsByChat: withChatError(prev.errorsByChat, chatId, null),
      chats: prev.chats.map((c) => (c.id === chatId ? { ...c, status: 'generating' } : c)),
      subagentsByRoot: updateSubagentStatusInMap(prev.subagentsByRoot, chatId, 'generating'),
      sideChatsByRoot: updateSubagentStatusInMap(prev.sideChatsByRoot, chatId, 'generating'),
      liveStreamsByChat: {
        ...prev.liveStreamsByChat,
        [chatId]: {
          ...createInitialLiveStream(now),
          activeStage: 'compacting',
        },
      },
    }));

    let compactedReceived = false;
    let directServerRunId: string | undefined;

    const applyDirectEvent = (event: string, data: unknown, meta?: SseEventMeta): void => {
      const eventRunId = meta?.runId ?? directServerRunId;
      if (eventRunId && supersededRunIds.has(eventRunId)) {
        handleSupersededRunEvent(chatId, eventRunId, event, data);
        return;
      }
      if (meta?.runId) {
        directServerRunId = meta.runId;
        if (!registerAndCheckServerEvent(chatId, meta.runId, meta.seq, event)) {
          return;
        }
      }
      const targetRunId = streamRunIds.get(chatId) ?? localRunId;
      applyChatStreamEvent(chatId, targetRunId, event, data, eventRunId);
      if (event === 'error' && !compactedReceived && restoreDraft && !deletedChatIds.has(chatId)) {
        setState((prev) => ({
          ...prev,
          ...withRestoredComposerDraftIfEmpty(
            prev,
            chatId,
            restoreDraft.segments,
            restoreDraft.images ?? [],
          ),
        }));
      }
    };

    let compactStreamOpened = false;
    try {
      await api.compactChat(
        chatId,
        focus.trim(),
        (ev, meta) => {
          if (ev.event === 'compacted') {
            compactedReceived = true;
          }
          applyDirectEvent(ev.event, ev.data, meta);
        },
        controller.signal,
        () => {
          compactStreamOpened = true;
        },
      );
    } catch (err) {
      if (compactControllers.get(chatId) === controller) {
        compactControllers.delete(chatId);
      }
      removeStreamController(chatId, controller);
      if (!isAbortError(err) && !deletedChatIds.has(chatId)) {
        const shouldReconcile =
          (compactedReceived || compactStreamOpened) && isTransientStreamDropError(err);
        if (shouldReconcile) {
          const outcome = await reconcileChatAfterStreamDrop(
            chatId,
            () => !isHmrDisposed && !deletedChatIds.has(chatId),
          );
          if (outcome !== 'unreachable') {
            return;
          }
        }
        setState((prev) => ({
          ...prev,
          errorsByChat: shouldReconcile
            ? recordTransientStreamError(prev.errorsByChat, chatId, TRANSIENT_STREAM_OFFLINE_MSG)
            : withChatError(prev.errorsByChat, chatId, toErrorMessage(err)),
          ...(!compactedReceived && !compactStreamOpened && restoreDraft
            ? withRestoredComposerDraftIfEmpty(
                prev,
                chatId,
                restoreDraft.segments,
                restoreDraft.images ?? [],
              )
            : {}),
        }));
      }
    } finally {
      if (compactControllers.get(chatId) === controller) {
        compactControllers.delete(chatId);
      }
      removeStreamController(chatId, controller);
      if (pendingIdleDirectRunIds.get(chatId) === localRunId) {
        pendingIdleDirectRunIds.delete(chatId);
      }
      pendingDoneByChat.delete(chatId);
      setState((prev) => {
        if (
          !prev.liveStreamsByChat[chatId] &&
          findChatOrSubagent(prev, chatId)?.status !== 'generating'
        ) {
          return prev;
        }
        return applyCompletedStream(prev, chatId, null);
      });
    }
  },

  async sendMessage(
    chatId: string | null,
    segments: ComposerSegment[],
    images: ComposerImage[] = [],
    initialConfig?: CreateChatRequest,
  ): Promise<void> {
    const normalizedSegments = normalizeComposerSegments(segments);
    const compactCmd = extractCompactCommandSegments(normalizedSegments);
    if (compactCmd.matched) {
      const targetChatId = chatId;
      if (!targetChatId) {
        setState((prev) => ({
          ...prev,
          error: 'Cannot compact an empty chat. Start a conversation first.',
        }));
        return;
      }
      const targetChat = findChatOrSubagent(state, targetChatId);
      const wasAlreadyGenerating =
        Boolean(state.liveStreamsByChat[targetChatId]) ||
        targetChat?.status === 'generating' ||
        hasStreamControllers(targetChatId);
      if (wasAlreadyGenerating) {
        setState((prev) => ({
          ...prev,
          errorsByChat: withChatError(
            prev.errorsByChat,
            targetChatId,
            'Cannot compact while a response is generating.',
          ),
        }));
        return;
      }
      setState((prev) => {
        const nextDrafts = { ...prev.composerDraftByChat };
        const nextDraftImages = { ...prev.composerImagesByChat };
        delete nextDrafts[targetChatId];
        delete nextDraftImages[targetChatId];
        return {
          ...prev,
          composerDraftByChat: nextDrafts,
          composerImagesByChat: nextDraftImages,
        };
      });
      await harnessActions.compactChat(targetChatId, compactCmd.focus, {
        segments: normalizedSegments,
        images,
      });
      return;
    }

    const hasTextOrQuote = hasSendableDraftContent(normalizedSegments);
    if (!hasTextOrQuote && images.length === 0) return;

    const wireSegments = toWireSegments(normalizedSegments);
    const trimmed =
      wireSegments.length > 0 ? '' : segmentsToPlainText(normalizedSegments).trim();

    let resolvedChatId = chatId;
    let createdForFirstSend: ChatSummary | null = null;
    if (!resolvedChatId) {
      if (creatingChat) return;
      if (chatId === null) {
        setState((prev) => {
          const nextDrafts = { ...prev.composerDraftByChat };
          const nextDraftImages = { ...prev.composerImagesByChat };
          delete nextDrafts[''];
          delete nextDraftImages[''];
          return {
            ...prev,
            composerDraftByChat: nextDrafts,
            composerImagesByChat: nextDraftImages,
          };
        });
      }
      const effectiveInitialConfig: CreateChatRequest | undefined =
        initialConfig !== undefined ||
        state.draftRuleProfile !== null ||
        state.draftRuleOverrides !== null
          ? {
              ...initialConfig,
              ...(initialConfig?.rule_profile === undefined && state.draftRuleProfile !== null
                ? { rule_profile: state.draftRuleProfile }
                : {}),
              ...(initialConfig?.rule_overrides === undefined && state.draftRuleOverrides !== null
                ? { rule_overrides: state.draftRuleOverrides }
                : {}),
            }
          : undefined;
      const created = await harnessActions.createNewChat(effectiveInitialConfig);
      if (!created) {
        if (chatId === null) {
          setState((prev) => ({
            ...prev,
            ...withRestoredComposerDraftIfEmpty(prev, '', normalizedSegments, images),
          }));
        }
        return;
      }
      resolvedChatId = created.id;
      createdForFirstSend = created;
    }

    const targetChat = findChatOrSubagent(state, resolvedChatId);
    const wasAlreadyGenerating =
      Boolean(state.liveStreamsByChat[resolvedChatId]) ||
      targetChat?.status === 'generating' ||
      hasStreamControllers(resolvedChatId);

    let activeLocalRunId: number | null = null;
    if (!wasAlreadyGenerating) {
      const initialRunId = nextRunId++;
      activeLocalRunId = initialRunId;
      streamRunIds.set(resolvedChatId, initialRunId);
      pendingIdleDirectRunIds.set(resolvedChatId, initialRunId);
      clearServerRunTracking(resolvedChatId);
      pendingDoneByChat.delete(resolvedChatId);
    }

    const steerTempId = wasAlreadyGenerating ? `steer-${nextRunId++}` : null;
    const controller = new AbortController();
    addStreamController(resolvedChatId, controller);

    const now = Date.now();

    const removeQueuedSteer = (): void => {
      if (!steerTempId) return;
      setState((prev) => {
        const list = prev.queuedSteersByChat[resolvedChatId];
        if (!list || !list.some((item) => item.id === steerTempId)) return prev;
        const filtered = list.filter((item) => item.id !== steerTempId);
        const nextQueued = { ...prev.queuedSteersByChat };
        if (filtered.length === 0) {
          delete nextQueued[resolvedChatId];
        } else {
          nextQueued[resolvedChatId] = filtered;
        }
        return {
          ...prev,
          queuedSteersByChat: nextQueued,
        };
      });
    };

    setState((prev) => {
      const nextDrafts = { ...prev.composerDraftByChat };
      delete nextDrafts[resolvedChatId];
      const nextDraftImages = { ...prev.composerImagesByChat };
      delete nextDraftImages[resolvedChatId];
      if (chatId === null) {
        delete nextDrafts[''];
        delete nextDraftImages[''];
      }

      const nextQueued = steerTempId
        ? {
            ...prev.queuedSteersByChat,
            [resolvedChatId]: [
              ...(prev.queuedSteersByChat[resolvedChatId] ?? []),
              {
                id: steerTempId,
                segments: normalizedSegments,
                images,
              },
            ],
          }
        : prev.queuedSteersByChat;

      return {
        ...prev,
        error: prev.activeChatId === resolvedChatId ? null : prev.error,
        errorsByChat: withChatError(prev.errorsByChat, resolvedChatId, null),
        chats: prev.chats.map((c) =>
          c.id === resolvedChatId ? { ...c, status: 'generating' } : c,
        ),
        subagentsByRoot: updateSubagentStatusInMap(
          prev.subagentsByRoot,
          resolvedChatId,
          'generating',
        ),
        sideChatsByRoot: updateSubagentStatusInMap(
          prev.sideChatsByRoot,
          resolvedChatId,
          'generating',
          new Date(now).toISOString(),
        ),
        composerDraftByChat: nextDrafts,
        composerImagesByChat: nextDraftImages,
        queuedSteersByChat: nextQueued,
        liveStreamsByChat: wasAlreadyGenerating
          ? prev.liveStreamsByChat
          : {
              ...prev.liveStreamsByChat,
              [resolvedChatId]: createInitialLiveStream(now),
            },
      };
    });

    const isCurrentRun = (): boolean =>
      activeLocalRunId !== null && streamRunIds.get(resolvedChatId) === activeLocalRunId;
    let streamOpened = false;
    let userSavedReceived = false;
    let terminalEventReceived = false;
    let directServerRunId: string | undefined;

    const applyDirectEvent = (event: string, data: unknown, meta?: SseEventMeta): void => {
      const eventRunId = meta?.runId ?? directServerRunId;
      if (eventRunId && supersededRunIds.has(eventRunId)) {
        handleSupersededRunEvent(resolvedChatId, eventRunId, event, data);
        return;
      }
      if (meta?.runId) {
        directServerRunId = meta.runId;
        if (!registerAndCheckServerEvent(resolvedChatId, meta.runId, meta.seq, event)) {
          if (activeLocalRunId === null && serverRunIds.get(resolvedChatId) === meta.runId) {
            activeLocalRunId = streamRunIds.get(resolvedChatId) ?? null;
          }
          return;
        }
        if (serverRunIds.get(resolvedChatId) === meta.runId) {
          activeLocalRunId = streamRunIds.get(resolvedChatId) ?? activeLocalRunId;
        }
      }
      const targetRunId = activeLocalRunId ?? streamRunIds.get(resolvedChatId);
      if (targetRunId === undefined) return;
      applyChatStreamEvent(
        resolvedChatId,
        targetRunId,
        event,
        data,
        eventRunId,
      );
    };

    try {
      await api.sendChatStream(
        resolvedChatId,
        {
          content: trimmed,
          segments: wireSegments.length > 0 ? wireSegments : undefined,
          images:
            images.length > 0
              ? images.map((img) => ({
                  filename: img.filename,
                  mime_type: img.mimeType,
                  data_base64: img.dataBase64,
                }))
              : undefined,
          provider_id: targetChat?.provider_id ?? undefined,
          model: targetChat?.model || undefined,
          reasoning: targetChat?.reasoning,
        },
        {
          onStreamOpen: () => {
            streamOpened = true;
          },
          onUserSaved: (message, meta) => {
            userSavedReceived = true;
            removeQueuedSteer();
            applyDirectEvent('user_saved', message, meta);
          },
          onStage: (payload, meta) => applyDirectEvent('stage', payload, meta),
          onThinking: (delta, meta) => applyDirectEvent('thinking', delta, meta),
          onContent: (delta, meta) => applyDirectEvent('content', delta, meta),
          onStepReset: (payload, meta) => applyDirectEvent('step_reset', payload, meta),
          onToolCallStart: (payload: SseToolCallStartPayload, meta) =>
            applyDirectEvent('tool_call_start', payload, meta),
          onToolCallResult: (payload: SseToolCallResultPayload, meta) =>
            applyDirectEvent('tool_call_result', payload, meta),
          onWakeupBlock: (payload: SseWakeupBlockPayload, meta) =>
            applyDirectEvent('wakeup_block', payload, meta),
          onTitleUpdated: (payload: SseTitleUpdatedPayload, meta) =>
            applyDirectEvent('title_updated', payload, meta),
          onContextUsage: (payload: SseContextUsagePayload, meta) =>
            applyDirectEvent('context_usage', payload, meta),
          onCompacted: (payload: SseCompactedPayload, meta) =>
            applyDirectEvent('compacted', payload, meta),
          onDone: (payload: SseDonePayload, meta) => {
            terminalEventReceived = true;
            applyDirectEvent('done', payload, meta);
          },
          onError: (payload: SseErrorPayload, meta) => {
            terminalEventReceived = true;
            applyDirectEvent('error', payload, meta);
          },
        },
        controller.signal,
      );

      removeStreamController(resolvedChatId, controller);
      const hasQueuedSteer =
        hasStreamControllers(resolvedChatId) &&
        (state.queuedSteersByChat[resolvedChatId]?.length ?? 0) > 0;
      if (
        !terminalEventReceived &&
        !hasQueuedSteer &&
        isCurrentRun() &&
        state.liveStreamsByChat[resolvedChatId] &&
        !pendingDoneByChat.has(resolvedChatId)
      ) {
        const outcome = await reconcileChatAfterStreamDrop(resolvedChatId, isCurrentRun);
        if (
          outcome !== 'running' &&
          isCurrentRun() &&
          state.liveStreamsByChat[resolvedChatId] &&
          !pendingDoneByChat.has(resolvedChatId)
        ) {
          setState((prev) => {
            const nextLive = { ...prev.liveStreamsByChat };
            delete nextLive[resolvedChatId];
            return {
              ...prev,
              liveStreamsByChat: nextLive,
              chats: prev.chats.map((c) =>
                c.id === resolvedChatId ? { ...c, status: 'idle' } : c,
              ),
              subagentsByRoot: updateSubagentStatusInMap(
                prev.subagentsByRoot,
                resolvedChatId,
                'idle',
              ),
              sideChatsByRoot: updateSubagentStatusInMap(
                prev.sideChatsByRoot,
                resolvedChatId,
                'idle',
              ),
            };
          });
        }
      }
    } catch (err) {
      removeStreamController(resolvedChatId, controller);
      removeQueuedSteer();
      if (isAbortError(err)) {
        return;
      }

      const serverAccepted =
        userSavedReceived || directServerRunId !== undefined || streamOpened;
      const transientDrop = isTransientStreamDropError(err);

      // If this chat was just materialized for the first prompt and the backend
      // rejected/failed before accepting the message, roll back so no empty chat
      // lingers in the sidebar or database.
      if (
        !serverAccepted &&
        createdForFirstSend !== null &&
        !deletedChatIds.has(resolvedChatId) &&
        (state.messagesByChat[resolvedChatId]?.length ?? 0) === 0
      ) {
        const failedChatId = resolvedChatId;
        const rollbackProjectId = createdForFirstSend.project_id ?? null;
        const errMsg = toErrorMessage(err);
        deletedChatIds.add(failedChatId);
        viewedChatLru.delete(failedChatId);
        unwatchedStubChatIds.delete(failedChatId);
        streamRunIds.delete(failedChatId);
        clearServerRunTracking(failedChatId);
        pendingDoneByChat.delete(failedChatId);
        void api.deleteChat(failedChatId).catch(() => {});

        setState((prev) => {
          const nextMessages = { ...prev.messagesByChat };
          const nextCompactions = { ...prev.compactionsByChat };
          const nextContextTokens = { ...prev.contextTokensByChat };
          const nextQueued = { ...prev.queuedSteersByChat };
          const nextLive = { ...prev.liveStreamsByChat };
          const nextTasks = { ...prev.tasksByChat };
          const nextTaskStates = { ...prev.taskStateByChat };
          const nextSubsByRoot = { ...prev.subagentsByRoot };
          const nextSideByRoot = { ...prev.sideChatsByRoot };
          const nextAgentMsgs = { ...prev.agentMessagesByRoot };
          const nextActiveSub = { ...prev.activeSubagentIdByRoot };
          const nextTabsByRoot = { ...prev.rightPanelTabsByRoot };
          const nextActiveTabByRoot = { ...prev.activeRightTabIdByRoot };

          delete nextMessages[failedChatId];
          delete nextCompactions[failedChatId];
          delete nextContextTokens[failedChatId];
          delete nextQueued[failedChatId];
          delete nextLive[failedChatId];
          delete nextTasks[failedChatId];
          delete nextTaskStates[failedChatId];
          delete nextSubsByRoot[failedChatId];
          delete nextSideByRoot[failedChatId];
          delete nextAgentMsgs[failedChatId];
          delete nextActiveSub[failedChatId];

          const migratedTabs = nextTabsByRoot[failedChatId];
          const migratedActiveTab = nextActiveTabByRoot[failedChatId];
          delete nextTabsByRoot[failedChatId];
          delete nextActiveTabByRoot[failedChatId];

          const stillViewingFailed = prev.activeChatId === failedChatId;
          if (stillViewingFailed && migratedTabs && migratedTabs.length > 0) {
            nextTabsByRoot[LANDING_RIGHT_PANEL_KEY] = migratedTabs;
            nextActiveTabByRoot[LANDING_RIGHT_PANEL_KEY] =
              migratedActiveTab ?? migratedTabs[0].id;
          }

          const restoredDraft = withRestoredComposerDraftIfEmpty(
            prev,
            '',
            normalizedSegments,
            images,
          );
          const nextDrafts = { ...(restoredDraft.composerDraftByChat ?? prev.composerDraftByChat) };
          const nextDraftImages = {
            ...(restoredDraft.composerImagesByChat ?? prev.composerImagesByChat),
          };
          delete nextDrafts[failedChatId];
          delete nextDraftImages[failedChatId];

          return {
            ...prev,
            chats: prev.chats.filter((c) => c.id !== failedChatId),
            activeChatId: stillViewingFailed ? null : prev.activeChatId,
            activeProjectId: stillViewingFailed ? rollbackProjectId : prev.activeProjectId,
            error: stillViewingFailed ? errMsg : prev.error,
            errorsByChat: withoutChatErrors(prev.errorsByChat, [failedChatId]),
            subagentsByRoot: nextSubsByRoot,
            sideChatsByRoot: nextSideByRoot,
            agentMessagesByRoot: nextAgentMsgs,
            tasksByChat: nextTasks,
            taskStateByChat: nextTaskStates,
            activeSubagentIdByRoot: nextActiveSub,
            rightPanelTabsByRoot: nextTabsByRoot,
            activeRightTabIdByRoot: nextActiveTabByRoot,
            messagesByChat: nextMessages,
            compactionsByChat: nextCompactions,
            contextTokensByChat: nextContextTokens,
            queuedSteersByChat: nextQueued,
            liveStreamsByChat: nextLive,
            composerDraftByChat: nextDrafts,
            composerImagesByChat: nextDraftImages,
          };
        });
        return;
      }

      if (!serverAccepted && !deletedChatIds.has(resolvedChatId)) {
        setState((prev) => ({
          ...prev,
          errorsByChat: withChatError(prev.errorsByChat, resolvedChatId, toErrorMessage(err)),
          ...withRestoredComposerDraftIfEmpty(
            prev,
            resolvedChatId,
            normalizedSegments,
            images,
          ),
        }));
      }

      if (wasAlreadyGenerating && !userSavedReceived && activeLocalRunId === null) {
        const outcome = serverAccepted
          ? await reconcileChatAfterStreamDrop(
              resolvedChatId,
              () => !isHmrDisposed && !deletedChatIds.has(resolvedChatId),
            )
          : (await refreshChatQuietly(resolvedChatId))
            ? 'running'
            : 'settled';
        if (outcome !== 'running' && !hasStreamControllers(resolvedChatId)) {
          pendingDoneByChat.delete(resolvedChatId);
          setState((prev) => {
            const nextLive = { ...prev.liveStreamsByChat };
            delete nextLive[resolvedChatId];
            return {
              ...prev,
              liveStreamsByChat: nextLive,
              chats: prev.chats.map((c) =>
                c.id === resolvedChatId ? { ...c, status: 'idle' } : c,
              ),
              subagentsByRoot: updateSubagentStatusInMap(
                prev.subagentsByRoot,
                resolvedChatId,
                'idle',
              ),
              sideChatsByRoot: updateSubagentStatusInMap(
                prev.sideChatsByRoot,
                resolvedChatId,
                'idle',
              ),
            };
          });
        }
        return;
      }
      if (!isCurrentRun()) {
        return;
      }

      if (serverAccepted) {
        const outcome = await reconcileChatAfterStreamDrop(resolvedChatId, isCurrentRun);
        if (
          outcome === 'running' ||
          outcome === 'settled' ||
          !isCurrentRun() ||
          !state.liveStreamsByChat[resolvedChatId]
        ) {
          return;
        }
      }

      pendingDoneByChat.delete(resolvedChatId);
      setState((prev) => {
        const nextLive = { ...prev.liveStreamsByChat };
        delete nextLive[resolvedChatId];
        return {
          ...prev,
          errorsByChat:
            serverAccepted && transientDrop
              ? recordTransientStreamError(
                  prev.errorsByChat,
                  resolvedChatId,
                  TRANSIENT_STREAM_OFFLINE_MSG,
                )
              : withChatError(prev.errorsByChat, resolvedChatId, toErrorMessage(err)),
          liveStreamsByChat: nextLive,
          chats: prev.chats.map((c) =>
            c.id === resolvedChatId ? { ...c, status: 'idle' } : c,
          ),
          subagentsByRoot: updateSubagentStatusInMap(
            prev.subagentsByRoot,
            resolvedChatId,
            'idle',
          ),
          sideChatsByRoot: updateSubagentStatusInMap(
            prev.sideChatsByRoot,
            resolvedChatId,
            'idle',
          ),
        };
      });
      if (!serverAccepted) {
        void refreshChatQuietly(resolvedChatId);
      }
    } finally {
      removeQueuedSteer();
      removeStreamController(resolvedChatId, controller);
      if (
        activeLocalRunId !== null &&
        pendingIdleDirectRunIds.get(resolvedChatId) === activeLocalRunId
      ) {
        pendingIdleDirectRunIds.delete(resolvedChatId);
      }
    }
  },

  async stopGeneration(chatId: string): Promise<void> {
    suppressUnreadForChat(chatId);
    abortStreamControllers(chatId);
    setState((prev) => {
      const hasQueued = Boolean(prev.queuedSteersByChat[chatId]);
      const nextApprovals = clearChatPendingApprovals(prev.pendingApprovalsByChat, chatId);
      if (!hasQueued && nextApprovals === prev.pendingApprovalsByChat) return prev;
      const nextQueued = hasQueued ? { ...prev.queuedSteersByChat } : prev.queuedSteersByChat;
      if (hasQueued) delete nextQueued[chatId];
      return {
        ...prev,
        queuedSteersByChat: nextQueued,
        pendingApprovalsByChat: nextApprovals,
      };
    });
    try {
      await api.stopChat(chatId);
      const liveActive = await refreshChatQuietly(chatId);
      if (!liveActive && !hasStreamControllers(chatId) && !deletedChatIds.has(chatId)) {
        const prevServerRunId = serverRunIds.get(chatId);
        if (prevServerRunId) {
          markRunCompleted(prevServerRunId);
        }
        clearServerRunTracking(chatId);
        pendingDoneByChat.delete(chatId);
        setState((prev) => {
          const nextLive = { ...prev.liveStreamsByChat };
          delete nextLive[chatId];
          const nextQueued = { ...prev.queuedSteersByChat };
          delete nextQueued[chatId];
          return {
            ...prev,
            liveStreamsByChat: nextLive,
            queuedSteersByChat: nextQueued,
            pendingApprovalsByChat: clearChatPendingApprovals(prev.pendingApprovalsByChat, chatId),
            chats: prev.chats.map((c) => (c.id === chatId ? { ...c, status: 'idle' } : c)),
            subagentsByRoot: updateSubagentStatusInMap(prev.subagentsByRoot, chatId, 'idle'),
            sideChatsByRoot: updateSubagentStatusInMap(prev.sideChatsByRoot, chatId, 'idle'),
          };
        });
      }
      const target = findChatOrSubagent(state, chatId);
      const rootId = target?.root_chat_id ?? chatId;
      void harnessActions.loadChatSubagents(rootId);
    } catch (err) {
      setState((prev) => ({
        ...prev,
        errorsByChat: withChatError(prev.errorsByChat, chatId, toErrorMessage(err)),
      }));
      void refreshChatQuietly(chatId).then((live) => {
        if (!live && !hasStreamControllers(chatId) && !deletedChatIds.has(chatId)) {
          const prevServerRunId = serverRunIds.get(chatId);
          if (prevServerRunId) {
            markRunCompleted(prevServerRunId);
          }
          clearServerRunTracking(chatId);
          pendingDoneByChat.delete(chatId);
          setState((prev) => {
            const nextLive = { ...prev.liveStreamsByChat };
            delete nextLive[chatId];
            const nextQueued = { ...prev.queuedSteersByChat };
            delete nextQueued[chatId];
            return {
              ...prev,
              liveStreamsByChat: nextLive,
              queuedSteersByChat: nextQueued,
              pendingApprovalsByChat: clearChatPendingApprovals(
                prev.pendingApprovalsByChat,
                chatId,
              ),
              chats: prev.chats.map((c) => (c.id === chatId ? { ...c, status: 'idle' } : c)),
              subagentsByRoot: updateSubagentStatusInMap(prev.subagentsByRoot, chatId, 'idle'),
              sideChatsByRoot: updateSubagentStatusInMap(prev.sideChatsByRoot, chatId, 'idle'),
            };
          });
        }
      });
    }
  },

  async rewindToMessage(chatId: string, messageSeq: number, toolCallId?: string): Promise<boolean> {
    setState((prev) => ({
      ...prev,
      error: prev.activeChatId === chatId ? null : prev.error,
      errorsByChat: withChatError(prev.errorsByChat, chatId, null),
    }));
    try {
      const res = await api.rewindChat(chatId, messageSeq, toolCallId);
      if (deletedChatIds.has(chatId)) {
        return false;
      }
      const restoredImages: ComposerImage[] = (res.restored_images ?? []).map((img, idx) => ({
        id:
          typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function'
            ? crypto.randomUUID()
            : `rewound_${Date.now()}_${idx}_${Math.random().toString(36).slice(2, 8)}`,
        filename: img.filename,
        mimeType: img.mime_type,
        dataBase64: img.data_base64,
        previewUrl: `data:${img.mime_type};base64,${img.data_base64}`,
      }));

      const restoredSegments = fromWireSegments(res.restored_segments, res.restored_text);

      const preserveComposerDraft =
        Boolean(toolCallId) &&
        res.restored_text === '' &&
        (res.restored_segments?.length ?? 0) === 0 &&
        (res.restored_images?.length ?? 0) === 0;

      setState((prev) => {
        const nextDraftImages = preserveComposerDraft
          ? prev.composerImagesByChat
          : { ...prev.composerImagesByChat };
        if (!preserveComposerDraft) {
          if (restoredImages.length > 0) {
            nextDraftImages[chatId] = restoredImages;
          } else {
            delete nextDraftImages[chatId];
          }
        }
        const nextTokens =
          typeof res.context_tokens === 'number' && Number.isFinite(res.context_tokens)
            ? Math.max(0, Math.round(res.context_tokens))
            : res.messages.length === 0
              ? 0
              : undefined;
        const applyRewindMeta = (c: ChatSummary): ChatSummary => {
          if (c.id !== chatId) return c;
          if (res.messages.length === 0) {
            return {
              ...c,
              title: '',
              context_tokens: nextTokens ?? 0,
            };
          }
          if (nextTokens !== undefined) {
            return { ...c, context_tokens: nextTokens };
          }
          return c;
        };
        const mapChatRecord = (
          map: Record<string, ChatSummary[]>,
        ): Record<string, ChatSummary[]> => {
          for (const [rootId, list] of Object.entries(map)) {
            const idx = list.findIndex((item) => item.id === chatId);
            if (idx !== -1) {
              const updated = applyRewindMeta(list[idx]);
              if (updated === list[idx]) return map;
              const nextList = list.slice();
              nextList[idx] = updated;
              return { ...map, [rootId]: nextList };
            }
          }
          return map;
        };
        return {
          ...prev,
          chats: prev.chats.some((c) => c.id === chatId)
            ? prev.chats.map(applyRewindMeta)
            : prev.chats,
          subagentsByRoot: mapChatRecord(prev.subagentsByRoot),
          sideChatsByRoot: mapChatRecord(prev.sideChatsByRoot),
          messagesByChat: {
            ...prev.messagesByChat,
            [chatId]: res.messages,
          },
          compactionsByChat: {
            ...prev.compactionsByChat,
            [chatId]:
              res.compactions ??
              (prev.compactionsByChat[chatId] ?? []).filter((c) =>
                toolCallId ? c.after_seq <= messageSeq : c.after_seq < messageSeq,
              ),
          },
          contextTokensByChat: {
            ...prev.contextTokensByChat,
            [chatId]: nextTokens ?? prev.contextTokensByChat[chatId] ?? 0,
          },
          composerDraftByChat: preserveComposerDraft
            ? prev.composerDraftByChat
            : {
                ...prev.composerDraftByChat,
                [chatId]: restoredSegments,
              },
          composerImagesByChat: nextDraftImages,
          pendingApprovalsByChat: clearChatPendingApprovals(prev.pendingApprovalsByChat, chatId),
        };
      });

      const target = findChatOrSubagent(state, chatId);
      const rootId = target?.root_chat_id ?? chatId;
      void harnessActions.loadChatSubagents(rootId);
      void harnessActions.loadChatTasks(chatId);
      return !deletedChatIds.has(chatId);
    } catch (err) {
      setState((prev) => ({
        ...prev,
        errorsByChat: withChatError(prev.errorsByChat, chatId, toErrorMessage(err)),
      }));
      return false;
    }
  },

  async killOrDismissTerminal(id: string): Promise<void> {
    setState((prev) => ({ ...prev, error: null }));
    try {
      await api.killOrDismissTerminal(id);
    } catch (err) {
      setState((prev) => ({ ...prev, error: toErrorMessage(err) }));
    }
  },

  async sendTerminalStdin(id: string, input: string): Promise<void> {
    setState((prev) => ({ ...prev, error: null }));
    try {
      await api.sendTerminalStdin(id, input);
    } catch (err) {
      setState((prev) => ({ ...prev, error: toErrorMessage(err) }));
    }
  },

  getProviders(): Provider[] {
    return state.providers;
  },

  getPrompterConfig(): PrompterModelConfig | null {
    return state.prompterConfig;
  },

  getPrompterSession(draftKey: string): PrompterSessionState | undefined {
    return state.prompterSessionsByKey[draftKey];
  },

  getComposerDraft(chatId: string): ComposerSegment[] {
    return state.composerDraftByChat[chatId] ?? [];
  },

  getComposerImages(chatId: string): ComposerImage[] {
    return state.composerImagesByChat[chatId] ?? [];
  },

  isChatDeleted(chatId: string): boolean {
    return deletedChatIds.has(chatId);
  },

  setComposerDraft(chatId: string, segments: ComposerSegment[]): void {
    const normalized = normalizeComposerSegments(segments);
    setState((prev) => {
      const existing = prev.composerDraftByChat[chatId] ?? [];
      if (areComposerSegmentsEqual(existing, normalized)) {
        return prev;
      }
      const nextDrafts = { ...prev.composerDraftByChat };
      if (normalized.length === 0) {
        delete nextDrafts[chatId];
      } else {
        nextDrafts[chatId] = normalized;
      }
      return {
        ...prev,
        composerDraftByChat: nextDrafts,
      };
    });
  },

  setComposerImages(chatId: string, images: ComposerImage[]): void {
    setState((prev) => {
      const nextMap = { ...prev.composerImagesByChat };
      if (images.length === 0) {
        delete nextMap[chatId];
      } else {
        nextMap[chatId] = images;
      }
      return {
        ...prev,
        composerImagesByChat: nextMap,
      };
    });
  },

  addComposerImages(chatId: string, images: ComposerImage[]): void {
    if (images.length === 0) return;
    setState((prev) => {
      const existing = prev.composerImagesByChat[chatId] ?? [];
      return {
        ...prev,
        composerImagesByChat: {
          ...prev.composerImagesByChat,
          [chatId]: [...existing, ...images],
        },
      };
    });
  },

  removeComposerImage(chatId: string, imageId: string): void {
    setState((prev) => {
      const existing = prev.composerImagesByChat[chatId];
      if (!existing) return prev;
      const filtered = existing.filter((img) => img.id !== imageId);
      const nextMap = { ...prev.composerImagesByChat };
      if (filtered.length === 0) {
        delete nextMap[chatId];
      } else {
        nextMap[chatId] = filtered;
      }
      return {
        ...prev,
        composerImagesByChat: nextMap,
      };
    });
  },

  restoreComposerDraftIfEmpty(
    chatKey: string,
    segments: ComposerSegment[],
    images: ComposerImage[] = [],
  ): void {
    setState((prev) => {
      const restored = withRestoredComposerDraftIfEmpty(prev, chatKey, segments, images);
      if (
        restored.composerDraftByChat === prev.composerDraftByChat &&
        restored.composerImagesByChat === prev.composerImagesByChat
      ) {
        return prev;
      }
      return {
        ...prev,
        ...restored,
      };
    });
  },

  setSettingsOpen(open: boolean): void {
    setState((prev) => (prev.settingsOpen === open ? prev : { ...prev, settingsOpen: open }));
  },

  async loadToolCallDetail(
    chatId: string,
    messageId: string,
    toolCallId: string,
  ): Promise<void> {
    if (!chatId || !messageId || !toolCallId || deletedChatIds.has(chatId)) return;
    const key = `${chatId}:${messageId}:${toolCallId}`;
    const existing = inFlightToolDetailLoads.get(key);
    if (existing) {
      return existing;
    }

    let run: Promise<void> | undefined;
    run = (async () => {
      try {
        const detail = await api.getToolCallDetail(chatId, messageId, toolCallId);
        if (isHmrDisposed || deletedChatIds.has(chatId)) return;
        setState((prev) => {
          const messages = prev.messagesByChat[chatId];
          if (!messages) return prev;
          const msgIdx = messages.findIndex((m) => m.id === messageId);
          if (msgIdx === -1) return prev;
          const targetMsg = messages[msgIdx];
          let blockChanged = false;
          const nextBlocks = targetMsg.blocks.map((block) => {
            if (block.type !== 'tool_call' || block.id !== toolCallId) {
              return block;
            }
            if (
              block.arguments === detail.arguments &&
              (block.result ?? null) === detail.result &&
              block.truncated === false
            ) {
              return block;
            }
            blockChanged = true;
            return {
              ...block,
              arguments: detail.arguments,
              result: detail.result,
              truncated: false,
            };
          });
          if (!blockChanged) return prev;
          const nextMessages = messages.slice();
          nextMessages[msgIdx] = {
            ...targetMsg,
            blocks: nextBlocks,
          };
          return {
            ...prev,
            messagesByChat: {
              ...prev.messagesByChat,
              [chatId]: nextMessages,
            },
          };
        });
      } catch (err) {
        if (!isHmrDisposed && !deletedChatIds.has(chatId)) {
          setState((prev) => ({
            ...prev,
            errorsByChat: withChatError(prev.errorsByChat, chatId, toErrorMessage(err)),
          }));
        }
      } finally {
        if (inFlightToolDetailLoads.get(key) === run) {
          inFlightToolDetailLoads.delete(key);
        }
      }
    })();

    inFlightToolDetailLoads.set(key, run);
    return run;
  },

  setError(error: string | null): void {
    setState((prev) => (prev.error === error ? prev : { ...prev, error }));
  },

  clearError(): void {
    stopBackendTimeoutRecoveryPoll();
    setState((prev) => {
      const nextErrors = prev.activeChatId
        ? withChatError(prev.errorsByChat, prev.activeChatId, null)
        : prev.errorsByChat;
      if (prev.error === null && nextErrors === prev.errorsByChat) return prev;
      return { ...prev, error: null, errorsByChat: nextErrors };
    });
  },

  setChatError(chatId: string, error: string | null): void {
    setState((prev) => {
      const next = withChatError(prev.errorsByChat, chatId, error);
      return next === prev.errorsByChat ? prev : { ...prev, errorsByChat: next };
    });
  },

  clearChatError(chatId: string | null | undefined): void {
    if (!chatId) return;
    setState((prev) => {
      const next = withChatError(prev.errorsByChat, chatId, null);
      return next === prev.errorsByChat ? prev : { ...prev, errorsByChat: next };
    });
  },

  refreshNativeSttStatus(): void {
    refreshNativeSttStatus();
  },

  setNativeSttSnapshot(patch: Partial<SttStatusResponse>): void {
    const now = Date.now();
    setState((prev) => {
      const base: SttStatusResponse = prev.nativeSttSnapshot?.status ?? {
        available: true,
        model_loaded: false,
        recording: false,
        recording_ms: 0,
        owner_key: null,
        transcribing: false,
        error: null,
      };
      return {
        ...prev,
        nativeSttSnapshot: {
          status: { ...base, ...patch },
          requestedAtMs: now,
          syncedAtMs: now,
        },
      };
    });
  },

  async requestBackendRestart(mode: 'when_idle' | 'now' | 'cancel'): Promise<void> {
    if (mode === 'now') {
      setState((prev) => ({ ...prev, backendRestarting: true }));
      startBackendRestartMonitor();
    }
    try {
      const status = await api.requestSystemRestart({ mode });
      const restartingNow =
        mode === 'cancel'
          ? Boolean(status.restarting)
          : mode === 'now' || isStatusActivelyRestarting(status);
      if (restartingNow) {
        startBackendRestartMonitor();
      } else {
        stopBackendRestartMonitor();
      }
      setState((prev) => ({
        ...prev,
        systemUpdateStatus: status,
        backendRestarting: restartingNow,
        error:
          !restartingNow && prev.error === BACKEND_RESTART_TIMEOUT_ERROR
            ? null
            : prev.error,
      }));
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err ?? '');
      const isNotFound = msg.includes('404') || msg.toLowerCase().includes('not found');
      if (isNotFound || mode === 'cancel') {
        stopBackendRestartMonitor();
        clearStaleRestartUiState();
      } else if (mode === 'when_idle' || mode === 'now') {
        // Backend may have already exited to apply the staged update.
        startBackendRestartMonitor();
        setState((prev) => ({ ...prev, backendRestarting: true }));
      }
    }
  },

  async setAutoRestartWhenIdle(enabled: boolean): Promise<void> {
    setState((prev) =>
      prev.systemUpdateStatus
        ? {
            ...prev,
            systemUpdateStatus: {
              ...prev.systemUpdateStatus,
              auto_restart_when_idle: enabled,
            },
          }
        : prev,
    );
    try {
      const status = await api.requestSystemRestart({ auto_restart_when_idle: enabled });
      const restartingNow = isStatusActivelyRestarting(status);
      if (restartingNow) {
        startBackendRestartMonitor();
      } else {
        stopBackendRestartMonitor();
      }
      setState((prev) => ({
        ...prev,
        systemUpdateStatus: status,
        backendRestarting: restartingNow,
      }));
    } catch {
      // Silently ignore (e.g. 404 on older backend binary).
    }
  },

  setPrompterEnabled(enabled: boolean): void {
    setState((prev) =>
      prev.prompterEnabled === enabled ? prev : { ...prev, prompterEnabled: enabled },
    );
  },

  togglePrompterEnabled(): void {
    setState((prev) => ({ ...prev, prompterEnabled: !prev.prompterEnabled }));
  },

  setPrompterConfig(config: PrompterModelConfig | null): void {
    const normalized = config ? normalizePrompterConfig(config) : null;
    setState((prev) => {
      const a = prev.prompterConfig;
      if (
        a === normalized ||
        (a &&
          normalized &&
          a.providerId === normalized.providerId &&
          a.model === normalized.model &&
          a.reasoning === normalized.reasoning)
      ) {
        return prev;
      }
      return { ...prev, prompterConfig: normalized };
    });
  },

  async sendPrompterMessage(params: {
    draftKey: string;
    chatId: string | null;
    providerId: string;
    model: string;
    reasoning: ReasoningLevel;
    text: string;
    images?: ComposerImage[];
    attachmentNames?: string[];
  }): Promise<void> {
    const trimmedText = params.text.trim();
    const { draftKey } = params;

    const existingSession = state.prompterSessionsByKey[draftKey];
    const existingMessages = existingSession
      ? finalizePrompterMessages(existingSession.messages)
      : [];
    const newImages = extractNewPrompterImages(existingMessages, params.images ?? []);
    if (!trimmedText && newImages.length === 0) return;

    const prevController = prompterControllers.get(draftKey);
    if (prevController) {
      prevController.abort();
      prompterControllers.delete(draftKey);
    }

    const runSeq = (prompterRunSeqByKey.get(draftKey) ?? 0) + 1;
    prompterRunSeqByKey.set(draftKey, runSeq);

    const wireMessages: PrompterMessageInput[] = [];
    for (const msg of existingMessages) {
      const hasImages = Boolean(msg.images && msg.images.length > 0);
      if (msg.content.trim().length > 0 || (msg.role === 'user' && hasImages)) {
        wireMessages.push({
          role: msg.role,
          content: msg.content,
          ...(msg.role === 'user' && hasImages ? { images: msg.images } : {}),
        });
      }
    }
    wireMessages.push({
      role: 'user',
      content: trimmedText,
      ...(newImages.length > 0 ? { images: newImages } : {}),
    });

    const userMsg: PrompterMessage = {
      id: makePrompterMessageId('prompter_u'),
      role: 'user',
      content: trimmedText,
      ...(newImages.length > 0 ? { images: newImages } : {}),
    };
    const assistantId = makePrompterMessageId('prompter_a');
    const assistantMsg: PrompterMessage = {
      id: assistantId,
      role: 'assistant',
      content: '',
      thinking: '',
      isStreaming: true,
    };

    setState((prev) => {
      const prevSession = prev.prompterSessionsByKey[draftKey];
      const baseMessages = prevSession ? finalizePrompterMessages(prevSession.messages) : [];
      return {
        ...prev,
        prompterSessionsByKey: {
          ...prev.prompterSessionsByKey,
          [draftKey]: {
            messages: [...baseMessages, userMsg, assistantMsg],
            isGenerating: true,
            error: null,
            editingPrompt: null,
          },
        },
      };
    });

    const controller = new AbortController();
    prompterControllers.set(draftKey, controller);

    let finalized = false;
    const finishSession = (errorMessage: string | null): void => {
      if (finalized) return;
      finalized = true;
      if (prompterControllers.get(draftKey) === controller) {
        prompterControllers.delete(draftKey);
      }
      if (prompterRunSeqByKey.get(draftKey) !== runSeq) return;
      setState((prev) => {
        const current = prev.prompterSessionsByKey[draftKey];
        if (!current) return prev;
        const nextMessages = finalizePrompterMessages(current.messages);
        return {
          ...prev,
          prompterSessionsByKey: {
            ...prev.prompterSessionsByKey,
            [draftKey]: {
              ...current,
              messages: nextMessages,
              isGenerating: false,
              error: errorMessage,
            },
          },
        };
      });
    };

    try {
      await api.streamPrompter(
        {
          chat_id: params.chatId,
          provider_id: params.providerId,
          model: params.model,
          reasoning: params.reasoning,
          messages: wireMessages,
          ...(params.attachmentNames && params.attachmentNames.length > 0
            ? { attachment_names: params.attachmentNames }
            : {}),
        },
        {
          onThinkingDelta: (delta) => {
            if (prompterRunSeqByKey.get(draftKey) !== runSeq || !delta) return;
            setStateBatched((prev) => {
              const current = prev.prompterSessionsByKey[draftKey];
              if (!current) return prev;
              const idx = current.messages.findIndex((m) => m.id === assistantId);
              if (idx === -1) return prev;
              const target = current.messages[idx];
              const nextMessages = current.messages.slice();
              nextMessages[idx] = {
                ...target,
                thinking: `${target.thinking ?? ''}${delta}`,
              };
              return {
                ...prev,
                prompterSessionsByKey: {
                  ...prev.prompterSessionsByKey,
                  [draftKey]: {
                    ...current,
                    messages: nextMessages,
                  },
                },
              };
            });
          },
          onContentDelta: (delta) => {
            if (prompterRunSeqByKey.get(draftKey) !== runSeq || !delta) return;
            setStateBatched((prev) => {
              const current = prev.prompterSessionsByKey[draftKey];
              if (!current) return prev;
              const idx = current.messages.findIndex((m) => m.id === assistantId);
              if (idx === -1) return prev;
              const target = current.messages[idx];
              const nextMessages = current.messages.slice();
              nextMessages[idx] = {
                ...target,
                content: `${target.content}${delta}`,
              };
              return {
                ...prev,
                prompterSessionsByKey: {
                  ...prev.prompterSessionsByKey,
                  [draftKey]: {
                    ...current,
                    messages: nextMessages,
                  },
                },
              };
            });
          },
          onDone: () => {
            if (prompterRunSeqByKey.get(draftKey) !== runSeq) return;
            finishSession(null);
          },
          onError: (message) => {
            if (prompterRunSeqByKey.get(draftKey) !== runSeq) return;
            finishSession(message || 'Prompter stream error');
          },
        },
        controller.signal,
      );
      if (!finalized && prompterRunSeqByKey.get(draftKey) === runSeq) {
        finishSession(null);
      }
    } catch (err) {
      if (controller.signal.aborted || isAbortError(err)) {
        if (prompterControllers.get(draftKey) === controller) {
          prompterControllers.delete(draftKey);
        }
        return;
      }
      if (prompterRunSeqByKey.get(draftKey) !== runSeq) return;
      finishSession(toErrorMessage(err));
    } finally {
      if (prompterControllers.get(draftKey) === controller) {
        prompterControllers.delete(draftKey);
      }
    }
  },

  stopPrompter(draftKey: string): void {
    const nextSeq = (prompterRunSeqByKey.get(draftKey) ?? 0) + 1;
    prompterRunSeqByKey.set(draftKey, nextSeq);
    const controller = prompterControllers.get(draftKey);
    if (controller) {
      controller.abort();
      prompterControllers.delete(draftKey);
    }
    setState((prev) => {
      const current = prev.prompterSessionsByKey[draftKey];
      if (!current) return prev;
      const nextMessages = finalizePrompterMessages(current.messages);
      if (!current.isGenerating && nextMessages === current.messages) {
        return prev;
      }
      return {
        ...prev,
        prompterSessionsByKey: {
          ...prev.prompterSessionsByKey,
          [draftKey]: {
            ...current,
            messages: nextMessages,
            isGenerating: false,
          },
        },
      };
    });
  },

  clearPrompterSession(draftKey: string): void {
    const nextSeq = (prompterRunSeqByKey.get(draftKey) ?? 0) + 1;
    prompterRunSeqByKey.set(draftKey, nextSeq);
    const controller = prompterControllers.get(draftKey);
    if (controller) {
      controller.abort();
      prompterControllers.delete(draftKey);
    }
    setState((prev) => {
      if (!(draftKey in prev.prompterSessionsByKey)) return prev;
      const nextSessions = { ...prev.prompterSessionsByKey };
      delete nextSessions[draftKey];
      return {
        ...prev,
        prompterSessionsByKey: nextSessions,
      };
    });
  },

  setPrompterEditing(draftKey: string, text: string | null): void {
    setState((prev) => {
      const current = prev.prompterSessionsByKey[draftKey];
      if (!current || current.editingPrompt === text) return prev;
      return {
        ...prev,
        prompterSessionsByKey: {
          ...prev.prompterSessionsByKey,
          [draftKey]: {
            ...current,
            editingPrompt: text,
          },
        },
      };
    });
  },

  clearPrompterError(draftKey: string): void {
    setState((prev) => {
      const current = prev.prompterSessionsByKey[draftKey];
      if (!current || current.error === null) return prev;
      return {
        ...prev,
        prompterSessionsByKey: {
          ...prev.prompterSessionsByKey,
          [draftKey]: {
            ...current,
            error: null,
          },
        },
      };
    });
  },
};

export function shallowEqual<T>(a: T, b: T): boolean {
  if (Object.is(a, b)) return true;
  if (typeof a !== 'object' || a === null || typeof b !== 'object' || b === null) {
    return false;
  }

  const aIsArray = Array.isArray(a);
  const bIsArray = Array.isArray(b);
  if (aIsArray || bIsArray) {
    if (!aIsArray || !bIsArray) return false;
    if (a.length !== b.length) return false;
    for (let i = 0; i < a.length; i++) {
      if (!Object.is(a[i], b[i])) return false;
    }
    return true;
  }

  const protoA = Object.getPrototypeOf(a);
  const protoB = Object.getPrototypeOf(b);
  if (
    (protoA !== null && protoA !== Object.prototype) ||
    (protoB !== null && protoB !== Object.prototype)
  ) {
    return false;
  }

  const objA = a as Record<string, unknown>;
  const objB = b as Record<string, unknown>;
  const keysA = Object.keys(objA);
  const keysB = Object.keys(objB);
  if (keysA.length !== keysB.length) return false;

  for (let i = 0; i < keysA.length; i++) {
    const key = keysA[i];
    if (!Object.prototype.hasOwnProperty.call(objB, key) || !Object.is(objA[key], objB[key])) {
      return false;
    }
  }
  return true;
}

interface SelectorCache<T> {
  hasValue: boolean;
  state: HarnessState;
  selector: (state: HarnessState) => T;
  isEqual: (a: T, b: T) => boolean;
  value: T;
}

export function useStoreSelector<T>(
  selector: (state: HarnessState) => T,
  isEqual: (a: T, b: T) => boolean = Object.is,
): T {
  const cacheRef = useRef<SelectorCache<T> | null>(null);

  const getSelection = (): T => {
    const currentState = getSnapshot();
    const cached = cacheRef.current;
    if (
      cached !== null &&
      cached.hasValue &&
      cached.state === currentState &&
      cached.selector === selector &&
      cached.isEqual === isEqual
    ) {
      return cached.value;
    }

    const nextValue = selector(currentState);
    if (cached !== null && cached.hasValue && isEqual(cached.value, nextValue)) {
      cached.state = currentState;
      cached.selector = selector;
      cached.isEqual = isEqual;
      return cached.value;
    }

    cacheRef.current = {
      hasValue: true,
      state: currentState,
      selector,
      isEqual,
      value: nextValue,
    };
    return nextValue;
  };

  return useSyncExternalStore(subscribe, getSelection, getSelection);
}

export function subscribeStore(listener: () => void): () => void {
  return subscribe(listener);
}

export function useHarnessStore(): HarnessState {
  return useSyncExternalStore(subscribe, getSnapshot, getSnapshot);
}

interface StoreHmrData {
  state: HarnessState;
  nextRunId: number;
  hasInitialized: boolean;
  streamRunIds: Array<[string, number]>;
  serverRunIds: Array<[string, string]>;
  serverLastSeqs: Array<[string, number]>;
  completedRunIds: string[];
  supersededRunIds: string[];
  pendingDoneByChat: Array<[string, PendingDoneInfo]>;
  deletedChatIds: string[];
  viewedChatLru?: string[];
  unwatchedStubChatIds?: string[];
}

interface StoreHmrBridge {
  snapshotAndDispose: () => StoreHmrData;
}

const STORE_HMR_GLOBAL_KEY = '__HARNESS2000_STORE_HMR__';
let disposedHmrSnapshot: StoreHmrData | null = null;

function disposeCurrentStoreInstance(): StoreHmrData {
  if (disposedHmrSnapshot !== null) {
    return disposedHmrSnapshot;
  }

  flushPendingComposerDrafts();
  if (typeof window !== 'undefined') {
    window.removeEventListener('beforeunload', flushPendingComposerDrafts);
    window.removeEventListener('pagehide', flushPendingComposerDrafts);
    window.removeEventListener('online', handleWindowOnline);
  }
  if (typeof document !== 'undefined') {
    document.removeEventListener('visibilitychange', handleDocumentVisibilityChange);
  }
  pendingStreamResyncChatIds.clear();
  transientStreamErrorByChat.clear();
  suppressedUnreadChatIds.clear();

  isHmrDisposed = true;
  disposedHmrSnapshot = {
    state,
    nextRunId,
    hasInitialized,
    streamRunIds: Array.from(streamRunIds.entries()),
    serverRunIds: Array.from(serverRunIds.entries()),
    serverLastSeqs: Array.from(serverLastSeqs.entries()),
    completedRunIds: Array.from(completedRunIds.values()),
    supersededRunIds: Array.from(supersededRunIds.values()),
    pendingDoneByChat: Array.from(pendingDoneByChat.entries()),
    deletedChatIds: Array.from(deletedChatIds.values()),
    viewedChatLru: Array.from(viewedChatLru.values()),
    unwatchedStubChatIds: Array.from(unwatchedStubChatIds.values()),
  };

  activeEventsSubscriberId = null;
  lastSyncedWatchKey = '';
  inFlightToolDetailLoads.clear();
  stopBackendRestartMonitor();

  if (globalEventsController) {
    globalEventsController.abort();
    globalEventsController = null;
  }
  for (const ctrl of compactControllers.values()) {
    ctrl.abort();
  }
  compactControllers.clear();
  for (const ctrl of prompterControllers.values()) {
    ctrl.abort();
  }
  prompterControllers.clear();
  prompterRunSeqByKey.clear();
  for (const set of streamControllers.values()) {
    for (const controller of set) {
      controller.abort();
    }
  }
  streamControllers.clear();
  pendingIdleDirectRunIds.clear();

  cancelScheduledNotify();
  if (rafId !== null) {
    cancelAnimationFrame(rafId);
    rafId = null;
  }
  listeners.clear();

  return disposedHmrSnapshot;
}

const hmr = import.meta.hot;
if (hmr) {
  const globalScope = globalThis as Record<string, unknown>;
  const prevBridge = globalScope[STORE_HMR_GLOBAL_KEY] as StoreHmrBridge | undefined;
  const hotData: Partial<StoreHmrData> | undefined = prevBridge
    ? prevBridge.snapshotAndDispose()
    : (hmr.data as Partial<StoreHmrData> | undefined);

  globalScope[STORE_HMR_GLOBAL_KEY] = {
    snapshotAndDispose: disposeCurrentStoreInstance,
  } satisfies StoreHmrBridge;

  hmr.dispose((data) => {
    Object.assign(data as Record<string, unknown>, disposeCurrentStoreInstance());
  });

  if (hotData?.state) {
    const normalizedDrafts: Record<string, ComposerSegment[]> = {
      ...readPersistedComposerDrafts(),
    };
    for (const [key, entry] of Object.entries(hotData.state.composerDraftByChat ?? {})) {
      const parsed = parsePersistedComposerSegments(entry);
      if (parsed.length > 0) {
        normalizedDrafts[key] = parsed;
      } else {
        delete normalizedDrafts[key];
      }
    }
    const normalizedPrompterSessions: Record<string, PrompterSessionState> = {};
    for (const [key, session] of Object.entries(hotData.state.prompterSessionsByKey ?? {})) {
      if (!session || !Array.isArray(session.messages)) continue;
      normalizedPrompterSessions[key] = {
        ...session,
        messages: finalizePrompterMessages(session.messages),
        isGenerating: false,
      };
    }
    state = {
      ...state,
      ...hotData.state,
      prompterEnabled:
        typeof hotData.state.prompterEnabled === 'boolean'
          ? hotData.state.prompterEnabled
          : readPersistedPrompterEnabled(),
      prompterConfig:
        hotData.state.prompterConfig !== undefined
          ? normalizePrompterConfig(hotData.state.prompterConfig)
          : readPersistedPrompterConfig(),
      prompterSessionsByKey: normalizedPrompterSessions,
      tasksByChat: hotData.state.tasksByChat ?? {},
      taskStateByChat: hotData.state.taskStateByChat ?? {},
      compactionsByChat: hotData.state.compactionsByChat ?? {},
      contextTokensByChat: hotData.state.contextTokensByChat ?? {},
      pendingApprovalsByChat: hotData.state.pendingApprovalsByChat ?? {},
      composerDraftByChat: normalizedDrafts,
      unreadCompletedChatIds:
        hotData.state.unreadCompletedChatIds ??
        readPersistedUnreadCompletedChats(hotData.state.activeChatId ?? null),
      errorsByChat: hotData.state.errorsByChat ?? {},
      agentActivityByChat: hotData.state.agentActivityByChat ?? {},
      systemUpdateStatus:
        hotData.state.systemUpdateStatus &&
        isStatusActivelyRestarting(hotData.state.systemUpdateStatus)
          ? {
              ...hotData.state.systemUpdateStatus,
              restarting: false,
              restart_pending: false,
            }
          : (hotData.state.systemUpdateStatus ?? null),
      backendRestarting: false,
      nativeSttSnapshot: hotData.state.nativeSttSnapshot ?? null,
    };
    nextRunId = hotData.nextRunId ?? 1;
    hasInitialized = Boolean(hotData.hasInitialized);
    for (const [k, v] of hotData.streamRunIds ?? []) streamRunIds.set(k, v);
    for (const [k, v] of hotData.serverRunIds ?? []) serverRunIds.set(k, v);
    for (const [k, v] of hotData.serverLastSeqs ?? []) serverLastSeqs.set(k, v);
    for (const id of hotData.completedRunIds ?? []) completedRunIds.add(id);
    for (const id of hotData.supersededRunIds ?? []) supersededRunIds.add(id);
    for (const [k, v] of hotData.pendingDoneByChat ?? []) pendingDoneByChat.set(k, v);
    for (const id of hotData.deletedChatIds ?? []) deletedChatIds.add(id);
    viewedChatLru.clear();
    for (const id of hotData.viewedChatLru ?? []) touchViewedChat(id);
    for (const id of getViewedChatIds(state)) touchViewedChat(id);
    for (const id of hotData.unwatchedStubChatIds ?? []) unwatchedStubChatIds.add(id);

    if (hasInitialized) {
      startGlobalEventSubscription();
      refreshSystemStatusAndActivity();
      if (
        typeof api.listSideChats === 'function' &&
        !(state.usageStatus?.enabled && state.usageStatus.mode !== 'normal')
      ) {
        void api
          .listSideChats()
          .then((sideChats) => {
            hasLoadedAllSideChats = true;
            setState((prev) => {
              const grouped: Record<string, ChatSummary[]> = {};
              for (const sc of sideChats) {
                if (!sc.root_chat_id || deletedChatIds.has(sc.id) || deletedChatIds.has(sc.root_chat_id)) {
                  continue;
                }
                const synced =
                  prev.liveStreamsByChat[sc.id] && sc.status !== 'generating'
                    ? { ...sc, status: 'generating' as const }
                    : sc;
                const bucket = grouped[sc.root_chat_id];
                if (bucket) {
                  bucket.push(synced);
                } else {
                  grouped[sc.root_chat_id] = [synced];
                }
              }
              return { ...prev, sideChatsByRoot: grouped };
            });
          })
          .catch(() => {
            // Ignore 404 before backend binary restart.
          });
      }
    }
    if (Object.keys(state.liveStreamsByChat).length > 0) {
      ensureAnimationLoop();
    }
    if (
      hasInitialized &&
      state.providers.length === 0 &&
      state.projects.length === 0 &&
      state.chats.length === 0
    ) {
      void harnessActions.init();
    }
  }
}
