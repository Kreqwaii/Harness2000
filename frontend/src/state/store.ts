import { useSyncExternalStore } from 'react';
import { api } from '../api/client';
import type {
  ChatSummary,
  ComposerImage,
  CreateChatRequest,
  LiveStreamState,
  LiveTurnBlock,
  Message,
  Project,
  Provider,
  ReasoningLevel,
  SseDonePayload,
  SseErrorPayload,
  SseStagePayload,
  SseTitleUpdatedPayload,
  SseToolCallResultPayload,
  SseToolCallStartPayload,
  SseWakeupTurnEventPayload,
  TerminalSummary,
} from '../types';

export interface HarnessState {
  providers: Provider[];
  projects: Project[];
  activeProjectId: string | null;
  chats: ChatSummary[];
  activeChatId: string | null;
  messagesByChat: Record<string, Message[]>;
  liveStreamsByChat: Record<string, LiveStreamState>;
  composerDraftByChat: Record<string, string>;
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

let state: HarnessState = {
  providers: [],
  projects: [],
  activeProjectId: null,
  chats: [],
  activeChatId: null,
  messagesByChat: {},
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
const streamControllers = new Map<string, AbortController>();
const streamRunIds = new Map<string, number>();
const wakeupRunIds = new Map<string, string>();
const pendingDoneByChat = new Map<string, PendingDoneInfo>();
const deletedChatIds = new Set<string>();
const pendingTitleWaiters = new Set<string>();

let nextRunId = 1;
let selectRequestSeq = 0;
let creatingChat = false;
let rafId: number | null = null;
let globalEventsController: AbortController | null = null;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null;
}

function notify(): void {
  for (const listener of listeners) {
    listener();
  }
}

function setState(updater: (prev: HarnessState) => HarnessState): void {
  const next = updater(state);
  if (next === state) return;
  state = next;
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
    // Avoid splitting a UTF-16 surrogate pair mid-frame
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
  return [...list, msg];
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

  const nextMessagesByChat = message
    ? {
        ...prev.messagesByChat,
        [chatId]: appendUniqueMessage(prev.messagesByChat[chatId], message),
      }
    : prev.messagesByChat;

  const currentChat = prev.chats.find((c) => c.id === chatId);
  const nextUpdatedAt = message?.created_at ?? currentChat?.updated_at ?? new Date().toISOString();
  const nextChats = moveChatToTop(prev.chats, chatId, {
    status: 'idle',
    updated_at: nextUpdatedAt,
  });

  return {
    ...prev,
    chats: nextChats,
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

async function awaitPendingTitle(chatId: string): Promise<void> {
  if (deletedChatIds.has(chatId) || pendingTitleWaiters.has(chatId)) return;
  pendingTitleWaiters.add(chatId);
  try {
    const res = await api.waitChatTitle(chatId);
    if (deletedChatIds.has(chatId)) return;
    const nextTitle = res.title?.trim();
    if (!nextTitle) return;
    setState((prev) => ({
      ...prev,
      chats: prev.chats.map((c) =>
        c.id === chatId && !c.title.trim() ? { ...c, title: nextTitle } : c,
      ),
    }));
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
    if (deletedChatIds.has(chatId)) return;
    setState((prev) => {
      if (deletedChatIds.has(chatId) || !prev.chats.some((c) => c.id === chatId)) {
        return prev;
      }
      const isStreaming = Boolean(prev.liveStreamsByChat[chatId]);
      const syncedChat: ChatSummary = isStreaming
        ? { ...detail.chat, status: 'generating' }
        : detail.chat;
      return {
        ...prev,
        chats: prev.chats.map((c) => (c.id === chatId ? syncedChat : c)),
        messagesByChat: {
          ...prev.messagesByChat,
          [chatId]: detail.messages,
        },
      };
    });
  } catch {
    // Ignore background refresh failures after an error is already surfaced
  }
}

function applyChatStreamEvent(
  chatId: string,
  runId: number,
  event: string,
  data: unknown,
): void {
  if (streamRunIds.get(chatId) !== runId) return;

  switch (event) {
    case 'user_saved': {
      if (!isRecord(data)) return;
      const userMsg = (
        'id' in data ? data : (data.message as Message | undefined)
      ) as Message | undefined;
      if (!userMsg || typeof userMsg.id !== 'string') return;
      setState((prev) => ({
        ...prev,
        messagesByChat: {
          ...prev.messagesByChat,
          [chatId]: appendUniqueMessage(prev.messagesByChat[chatId], userMsg),
        },
      }));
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
      if (!title) return;
      setState((prev) => ({
        ...prev,
        chats: prev.chats.map((c) => (c.id === targetId ? { ...c, title } : c)),
      }));
      return;
    }

    case 'done': {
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
        };
      });
      void refreshChatQuietly(chatId);
      return;
    }

    default:
      return;
  }
}

function handleWakeupTurnEvent(payload: SseWakeupTurnEventPayload): void {
  const { chat_id: chatId, run_id: wakeupRunId, event, data } = payload;
  if (!chatId || deletedChatIds.has(chatId)) return;

  const isNewWakeupRun = wakeupRunIds.get(chatId) !== wakeupRunId;
  let runId = streamRunIds.get(chatId);

  if (isNewWakeupRun) {
    wakeupRunIds.set(chatId, wakeupRunId);
    runId = nextRunId++;
    streamRunIds.set(chatId, runId);
    pendingDoneByChat.delete(chatId);
  }

  if (runId === undefined) {
    runId = nextRunId++;
    streamRunIds.set(chatId, runId);
  }

  const shouldInitLiveStream =
    (event === 'user_saved' || event === 'stage' || !state.liveStreamsByChat[chatId]) &&
    event !== 'done' &&
    event !== 'error';

  if (shouldInitLiveStream && (isNewWakeupRun || !state.liveStreamsByChat[chatId])) {
    const now = performance.now();
    setState((prev) => {
      if (prev.liveStreamsByChat[chatId] && !isNewWakeupRun) {
        return prev;
      }
      return {
        ...prev,
        chats: prev.chats.map((c) => (c.id === chatId ? { ...c, status: 'generating' } : c)),
        liveStreamsByChat: {
          ...prev.liveStreamsByChat,
          [chatId]: createInitialLiveStream(now),
        },
      };
    });
  }

  applyChatStreamEvent(chatId, runId, event, data);
}

function startGlobalEventSubscription(): void {
  if (globalEventsController) return;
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
        onWakeupTurnEvent: (payload) => {
          handleWakeupTurnEvent(payload);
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
    startGlobalEventSubscription();
    setState((prev) => ({ ...prev, loadingChats: true, error: null }));
    try {
      const [providers, projects, chats, terminals] = await Promise.all([
        api.listProviders(),
        api.listProjects(),
        api.listChats(),
        api.listTerminals(),
      ]);
      let chatToOpen: string | null = null;
      setState((prev) => {
        const visibleChats = chats.filter((c) => !deletedChatIds.has(c.id));
        const mergedChats = [
          ...prev.chats.filter(
            (existing) =>
              !deletedChatIds.has(existing.id) &&
              !visibleChats.some((c) => c.id === existing.id),
          ),
          ...visibleChats,
        ];
        if (prev.activeChatId === null && mergedChats.length > 0) {
          chatToOpen = mergedChats[0].id;
        }
        return {
          ...prev,
          providers,
          projects,
          chats: mergedChats,
          terminals,
          loadingChats: false,
        };
      });
      if (chatToOpen !== null) {
        await harnessActions.selectChat(chatToOpen);
      }
    } catch (err) {
      setState((prev) => ({
        ...prev,
        loadingChats: false,
        error: toErrorMessage(err),
      }));
    }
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
      loadingMessages: true,
      error: null,
    }));

    try {
      const detail = await api.getChat(id);
      if (deletedChatIds.has(id)) {
        setState((prev) => ({
          ...prev,
          loadingMessages: reqSeq === selectRequestSeq ? false : prev.loadingMessages,
        }));
        return;
      }
      setState((prev) => {
        if (deletedChatIds.has(id)) {
          return {
            ...prev,
            loadingMessages: reqSeq === selectRequestSeq ? false : prev.loadingMessages,
          };
        }
        const isStreaming = Boolean(prev.liveStreamsByChat[id]);
        const syncedChat: ChatSummary = isStreaming
          ? { ...detail.chat, status: 'generating' }
          : detail.chat;
        const chatExists = prev.chats.some((c) => c.id === id);
        return {
          ...prev,
          activeProjectId: detail.chat.project_id ?? null,
          chats: chatExists
            ? prev.chats.map((c) => (c.id === id ? syncedChat : c))
            : [syncedChat, ...prev.chats],
          messagesByChat: {
            ...prev.messagesByChat,
            [id]: detail.messages,
          },
          loadingMessages: reqSeq === selectRequestSeq ? false : prev.loadingMessages,
        };
      });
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
    deletedChatIds.add(id);
    const controller = streamControllers.get(id);
    if (controller) {
      controller.abort();
      streamControllers.delete(id);
    }
    streamRunIds.delete(id);
    wakeupRunIds.delete(id);
    pendingDoneByChat.delete(id);

    try {
      await api.deleteChat(id);
      let nextChatId: string | null = null;
      let shouldLoadNext = false;

      setState((prev) => {
        const remainingChats = prev.chats.filter((c) => c.id !== id);
        const nextMessages = { ...prev.messagesByChat };
        delete nextMessages[id];
        const nextLive = { ...prev.liveStreamsByChat };
        delete nextLive[id];
        const nextDrafts = { ...prev.composerDraftByChat };
        delete nextDrafts[id];
        const nextDraftImages = { ...prev.composerImagesByChat };
        delete nextDraftImages[id];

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
          messagesByChat: nextMessages,
          liveStreamsByChat: nextLive,
          composerDraftByChat: nextDrafts,
          composerImagesByChat: nextDraftImages,
        };
      });

      if (shouldLoadNext && nextChatId !== null) {
        await harnessActions.selectChat(nextChatId);
      }
    } catch (err) {
      deletedChatIds.delete(id);
      setState((prev) => ({ ...prev, error: toErrorMessage(err) }));
    }
  },

  async updateChatConfig(chatId: string, patch: ChatConfigPatch): Promise<void> {
    const previousChat = state.chats.find((c) => c.id === chatId);
    if (!previousChat) return;

    setState((prev) => ({
      ...prev,
      chats: prev.chats.map((c) => {
        if (c.id !== chatId) return c;
        return {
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
        };
      }),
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
      setState((prev) => ({
        ...prev,
        chats: prev.chats.map((c) => {
          if (c.id !== chatId) return c;
          const isStreaming = Boolean(prev.liveStreamsByChat[chatId]);
          return isStreaming ? { ...updated, status: 'generating' } : updated;
        }),
      }));
    } catch (err) {
      setState((prev) => ({
        ...prev,
        chats: prev.chats.map((c) => (c.id === chatId ? previousChat : c)),
        error: toErrorMessage(err),
      }));
    }
  },

  async sendMessage(
    chatId: string | null,
    content: string,
    images: ComposerImage[] = [],
    initialConfig?: CreateChatRequest,
  ): Promise<void> {
    const trimmed = content.trim();
    if (!trimmed && images.length === 0) return;

    let resolvedChatId = chatId ?? state.activeChatId;
    if (!resolvedChatId) {
      const created = await harnessActions.createNewChat(initialConfig);
      if (!created) return;
      resolvedChatId = created.id;
    }

    if (state.liveStreamsByChat[resolvedChatId]) {
      return;
    }

    const runId = nextRunId++;
    streamRunIds.set(resolvedChatId, runId);
    pendingDoneByChat.delete(resolvedChatId);

    const controller = new AbortController();
    streamControllers.set(resolvedChatId, controller);

    const now = performance.now();
    const targetChat = state.chats.find((c) => c.id === resolvedChatId);

    setState((prev) => {
      const nextDrafts = { ...prev.composerDraftByChat };
      nextDrafts[resolvedChatId] = '';
      const nextDraftImages = { ...prev.composerImagesByChat };
      delete nextDraftImages[resolvedChatId];
      if (chatId === null) {
        delete nextDrafts[''];
        delete nextDraftImages[''];
      }

      return {
        ...prev,
        error: null,
        chats: prev.chats.map((c) =>
          c.id === resolvedChatId ? { ...c, status: 'generating' } : c,
        ),
        composerDraftByChat: nextDrafts,
        composerImagesByChat: nextDraftImages,
        liveStreamsByChat: {
          ...prev.liveStreamsByChat,
          [resolvedChatId]: createInitialLiveStream(now),
        },
      };
    });

    const isCurrentRun = (): boolean => streamRunIds.get(resolvedChatId) === runId;
    let userSavedReceived = false;

    try {
      await api.sendChatStream(
        resolvedChatId,
        {
          content: trimmed,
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
          onUserSaved: (message) => {
            userSavedReceived = true;
            applyChatStreamEvent(resolvedChatId, runId, 'user_saved', message);
          },
          onStage: (payload) => applyChatStreamEvent(resolvedChatId, runId, 'stage', payload),
          onThinking: (delta) => applyChatStreamEvent(resolvedChatId, runId, 'thinking', delta),
          onContent: (delta) => applyChatStreamEvent(resolvedChatId, runId, 'content', delta),
          onToolCallStart: (payload: SseToolCallStartPayload) =>
            applyChatStreamEvent(resolvedChatId, runId, 'tool_call_start', payload),
          onToolCallResult: (payload: SseToolCallResultPayload) =>
            applyChatStreamEvent(resolvedChatId, runId, 'tool_call_result', payload),
          onTitleUpdated: (payload: SseTitleUpdatedPayload) =>
            applyChatStreamEvent(resolvedChatId, runId, 'title_updated', payload),
          onDone: (payload: SseDonePayload) =>
            applyChatStreamEvent(resolvedChatId, runId, 'done', payload),
          onError: (payload: SseErrorPayload) =>
            applyChatStreamEvent(resolvedChatId, runId, 'error', payload),
        },
        controller.signal,
      );

      // Safeguard in case the SSE stream closes without emitting done/error
      if (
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
          };
        });
        void refreshChatQuietly(resolvedChatId);
      }
    } catch (err) {
      if (isAbortError(err) || !isCurrentRun()) {
        return;
      }
      pendingDoneByChat.delete(resolvedChatId);
      setState((prev) => {
        const nextLive = { ...prev.liveStreamsByChat };
        delete nextLive[resolvedChatId];
        const canRestoreDraft =
          !userSavedReceived &&
          (prev.composerDraftByChat[resolvedChatId] ?? '') === '' &&
          (prev.composerImagesByChat[resolvedChatId]?.length ?? 0) === 0;
        const nextDrafts = canRestoreDraft
          ? { ...prev.composerDraftByChat, [resolvedChatId]: content }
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
        };
      });
      void refreshChatQuietly(resolvedChatId);
    } finally {
      if (streamControllers.get(resolvedChatId) === controller) {
        streamControllers.delete(resolvedChatId);
      }
    }
  },

  async stopGeneration(chatId: string): Promise<void> {
    try {
      await api.stopChat(chatId);
      await refreshChatQuietly(chatId);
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
            [chatId]: res.restored_text,
          },
          composerImagesByChat: nextDraftImages,
        };
      });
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

  setComposerDraft(chatId: string, text: string): void {
    setState((prev) => {
      if ((prev.composerDraftByChat[chatId] ?? '') === text) {
        return prev;
      }
      return {
        ...prev,
        composerDraftByChat: {
          ...prev.composerDraftByChat,
          [chatId]: text,
        },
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
