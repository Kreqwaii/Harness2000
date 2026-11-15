import { useSyncExternalStore } from 'react';
import { api, type SseEventMeta } from '../api/client';
import type {
  AgentMessage,
  ChatDetailResponse,
  ChatSummary,
  ComposerImage,
  ComposerSegment,
  CreateChatRequest,
  LiveStreamState,
  LiveTurnBlock,
  LiveTurnSnapshot,
  Message,
  Project,
  Provider,
  QueuedSteerMessage,
  ReasoningLevel,
  RightPanelView,
  SseActiveTurnsSyncPayload,
  SseDonePayload,
  SseErrorPayload,
  SseScopedTurnEventPayload,
  SseStagePayload,
  SseTitleUpdatedPayload,
  SseToolCallResultPayload,
  SseToolCallStartPayload,
  TerminalSummary,
  TurnBlock,
} from '../types';
import {
  areComposerSegmentsEqual,
  fromWireSegments,
  hasSendableDraftContent,
  normalizeComposerSegments,
  segmentsToPlainText,
  toWireSegments,
} from '../utils/segments';

export interface HarnessState {
  providers: Provider[];
  projects: Project[];
  activeProjectId: string | null;
  chats: ChatSummary[];
  activeChatId: string | null;
  subagentsByRoot: Record<string, ChatSummary[]>;
  agentMessagesByRoot: Record<string, AgentMessage[]>;
  rightPanelOpen: boolean;
  rightPanelExpanded: boolean;
  rightPanelView: RightPanelView;
  activeSubagentIdByRoot: Record<string, string | null>;
  loadingSubagentMessages: boolean;
  messagesByChat: Record<string, Message[]>;
  queuedSteersByChat: Record<string, QueuedSteerMessage[]>;
  liveStreamsByChat: Record<string, LiveStreamState>;
  composerDraftByChat: Record<string, ComposerSegment[]>;
  composerImagesByChat: Record<string, ComposerImage[]>;
  terminals: TerminalSummary[];
  loadingChats: boolean;
  loadingMessages: boolean;
  settingsOpen: boolean;
  error: string | null;
}

export interface ChatConfigPatch {
  title?: string;
  project_id?: string | null;
  provider_id?: string | null;
  model?: string;
  reasoning?: ReasoningLevel;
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
const ACTIVE_CHAT_STORAGE_KEY = 'harness2000.activeChatId';
const RIGHT_PANEL_OPEN_STORAGE_KEY = 'harness2000.rightPanelOpen';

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

let state: HarnessState = {
  providers: [],
  projects: [],
  activeProjectId: null,
  chats: [],
  activeChatId: null,
  subagentsByRoot: {},
  agentMessagesByRoot: {},
  rightPanelOpen: readPersistedRightPanelOpen(),
  rightPanelExpanded: false,
  rightPanelView: 'home',
  activeSubagentIdByRoot: {},
  loadingSubagentMessages: false,
  messagesByChat: {},
  queuedSteersByChat: {},
  liveStreamsByChat: {},
  composerDraftByChat: {},
  composerImagesByChat: {},
  terminals: [],
  loadingChats: false,
  loadingMessages: false,
  settingsOpen: false,
  error: null,
};

const listeners = new Set<() => void>();
const streamControllers = new Map<string, Set<AbortController>>();
const pendingIdleDirectRunIds = new Map<string, number>();
const streamRunIds = new Map<string, number>();
const serverRunIds = new Map<string, string>();
const serverLastSeqs = new Map<string, number>();
const completedRunIds = new Set<string>();
const supersededRunIds = new Set<string>();
const pendingDoneByChat = new Map<string, PendingDoneInfo>();
const deletedChatIds = new Set<string>();
const pendingTitleWaiters = new Set<string>();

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
  }
}

function abortStreamControllers(chatId: string): void {
  const set = streamControllers.get(chatId);
  if (!set) return;
  for (const ctrl of set) {
    ctrl.abort();
  }
  streamControllers.delete(chatId);
  pendingIdleDirectRunIds.delete(chatId);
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
let globalEventsController: AbortController | null = null;
let hasInitialized = false;
let hasGlobalSyncOnce = false;
let activeInitPromise: Promise<void> | null = null;
let isHmrDisposed = false;

function readPersistedActiveChatId(): string | null {
  try {
    if (typeof window === 'undefined') return null;
    const raw = window.sessionStorage.getItem(ACTIVE_CHAT_STORAGE_KEY);
    return raw && raw.trim() ? raw : null;
  } catch {
    return null;
  }
}

function persistActiveChatId(chatId: string | null): void {
  try {
    if (typeof window === 'undefined') return;
    if (chatId) {
      window.sessionStorage.setItem(ACTIVE_CHAT_STORAGE_KEY, chatId);
    } else {
      window.sessionStorage.removeItem(ACTIVE_CHAT_STORAGE_KEY);
    }
  } catch {
    // Ignore storage errors (e.g. privacy mode / disabled storage)
  }
}

function isSubagentViewed(prev: HarnessState, chatId: string): boolean {
  if (!prev.activeChatId) return false;
  return prev.activeSubagentIdByRoot[prev.activeChatId] === chatId;
}

function findChatOrSubagent(prev: HarnessState, chatId: string): ChatSummary | undefined {
  const rootMatch = prev.chats.find((c) => c.id === chatId);
  if (rootMatch) return rootMatch;
  for (const list of Object.values(prev.subagentsByRoot)) {
    const subMatch = list.find((s) => s.id === chatId);
    if (subMatch) return subMatch;
  }
  return undefined;
}

function updateSubagentStatusInMap(
  map: Record<string, ChatSummary[]>,
  chatId: string,
  status: 'idle' | 'generating',
): Record<string, ChatSummary[]> {
  for (const [rootId, list] of Object.entries(map)) {
    const idx = list.findIndex((s) => s.id === chatId);
    if (idx !== -1) {
      if (list[idx].status === status) return map;
      const nextList = list.slice();
      nextList[idx] = { ...list[idx], status };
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
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null;
}

function notify(): void {
  if (isHmrDisposed) return;
  for (const listener of listeners) {
    listener();
  }
}

function setState(updater: (prev: HarnessState) => HarnessState): void {
  if (isHmrDisposed) return;
  const prevActiveChatId = state.activeChatId;
  const prevRightOpen = state.rightPanelOpen;
  const next = updater(state);
  if (next === state) return;
  state = next;
  if (next.activeChatId !== prevActiveChatId) {
    persistActiveChatId(next.activeChatId);
  }
  if (next.rightPanelOpen !== prevRightOpen) {
    persistRightPanelOpen(next.rightPanelOpen);
  }
  notify();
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
    };
  });
}

function createLiveStreamFromSnapshot(
  snapshot: LiveTurnSnapshot,
  now: number,
  existing?: LiveStreamState,
): LiveStreamState {
  const sameStage = existing !== undefined && existing.activeStage === snapshot.active_stage;
  return {
    activeStage: snapshot.active_stage,
    stageStartedAtMs: sameStage
      ? existing.stageStartedAtMs
      : Math.max(0, now - snapshot.stage_elapsed_ms),
    totalStartedAtMs: existing
      ? existing.totalStartedAtMs
      : Math.max(0, now - snapshot.total_elapsed_ms),
    completedStages: snapshot.completed_stages,
    targetThinking: snapshot.thinking,
    displayedThinking: snapshot.thinking,
    targetContent: snapshot.content,
    displayedContent: snapshot.content,
    blocks: convertSnapshotBlocks(snapshot.blocks),
    isFinishing: false,
  };
}

function appendLiveTextBlock(
  blocks: LiveTurnBlock[],
  kind: 'thinking' | 'content',
  delta: string,
): LiveTurnBlock[] {
  const last = blocks[blocks.length - 1];
  if (last && last.type === kind) {
    const next = blocks.slice();
    next[next.length - 1] = {
      ...last,
      targetContent: last.targetContent + delta,
    };
    return next;
  }
  return [
    ...blocks,
    {
      type: kind,
      targetContent: delta,
      displayedContent: '',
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
    if (block.type !== 'tool_call' && block.displayedContent.length < block.targetContent.length) {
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

function applyCompletedStream(
  prev: HarnessState,
  chatId: string,
  message: Message | null,
): HarnessState {
  const nextLive = { ...prev.liveStreamsByChat };
  delete nextLive[chatId];

  const canAppendMessage =
    prev.messagesByChat[chatId] !== undefined ||
    prev.activeChatId === chatId ||
    isSubagentViewed(prev, chatId);
  const nextMessagesByChat =
    message && canAppendMessage
      ? {
          ...prev.messagesByChat,
          [chatId]: appendUniqueMessage(prev.messagesByChat[chatId], message),
        }
      : prev.messagesByChat;

  const hasQueuedNextTurn =
    hasStreamControllers(chatId) && (prev.queuedSteersByChat[chatId]?.length ?? 0) > 0;
  const nextStatus: 'idle' | 'generating' = hasQueuedNextTurn ? 'generating' : 'idle';

  const currentChat = prev.chats.find((c) => c.id === chatId);
  const nextChats = currentChat
    ? moveChatToTop(prev.chats, chatId, {
        status: nextStatus,
        updated_at: message?.created_at ?? currentChat.updated_at ?? new Date().toISOString(),
      })
    : prev.chats;

  const nextSubagents = updateSubagentStatusInMap(prev.subagentsByRoot, chatId, nextStatus);

  return {
    ...prev,
    chats: nextChats,
    subagentsByRoot: nextSubagents,
    messagesByChat: nextMessagesByChat,
    liveStreamsByChat: nextLive,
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
    if (block.type === 'tool_call') continue;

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

  let needsMoreFrames = false;

  setState((prev) => {
    let nextState = prev;
    let liveMap = prev.liveStreamsByChat;
    let liveMapCloned = false;

    for (const [chatId, stream] of Object.entries(prev.liveStreamsByChat)) {
      const pending = pendingDoneByChat.get(chatId);
      const remThinking = stream.targetThinking.length - stream.displayedThinking.length;
      const remContent = stream.targetContent.length - stream.displayedContent.length;

      const forceSnap =
        stream.isFinishing && pending !== undefined && (pending.stopped || now >= pending.snapAtMs);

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

      if (!caughtUp || stream.isFinishing) {
        needsMoreFrames = true;
      }
    }

    if (!liveMapCloned && nextState === prev) {
      return prev;
    }

    return nextState === prev ? { ...prev, liveStreamsByChat: liveMap } : nextState;
  });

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
  if (!chatId || !nextTitle || deletedChatIds.has(chatId)) return;
  setState((prev) => {
    let changed = false;
    const nextChats = prev.chats.map((c) => {
      if (c.id !== chatId) return c;
      if (onlyIfEmpty && c.title.trim()) return c;
      if (c.title === nextTitle) return c;
      changed = true;
      return { ...c, title: nextTitle };
    });
    return changed ? { ...prev, chats: nextChats } : prev;
  });
}

function handleSupersededRunEvent(
  chatId: string,
  serverRunId: string,
  event: string,
  data: unknown,
): void {
  if (event === 'user_saved') {
    if (!isRecord(data)) return;
    const userMsg = (
      'id' in data ? data : (data.message as Message | undefined)
    ) as Message | undefined;
    if (!userMsg || typeof userMsg.id !== 'string') return;
    setState((prev) => {
      if (
        prev.messagesByChat[chatId] === undefined &&
        prev.activeChatId !== chatId &&
        !isSubagentViewed(prev, chatId)
      ) {
        return prev;
      }
      return {
        ...prev,
        messagesByChat: {
          ...prev.messagesByChat,
          [chatId]: appendUniqueMessage(prev.messagesByChat[chatId], userMsg),
        },
      };
    });
    return;
  }

  if (event === 'done') {
    markRunCompleted(serverRunId);
    supersededRunIds.delete(serverRunId);
    const payload = (isRecord(data) ? data : {}) as Partial<SseDonePayload>;
    if (payload.title_pending) {
      void awaitPendingTitle(chatId);
    }
    const message = payload.message ?? null;
    if (!message) return;
    setState((prev) => {
      if (
        prev.messagesByChat[chatId] === undefined &&
        prev.activeChatId !== chatId &&
        !isSubagentViewed(prev, chatId)
      ) {
        return prev;
      }
      return {
        ...prev,
        messagesByChat: {
          ...prev.messagesByChat,
          [chatId]: appendUniqueMessage(prev.messagesByChat[chatId], message),
        },
      };
    });
    return;
  }

  if (event === 'error') {
    markRunCompleted(serverRunId);
    supersededRunIds.delete(serverRunId);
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
      const shouldResetLive = eventName !== 'done' && eventName !== 'error';
      if (pendingDone?.message || shouldResetLive) {
        const now = performance.now();
        setState((prev) => {
          const canAppend =
            prev.messagesByChat[chatId] !== undefined ||
            prev.activeChatId === chatId ||
            isSubagentViewed(prev, chatId);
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
            messagesByChat: nextMessages,
            liveStreamsByChat: nextLive,
          };
        });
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

function applyFetchedChatDetail(
  chatId: string,
  detail: ChatDetailResponse,
  options: {
    requireExistingChat?: boolean;
    updateActiveProject?: boolean;
    clearLoadingReqSeq?: number;
    clearSubagentLoadingSeq?: number;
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
    const isAheadOrMissing =
      prevServerRunId !== lt.run_id ||
      prevLastSeq < lt.last_seq ||
      !state.liveStreamsByChat[chatId];
    if (isAheadOrMissing) {
      const sharingPendingDirectRun =
        prevServerRunId === undefined && pendingIdleDirectRunIds.has(chatId);
      pendingIdleDirectRunIds.delete(chatId);
      serverRunIds.set(chatId, lt.run_id);
      serverLastSeqs.set(chatId, lt.last_seq);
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

  const isSubagent = Boolean(detail.chat.parent_chat_id);
  const now = performance.now();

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

    const chatExists = isSubagent
      ? Boolean(findChatOrSubagent(prev, chatId))
      : prev.chats.some((c) => c.id === chatId);

    if (options.requireExistingChat && !chatExists) {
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

    const isStreaming = Boolean(nextLive[chatId]);
    const syncedChat: ChatSummary = isStreaming
      ? { ...detail.chat, status: 'generating' }
      : detail.chat;

    const nextChats = isSubagent
      ? prev.chats
      : chatExists
        ? prev.chats.map((c) => (c.id === chatId ? syncedChat : c))
        : [syncedChat, ...prev.chats];

    const nextSubagents = isSubagent
      ? upsertSubagentInMap(prev.subagentsByRoot, syncedChat, isStreaming)
      : prev.subagentsByRoot;

    return {
      ...prev,
      activeProjectId: options.updateActiveProject
        ? (detail.chat.project_id ?? null)
        : prev.activeProjectId,
      chats: nextChats,
      subagentsByRoot: nextSubagents,
      messagesByChat: {
        ...prev.messagesByChat,
        [chatId]: detail.messages,
      },
      liveStreamsByChat: nextLive,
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

async function refreshChatQuietly(chatId: string): Promise<void> {
  if (deletedChatIds.has(chatId)) return;
  try {
    const detail = await api.getChat(chatId);
    applyFetchedChatDetail(chatId, detail, { requireExistingChat: true });
  } catch {
    // Ignore background refresh failures after an error is already surfaced
  }
}

async function reconcileChatAfterStreamDrop(
  chatId: string,
  isCurrentRun: () => boolean,
): Promise<boolean> {
  try {
    const detail = await api.getChat(chatId);
    if (!isCurrentRun() || deletedChatIds.has(chatId)) {
      return true;
    }
    return applyFetchedChatDetail(chatId, detail);
  } catch {
    return false;
  }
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
    case 'user_saved': {
      if (!isRecord(data)) return;
      const userMsg = (
        'id' in data ? data : (data.message as Message | undefined)
      ) as Message | undefined;
      if (!userMsg || typeof userMsg.id !== 'string') return;
      setState((prev) => {
        if (
          prev.messagesByChat[chatId] === undefined &&
          prev.activeChatId !== chatId &&
          !isSubagentViewed(prev, chatId)
        ) {
          return prev;
        }
        return {
          ...prev,
          messagesByChat: {
            ...prev.messagesByChat,
            [chatId]: appendUniqueMessage(prev.messagesByChat[chatId], userMsg),
          },
        };
      });
      return;
    }

    case 'stage': {
      if (!isRecord(data)) return;
      const payload = data as unknown as SseStagePayload;
      setState((prev) => {
        const current = prev.liveStreamsByChat[chatId];
        if (!current) return prev;
        const stageChanged = current.activeStage !== payload.stage;
        return {
          ...prev,
          liveStreamsByChat: {
            ...prev.liveStreamsByChat,
            [chatId]: {
              ...current,
              activeStage: payload.stage,
              stageStartedAtMs: stageChanged ? performance.now() : current.stageStartedAtMs,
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
      setState((prev) => {
        const current = prev.liveStreamsByChat[chatId];
        if (!current) return prev;
        return {
          ...prev,
          liveStreamsByChat: {
            ...prev.liveStreamsByChat,
            [chatId]: {
              ...current,
              targetThinking: current.targetThinking + delta,
              blocks: appendLiveTextBlock(current.blocks, 'thinking', delta),
            },
          },
        };
      });
      ensureAnimationLoop();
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
      setState((prev) => {
        const current = prev.liveStreamsByChat[chatId];
        if (!current) return prev;
        const afterTool =
          current.targetContent.length > 0 &&
          current.blocks[current.blocks.length - 1]?.type === 'tool_call';
        const nextTargetContent = afterTool
          ? `${current.targetContent}\n\n${delta}`
          : current.targetContent + delta;
        return {
          ...prev,
          liveStreamsByChat: {
            ...prev.liveStreamsByChat,
            [chatId]: {
              ...current,
              targetContent: nextTargetContent,
              blocks: appendLiveTextBlock(current.blocks, 'content', delta),
            },
          },
        };
      });
      ensureAnimationLoop();
      return;
    }

    case 'tool_call_start': {
      if (!isRecord(data)) return;
      const payload = data as unknown as SseToolCallStartPayload;
      setState((prev) => {
        const current = prev.liveStreamsByChat[chatId];
        if (!current) return prev;
        return {
          ...prev,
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
      setState((prev) => {
        const current = prev.liveStreamsByChat[chatId];
        if (!current) return prev;
        return {
          ...prev,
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

    case 'done': {
      if (serverRunId) {
        markRunCompleted(serverRunId);
        clearServerRunTracking(chatId, serverRunId);
      }
      const payload = (isRecord(data) ? data : {}) as Partial<SseDonePayload>;
      if (payload.title_pending) {
        void awaitPendingTitle(chatId);
      }
      const message = payload.message ?? null;
      const stopped = Boolean(payload.stopped);
      const stream = state.liveStreamsByChat[chatId];
      const alreadyCaughtUp = !stream || isStreamCaughtUp(stream);

      if (stopped || alreadyCaughtUp) {
        pendingDoneByChat.delete(chatId);
        setState((prev) => applyCompletedStream(prev, chatId, message));
        return;
      }

      pendingDoneByChat.set(chatId, {
        runId,
        message,
        stopped,
        snapAtMs: performance.now() + STREAM_FINISH_WINDOW_MS,
      });
      setState((prev) => {
        const current = prev.liveStreamsByChat[chatId];
        if (!current) {
          pendingDoneByChat.delete(chatId);
          return applyCompletedStream(prev, chatId, message);
        }
        return {
          ...prev,
          liveStreamsByChat: {
            ...prev.liveStreamsByChat,
            [chatId]: {
              ...current,
              isFinishing: true,
            },
          },
        };
      });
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
      pendingDoneByChat.delete(chatId);
      setState((prev) => {
        const nextLive = { ...prev.liveStreamsByChat };
        delete nextLive[chatId];
        return {
          ...prev,
          error: message || 'Generation failed',
          liveStreamsByChat: nextLive,
          chats: prev.chats.map((c) => (c.id === chatId ? { ...c, status: 'idle' } : c)),
          subagentsByRoot: updateSubagentStatusInMap(prev.subagentsByRoot, chatId, 'idle'),
        };
      });
      void refreshChatQuietly(chatId);
      return;
    }

    default:
      return;
  }
}

function handleGlobalTurnEvent(payload: SseScopedTurnEventPayload): void {
  const { chat_id: chatId, run_id: serverRunId, seq, event, data } = payload;
  if (!chatId || !serverRunId || deletedChatIds.has(chatId)) return;

  if (supersededRunIds.has(serverRunId)) {
    handleSupersededRunEvent(chatId, serverRunId, event, data);
    return;
  }

  if (!registerAndCheckServerEvent(chatId, serverRunId, seq, event)) {
    return;
  }

  let runId = streamRunIds.get(chatId);
  if (runId === undefined) {
    runId = nextRunId++;
    streamRunIds.set(chatId, runId);
  }

  if (event !== 'done' && event !== 'error' && !state.liveStreamsByChat[chatId]) {
    const now = performance.now();
    setState((prev) => {
      if (prev.liveStreamsByChat[chatId]) {
        return prev;
      }
      return {
        ...prev,
        chats: prev.chats.map((c) => (c.id === chatId ? { ...c, status: 'generating' } : c)),
        subagentsByRoot: updateSubagentStatusInMap(prev.subagentsByRoot, chatId, 'generating'),
        liveStreamsByChat: {
          ...prev.liveStreamsByChat,
          [chatId]: createInitialLiveStream(now),
        },
      };
    });
  }

  applyChatStreamEvent(chatId, runId, event, data, serverRunId);
}

function handleActiveTurnsSync(payload: SseActiveTurnsSyncPayload): void {
  const isReconnect = hasGlobalSyncOnce;
  hasGlobalSyncOnce = true;

  const activeChatIds = new Set<string>();
  const snapshotsToHydrate = new Map<string, LiveTurnSnapshot>();
  const now = performance.now();

  for (const snap of payload.turns) {
    if (!snap?.chat_id || deletedChatIds.has(snap.chat_id)) continue;
    if (completedRunIds.has(snap.run_id) || supersededRunIds.has(snap.run_id)) continue;

    activeChatIds.add(snap.chat_id);

    const prevServerRunId = serverRunIds.get(snap.chat_id);
    const prevLastSeq = serverLastSeqs.get(snap.chat_id) ?? 0;
    const isAlreadyAhead =
      prevServerRunId === snap.run_id &&
      prevLastSeq > snap.last_seq &&
      Boolean(state.liveStreamsByChat[snap.chat_id]);
    if (isAlreadyAhead) {
      continue;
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

  const chatsToReconcile: string[] = [];

  setState((prev) => {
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

    const nextChats = prev.chats.map((chat) => {
      if (activeChatIds.has(chat.id)) {
        if (chat.status !== 'generating') {
          chatsChanged = true;
          return { ...chat, status: 'generating' as const };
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
          if (sub.status !== 'generating') {
            rowChanged = true;
            return { ...sub, status: 'generating' as const };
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

    if (!chatsChanged && !subsChanged && !liveChanged) {
      return prev;
    }
    return {
      ...prev,
      chats: chatsChanged ? nextChats : prev.chats,
      subagentsByRoot: subsChanged ? nextSubs : prev.subagentsByRoot,
      liveStreamsByChat: liveChanged ? nextLive : prev.liveStreamsByChat,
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

  if (!hasInitialized || isReconnect) {
    void harnessActions.init();
  }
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
        onSubagentUpdated: (subagent) => {
          if (deletedChatIds.has(subagent.id)) return;
          setState((prev) => ({
            ...prev,
            subagentsByRoot: upsertSubagentInMap(
              prev.subagentsByRoot,
              subagent,
              Boolean(prev.liveStreamsByChat[subagent.id]),
            ),
          }));
        },
        onSubagentsRemoved: ({ root_chat_id: rootId, chat_ids: removedIds }) => {
          const removedSet = new Set(removedIds);
          for (const rid of removedIds) {
            deletedChatIds.add(rid);
            abortStreamControllers(rid);
            streamRunIds.delete(rid);
            clearServerRunTracking(rid);
            pendingDoneByChat.delete(rid);
          }

          setState((prev) => {
            const prevSubs = prev.subagentsByRoot[rootId] ?? [];
            const nextSubsForRoot = prevSubs.filter((s) => !removedSet.has(s.id));
            const prevEdges = prev.agentMessagesByRoot[rootId] ?? [];
            const nextEdgesForRoot = prevEdges.filter(
              (e) => !removedSet.has(e.sender_chat_id) && !removedSet.has(e.recipient_chat_id),
            );

            const nextMessages = { ...prev.messagesByChat };
            const nextQueued = { ...prev.queuedSteersByChat };
            const nextLive = { ...prev.liveStreamsByChat };
            const nextDrafts = { ...prev.composerDraftByChat };
            const nextDraftImages = { ...prev.composerImagesByChat };
            for (const rid of removedIds) {
              delete nextMessages[rid];
              delete nextQueued[rid];
              delete nextLive[rid];
              delete nextDrafts[rid];
              delete nextDraftImages[rid];
            }

            const currentSubView = prev.activeSubagentIdByRoot[rootId] ?? null;
            const nextActiveSubByRoot =
              currentSubView && removedSet.has(currentSubView)
                ? { ...prev.activeSubagentIdByRoot, [rootId]: null }
                : prev.activeSubagentIdByRoot;

            return {
              ...prev,
              subagentsByRoot: { ...prev.subagentsByRoot, [rootId]: nextSubsForRoot },
              agentMessagesByRoot: { ...prev.agentMessagesByRoot, [rootId]: nextEdgesForRoot },
              activeSubagentIdByRoot: nextActiveSubByRoot,
              messagesByChat: nextMessages,
              queuedSteersByChat: nextQueued,
              liveStreamsByChat: nextLive,
              composerDraftByChat: nextDrafts,
              composerImagesByChat: nextDraftImages,
            };
          });
        },
        onSubagentMessagesRewound: ({ root_chat_id: rootId, chat_id: subId, from_seq: fromSeq }) => {
          setState((prev) => {
            const existingMsgs = prev.messagesByChat[subId];
            if (!existingMsgs) return prev;
            return {
              ...prev,
              messagesByChat: {
                ...prev.messagesByChat,
                [subId]: existingMsgs.filter((m) => m.seq < fromSeq),
              },
            };
          });
          void harnessActions.loadChatSubagents(rootId);
        },
        onAgentMessageSent: (edge) => {
          if (!edge.root_chat_id) return;
          setState((prev) => ({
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
        onActiveTurnsSync: (payload) => {
          handleActiveTurnsSync(payload);
        },
        onTurnEvent: (payload) => {
          handleGlobalTurnEvent(payload);
        },
        onWakeupTurnEvent: (payload) => {
          handleGlobalTurnEvent(payload);
        },
      },
      controller.signal,
    )
    .catch(() => {
      if (globalEventsController === controller) {
        globalEventsController = null;
      }
    });
}

export const harnessActions = {
  async init(): Promise<void> {
    if (activeInitPromise) {
      return activeInitPromise;
    }

    const run = (async () => {
      startGlobalEventSubscription();
      const showInitialLoader = !hasInitialized && state.chats.length === 0;
      setState((prev) => ({
        ...prev,
        loadingChats: showInitialLoader ? true : prev.loadingChats,
        error: null,
      }));
      try {
        const [providers, projects, chats, terminals] = await Promise.all([
          api.listProviders(),
          api.listProjects(),
          api.listChats(),
          api.listTerminals(),
        ]);
        hasInitialized = true;
        let chatToOpen: string | null = null;
        let refreshExistingActive = false;
        const storedChatId = readPersistedActiveChatId();

        setState((prev) => {
          const visibleChats = chats.filter((c) => !deletedChatIds.has(c.id));
          const mergedChats = [
            ...prev.chats.filter(
              (existing) =>
                !deletedChatIds.has(existing.id) &&
                !visibleChats.some((c) => c.id === existing.id),
            ),
            ...visibleChats,
          ].map((chat) =>
            prev.liveStreamsByChat[chat.id] && chat.status !== 'generating'
              ? { ...chat, status: 'generating' as const }
              : chat,
          );

          const candidateActive = prev.activeChatId ?? storedChatId;
          const preservedActive =
            candidateActive &&
            !deletedChatIds.has(candidateActive) &&
            mergedChats.some((c) => c.id === candidateActive)
              ? candidateActive
              : null;

          let nextActiveChatId = preservedActive;
          if (nextActiveChatId === null && mergedChats.length > 0) {
            nextActiveChatId = mergedChats[0].id;
          }

          if (nextActiveChatId !== null) {
            chatToOpen = nextActiveChatId;
            refreshExistingActive = prev.messagesByChat[nextActiveChatId] !== undefined;
          }

          return {
            ...prev,
            providers,
            projects,
            chats: mergedChats,
            activeChatId: nextActiveChatId,
            terminals,
            loadingChats: false,
            error: null,
          };
        });

        if (chatToOpen !== null) {
          if (refreshExistingActive) {
            await Promise.all([
              refreshChatQuietly(chatToOpen),
              harnessActions.loadChatSubagents(chatToOpen),
            ]);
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
    });
    return activeInitPromise;
  },

  async loadChatSubagents(rootChatId: string): Promise<void> {
    if (!rootChatId || deletedChatIds.has(rootChatId)) return;
    try {
      const swarm = await api.getChatSubagents(rootChatId);
      if (deletedChatIds.has(rootChatId)) return;
      setState((prev) => {
        const syncedSubs = swarm.subagents.map((sub) =>
          prev.liveStreamsByChat[sub.id] && sub.status !== 'generating'
            ? { ...sub, status: 'generating' as const }
            : sub,
        );
        return {
          ...prev,
          subagentsByRoot: {
            ...prev.subagentsByRoot,
            [swarm.root_chat_id]: syncedSubs,
          },
          agentMessagesByRoot: {
            ...prev.agentMessagesByRoot,
            [swarm.root_chat_id]: swarm.messages,
          },
        };
      });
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

  setRightPanelExpanded(expanded: boolean): void {
    setState((prev) =>
      prev.rightPanelExpanded === expanded ? prev : { ...prev, rightPanelExpanded: expanded },
    );
  },

  toggleRightPanelExpanded(): void {
    setState((prev) => ({ ...prev, rightPanelExpanded: !prev.rightPanelExpanded }));
  },

  setRightPanelView(view: RightPanelView): void {
    setState((prev) => (prev.rightPanelView === view ? prev : { ...prev, rightPanelView: view }));
  },

  openSubagentsGraph(): void {
    setState((prev) => {
      const rootId = prev.activeChatId;
      const nextSubByRoot = rootId
        ? { ...prev.activeSubagentIdByRoot, [rootId]: null }
        : prev.activeSubagentIdByRoot;
      return {
        ...prev,
        rightPanelOpen: true,
        rightPanelView: 'subagents',
        activeSubagentIdByRoot: nextSubByRoot,
      };
    });
  },

  async openSubagentSideChat(subagentId: string): Promise<void> {
    if (!subagentId || deletedChatIds.has(subagentId)) return;
    const reqSeq = ++subagentSelectReqSeq;
    const rootId = state.activeChatId;

    setState((prev) => ({
      ...prev,
      rightPanelOpen: true,
      rightPanelView: 'subagents',
      activeSubagentIdByRoot: rootId
        ? { ...prev.activeSubagentIdByRoot, [rootId]: subagentId }
        : prev.activeSubagentIdByRoot,
      loadingSubagentMessages: prev.messagesByChat[subagentId] === undefined,
      error: null,
    }));

    try {
      const detail = await api.getChat(subagentId);
      applyFetchedChatDetail(subagentId, detail, {
        clearSubagentLoadingSeq: reqSeq,
      });
    } catch (err) {
      if (deletedChatIds.has(subagentId)) return;
      setState((prev) => ({
        ...prev,
        loadingSubagentMessages:
          reqSeq === subagentSelectReqSeq ? false : prev.loadingSubagentMessages,
        error: toErrorMessage(err),
      }));
    }
  },

  closeSubagentSideChat(): void {
    setState((prev) => {
      const rootId = prev.activeChatId;
      if (!rootId || !prev.activeSubagentIdByRoot[rootId]) return prev;
      return {
        ...prev,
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

  async createNewChat(req?: CreateChatRequest): Promise<ChatSummary | null> {
    if (creatingChat) return null;
    creatingChat = true;
    setState((prev) => ({ ...prev, error: null }));
    try {
      const created = await api.createChat(req);
      deletedChatIds.delete(created.id);
      setState((prev) => ({
        ...prev,
        chats: [created, ...prev.chats.filter((c) => c.id !== created.id)],
        activeChatId: created.id,
        activeProjectId: created.project_id ?? null,
        subagentsByRoot: {
          ...prev.subagentsByRoot,
          [created.id]: [],
        },
        agentMessagesByRoot: {
          ...prev.agentMessagesByRoot,
          [created.id]: [],
        },
        messagesByChat: {
          ...prev.messagesByChat,
          [created.id]: prev.messagesByChat[created.id] ?? [],
        },
        loadingMessages: false,
      }));
      return created;
    } catch (err) {
      setState((prev) => ({ ...prev, error: toErrorMessage(err) }));
      return null;
    } finally {
      creatingChat = false;
    }
  },

  async selectChat(id: string): Promise<void> {
    if (deletedChatIds.has(id)) return;
    const reqSeq = ++selectRequestSeq;
    setState((prev) => ({
      ...prev,
      activeChatId: id,
      loadingMessages: prev.messagesByChat[id] === undefined,
      error: null,
    }));

    void harnessActions.loadChatSubagents(id);

    try {
      const detail = await api.getChat(id);
      applyFetchedChatDetail(id, detail, {
        updateActiveProject: true,
        clearLoadingReqSeq: reqSeq,
      });
      const openSubId = state.activeSubagentIdByRoot[id];
      if (openSubId && state.messagesByChat[openSubId] === undefined) {
        void harnessActions.openSubagentSideChat(openSubId);
      }
    } catch (err) {
      if (deletedChatIds.has(id)) return;
      setState((prev) => ({
        ...prev,
        loadingMessages: reqSeq === selectRequestSeq ? false : prev.loadingMessages,
        error: toErrorMessage(err),
      }));
    }
  },

  async deleteChat(id: string): Promise<void> {
    const childSubIds = (state.subagentsByRoot[id] ?? []).map((s) => s.id);
    const allRemoved = [id, ...childSubIds];
    for (const rid of allRemoved) {
      deletedChatIds.add(rid);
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
        const nextQueued = { ...prev.queuedSteersByChat };
        const nextLive = { ...prev.liveStreamsByChat };
        const nextDrafts = { ...prev.composerDraftByChat };
        const nextDraftImages = { ...prev.composerImagesByChat };
        for (const rid of allRemoved) {
          delete nextMessages[rid];
          delete nextQueued[rid];
          delete nextLive[rid];
          delete nextDrafts[rid];
          delete nextDraftImages[rid];
        }
        const nextSubsByRoot = { ...prev.subagentsByRoot };
        delete nextSubsByRoot[id];
        const nextAgentMsgs = { ...prev.agentMessagesByRoot };
        delete nextAgentMsgs[id];
        const nextActiveSub = { ...prev.activeSubagentIdByRoot };
        delete nextActiveSub[id];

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
          agentMessagesByRoot: nextAgentMsgs,
          activeSubagentIdByRoot: nextActiveSub,
          messagesByChat: nextMessages,
          queuedSteersByChat: nextQueued,
          liveStreamsByChat: nextLive,
          composerDraftByChat: nextDrafts,
          composerImagesByChat: nextDraftImages,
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
    const isSubagent = Boolean(previousChat.parent_chat_id);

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
    });

    setState((prev) => ({
      ...prev,
      chats: isSubagent
        ? prev.chats
        : prev.chats.map((c) => (c.id === chatId ? applyPatch(c) : c)),
      subagentsByRoot: isSubagent
        ? upsertSubagentInMap(
            prev.subagentsByRoot,
            applyPatch(previousChat),
            Boolean(prev.liveStreamsByChat[chatId]),
          )
        : prev.subagentsByRoot,
    }));

    try {
      const apiPatch: {
        title?: string;
        project_id?: string | null;
        provider_id?: string;
        model?: string;
        reasoning?: ReasoningLevel;
      } = {};
      if (patch.title !== undefined) apiPatch.title = patch.title;
      if (patch.project_id !== undefined) apiPatch.project_id = patch.project_id;
      if (patch.provider_id !== undefined) {
        apiPatch.provider_id = patch.provider_id ?? '';
      }
      if (patch.model !== undefined) apiPatch.model = patch.model;
      if (patch.reasoning !== undefined) apiPatch.reasoning = patch.reasoning;

      const updated = await api.updateChat(chatId, apiPatch);
      setState((prev) => {
        const isStreaming = Boolean(prev.liveStreamsByChat[chatId]);
        const synced = isStreaming ? { ...updated, status: 'generating' as const } : updated;
        return {
          ...prev,
          chats: isSubagent
            ? prev.chats
            : prev.chats.map((c) => (c.id === chatId ? synced : c)),
          subagentsByRoot: isSubagent
            ? upsertSubagentInMap(prev.subagentsByRoot, synced, isStreaming)
            : prev.subagentsByRoot,
        };
      });
    } catch (err) {
      setState((prev) => ({
        ...prev,
        chats: isSubagent
          ? prev.chats
          : prev.chats.map((c) => (c.id === chatId ? previousChat : c)),
        subagentsByRoot: isSubagent
          ? upsertSubagentInMap(
              prev.subagentsByRoot,
              previousChat,
              Boolean(prev.liveStreamsByChat[chatId]),
            )
          : prev.subagentsByRoot,
        error: toErrorMessage(err),
      }));
    }
  },

  async sendMessage(
    chatId: string | null,
    segments: ComposerSegment[],
    images: ComposerImage[] = [],
    initialConfig?: CreateChatRequest,
  ): Promise<void> {
    const normalizedSegments = normalizeComposerSegments(segments);
    const hasTextOrQuote = hasSendableDraftContent(normalizedSegments);
    if (!hasTextOrQuote && images.length === 0) return;

    const wireSegments = toWireSegments(normalizedSegments);
    const trimmed =
      wireSegments.length > 0 ? '' : segmentsToPlainText(normalizedSegments).trim();

    let resolvedChatId = chatId ?? state.activeChatId;
    if (!resolvedChatId) {
      const created = await harnessActions.createNewChat(initialConfig);
      if (!created) return;
      resolvedChatId = created.id;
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

    const now = performance.now();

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
        error: null,
        chats: prev.chats.map((c) =>
          c.id === resolvedChatId ? { ...c, status: 'generating' } : c,
        ),
        subagentsByRoot: updateSubagentStatusInMap(
          prev.subagentsByRoot,
          resolvedChatId,
          'generating',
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
    let userSavedReceived = false;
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
          onUserSaved: (message, meta) => {
            userSavedReceived = true;
            removeQueuedSteer();
            applyDirectEvent('user_saved', message, meta);
          },
          onStage: (payload, meta) => applyDirectEvent('stage', payload, meta),
          onThinking: (delta, meta) => applyDirectEvent('thinking', delta, meta),
          onContent: (delta, meta) => applyDirectEvent('content', delta, meta),
          onToolCallStart: (payload: SseToolCallStartPayload, meta) =>
            applyDirectEvent('tool_call_start', payload, meta),
          onToolCallResult: (payload: SseToolCallResultPayload, meta) =>
            applyDirectEvent('tool_call_result', payload, meta),
          onTitleUpdated: (payload: SseTitleUpdatedPayload, meta) =>
            applyDirectEvent('title_updated', payload, meta),
          onDone: (payload: SseDonePayload, meta) => applyDirectEvent('done', payload, meta),
          onError: (payload: SseErrorPayload, meta) => applyDirectEvent('error', payload, meta),
        },
        controller.signal,
      );

      if (
        isCurrentRun() &&
        state.liveStreamsByChat[resolvedChatId] &&
        !pendingDoneByChat.has(resolvedChatId)
      ) {
        const stillRunning = await reconcileChatAfterStreamDrop(resolvedChatId, isCurrentRun);
        if (
          !stillRunning &&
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
            };
          });
        }
      }
    } catch (err) {
      removeQueuedSteer();
      if (isAbortError(err)) {
        return;
      }
      if (wasAlreadyGenerating && !userSavedReceived && activeLocalRunId === null) {
        void refreshChatQuietly(resolvedChatId);
        return;
      }
      if (!isCurrentRun()) {
        return;
      }

      const serverAccepted =
        userSavedReceived ||
        directServerRunId !== undefined ||
        serverRunIds.has(resolvedChatId);
      if (serverAccepted) {
        const stillRunning = await reconcileChatAfterStreamDrop(resolvedChatId, isCurrentRun);
        if (stillRunning || !isCurrentRun() || !state.liveStreamsByChat[resolvedChatId]) {
          return;
        }
      }

      pendingDoneByChat.delete(resolvedChatId);
      setState((prev) => {
        const nextLive = { ...prev.liveStreamsByChat };
        delete nextLive[resolvedChatId];
        const canRestoreDraft =
          !userSavedReceived &&
          (prev.composerDraftByChat[resolvedChatId]?.length ?? 0) === 0 &&
          (prev.composerImagesByChat[resolvedChatId]?.length ?? 0) === 0;
        const nextDrafts = canRestoreDraft
          ? { ...prev.composerDraftByChat, [resolvedChatId]: segments }
          : prev.composerDraftByChat;
        const nextDraftImages =
          canRestoreDraft && images.length > 0
            ? { ...prev.composerImagesByChat, [resolvedChatId]: images }
            : prev.composerImagesByChat;
        return {
          ...prev,
          error: toErrorMessage(err),
          liveStreamsByChat: nextLive,
          composerDraftByChat: nextDrafts,
          composerImagesByChat: nextDraftImages,
          chats: prev.chats.map((c) =>
            c.id === resolvedChatId ? { ...c, status: 'idle' } : c,
          ),
          subagentsByRoot: updateSubagentStatusInMap(
            prev.subagentsByRoot,
            resolvedChatId,
            'idle',
          ),
        };
      });
      void refreshChatQuietly(resolvedChatId);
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
    setState((prev) => {
      if (!prev.queuedSteersByChat[chatId]) return prev;
      const nextQueued = { ...prev.queuedSteersByChat };
      delete nextQueued[chatId];
      return { ...prev, queuedSteersByChat: nextQueued };
    });
    try {
      await api.stopChat(chatId);
      await refreshChatQuietly(chatId);
      const target = findChatOrSubagent(state, chatId);
      const rootId = target?.root_chat_id ?? chatId;
      void harnessActions.loadChatSubagents(rootId);
    } catch (err) {
      setState((prev) => ({ ...prev, error: toErrorMessage(err) }));
    }
  },

  async rewindToMessage(chatId: string, messageSeq: number): Promise<boolean> {
    setState((prev) => ({ ...prev, error: null }));
    try {
      const res = await api.rewindChat(chatId, messageSeq);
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

      setState((prev) => {
        const nextDraftImages = { ...prev.composerImagesByChat };
        if (restoredImages.length > 0) {
          nextDraftImages[chatId] = restoredImages;
        } else {
          delete nextDraftImages[chatId];
        }
        return {
          ...prev,
          chats:
            res.messages.length === 0
              ? prev.chats.map((c) => (c.id === chatId ? { ...c, title: '' } : c))
              : prev.chats,
          messagesByChat: {
            ...prev.messagesByChat,
            [chatId]: res.messages,
          },
          composerDraftByChat: {
            ...prev.composerDraftByChat,
            [chatId]: restoredSegments,
          },
          composerImagesByChat: nextDraftImages,
        };
      });

      void harnessActions.loadChatSubagents(chatId);
      return state.activeChatId === chatId;
    } catch (err) {
      setState((prev) => ({ ...prev, error: toErrorMessage(err) }));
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

  setSettingsOpen(open: boolean): void {
    setState((prev) => (prev.settingsOpen === open ? prev : { ...prev, settingsOpen: open }));
  },

  setError(error: string | null): void {
    setState((prev) => (prev.error === error ? prev : { ...prev, error }));
  },

  clearError(): void {
    setState((prev) => (prev.error === null ? prev : { ...prev, error: null }));
  },
};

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
  pendingDoneByChat: Array<[string, PendingDoneInfo]>;
  deletedChatIds: string[];
}

const hmr = import.meta.hot;
if (hmr) {
  const hotData = hmr.data as Partial<StoreHmrData> | undefined;
  if (hotData?.state) {
    const normalizedDrafts: Record<string, ComposerSegment[]> = {};
    for (const [key, entry] of Object.entries(hotData.state.composerDraftByChat ?? {})) {
      const val: unknown = entry;
      if (Array.isArray(val)) {
        normalizedDrafts[key] = normalizeComposerSegments(val as ComposerSegment[]);
      } else if (typeof val === 'string' && val.length > 0) {
        normalizedDrafts[key] = [{ type: 'text', text: val }];
      }
    }
    state = {
      ...state,
      ...hotData.state,
      composerDraftByChat: normalizedDrafts,
    };
    nextRunId = hotData.nextRunId ?? 1;
    hasInitialized = Boolean(hotData.hasInitialized);
    for (const [k, v] of hotData.streamRunIds ?? []) streamRunIds.set(k, v);
    for (const [k, v] of hotData.serverRunIds ?? []) serverRunIds.set(k, v);
    for (const [k, v] of hotData.serverLastSeqs ?? []) serverLastSeqs.set(k, v);
    for (const id of hotData.completedRunIds ?? []) completedRunIds.add(id);
    for (const [k, v] of hotData.pendingDoneByChat ?? []) pendingDoneByChat.set(k, v);
    for (const id of hotData.deletedChatIds ?? []) deletedChatIds.add(id);

    startGlobalEventSubscription();
    if (Object.keys(state.liveStreamsByChat).length > 0) {
      ensureAnimationLoop();
    }
    if (!hasInitialized) {
      void harnessActions.init();
    }
  }

  hmr.dispose((data) => {
    isHmrDisposed = true;
    const target = data as Partial<StoreHmrData>;
    target.state = state;
    target.nextRunId = nextRunId;
    target.hasInitialized = hasInitialized;
    target.streamRunIds = Array.from(streamRunIds.entries());
    target.serverRunIds = Array.from(serverRunIds.entries());
    target.serverLastSeqs = Array.from(serverLastSeqs.entries());
    target.completedRunIds = Array.from(completedRunIds.values());
    target.pendingDoneByChat = Array.from(pendingDoneByChat.entries());
    target.deletedChatIds = Array.from(deletedChatIds.values());

    if (globalEventsController) {
      globalEventsController.abort();
      globalEventsController = null;
    }
    for (const set of streamControllers.values()) {
      for (const controller of set) {
        controller.abort();
      }
    }
    streamControllers.clear();
    pendingIdleDirectRunIds.clear();

    if (rafId !== null) {
      cancelAnimationFrame(rafId);
      rafId = null;
    }
    listeners.clear();
  });
}
