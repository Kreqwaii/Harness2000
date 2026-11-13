import { useSyncExternalStore } from 'react';
import { api } from '../api/client';
import type {
  ChatSummary,
  CreateChatRequest,
  LiveStreamState,
  Message,
  Provider,
  ReasoningLevel,
  StageName,
  StageTiming,
  TurnTimings,
} from '../types';

export interface HarnessState {
  providers: Provider[];
  chats: ChatSummary[];
  activeChatId: string | null;
  messagesByChat: Record<string, Message[]>;
  liveStreamsByChat: Record<string, LiveStreamState>;
  composerDraftByChat: Record<string, string>;
  loadingChats: boolean;
  loadingMessages: boolean;
  settingsOpen: boolean;
  error: string | null;
}

export interface ChatConfigPatch {
  title?: string;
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
  chats: [],
  activeChatId: null,
  messagesByChat: {},
  liveStreamsByChat: {},
  composerDraftByChat: {},
  loadingChats: false,
  loadingMessages: false,
  settingsOpen: false,
  error: null,
};

const listeners = new Set<() => void>();
const streamControllers = new Map<string, AbortController>();
const streamRunIds = new Map<string, number>();
const pendingDoneByChat = new Map<string, PendingDoneInfo>();
const deletedChatIds = new Set<string>();
const pendingTitleWaiters = new Set<string>();

let nextRunId = 1;
let selectRequestSeq = 0;
let creatingChat = false;
let rafId: number | null = null;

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

      const caughtUp =
        nextDisplayedThinking.length >= stream.targetThinking.length &&
        nextDisplayedContent.length >= stream.targetContent.length;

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
        nextDisplayedContent !== stream.displayedContent
      ) {
        if (!liveMapCloned) {
          liveMap = { ...liveMap };
          liveMapCloned = true;
        }
        liveMap[chatId] = {
          ...stream,
          displayedThinking: nextDisplayedThinking,
          displayedContent: nextDisplayedContent,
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

export const harnessActions = {
  async init(): Promise<void> {
    setState((prev) => ({ ...prev, loadingChats: true, error: null }));
    try {
      const [providers, chats] = await Promise.all([api.listProviders(), api.listChats()]);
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
          chats: mergedChats,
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
        provider_id?: string;
        model?: string;
        reasoning?: ReasoningLevel;
      } = {};
      if (patch.title !== undefined) apiPatch.title = patch.title;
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
    initialConfig?: CreateChatRequest,
  ): Promise<void> {
    const trimmed = content.trim();
    if (!trimmed) return;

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
      if (chatId === null) {
        delete nextDrafts[''];
      }

      return {
        ...prev,
        error: null,
        chats: prev.chats.map((c) =>
          c.id === resolvedChatId ? { ...c, status: 'generating' } : c,
        ),
        composerDraftByChat: nextDrafts,
        liveStreamsByChat: {
          ...prev.liveStreamsByChat,
          [resolvedChatId]: {
            activeStage: 'building_prompt',
            stageStartedAtMs: now,
            totalStartedAtMs: now,
            completedStages: [],
            targetThinking: '',
            displayedThinking: '',
            targetContent: '',
            displayedContent: '',
            isFinishing: false,
          },
        },
      };
    });

    const isCurrentRun = (): boolean => streamRunIds.get(resolvedChatId) === runId;

    try {
      await api.sendChatStream(
        resolvedChatId,
        {
          content: trimmed,
          provider_id: targetChat?.provider_id ?? undefined,
          model: targetChat?.model || undefined,
          reasoning: targetChat?.reasoning,
        },
        {
          onUserSaved: (payload: Message | { message: Message }) => {
            if (!isCurrentRun()) return;
            const userMsg = 'id' in payload ? payload : payload.message;
            setState((prev) => ({
              ...prev,
              messagesByChat: {
                ...prev.messagesByChat,
                [resolvedChatId]: appendUniqueMessage(
                  prev.messagesByChat[resolvedChatId],
                  userMsg,
                ),
              },
            }));
          },

          onStage: (payload: { stage: StageName; completed: StageTiming[] }) => {
            if (!isCurrentRun()) return;
            setState((prev) => {
              const current = prev.liveStreamsByChat[resolvedChatId];
              if (!current) return prev;
              const stageChanged = current.activeStage !== payload.stage;
              return {
                ...prev,
                liveStreamsByChat: {
                  ...prev.liveStreamsByChat,
                  [resolvedChatId]: {
                    ...current,
                    activeStage: payload.stage,
                    stageStartedAtMs: stageChanged
                      ? performance.now()
                      : current.stageStartedAtMs,
                    completedStages: payload.completed,
                  },
                },
              };
            });
          },

          onThinking: (payload: string | { delta: string }) => {
            if (!isCurrentRun()) return;
            const delta = typeof payload === 'string' ? payload : payload.delta;
            if (!delta) return;
            setState((prev) => {
              const current = prev.liveStreamsByChat[resolvedChatId];
              if (!current) return prev;
              return {
                ...prev,
                liveStreamsByChat: {
                  ...prev.liveStreamsByChat,
                  [resolvedChatId]: {
                    ...current,
                    targetThinking: current.targetThinking + delta,
                  },
                },
              };
            });
            ensureAnimationLoop();
          },

          onContent: (payload: string | { delta: string }) => {
            if (!isCurrentRun()) return;
            const delta = typeof payload === 'string' ? payload : payload.delta;
            if (!delta) return;
            setState((prev) => {
              const current = prev.liveStreamsByChat[resolvedChatId];
              if (!current) return prev;
              return {
                ...prev,
                liveStreamsByChat: {
                  ...prev.liveStreamsByChat,
                  [resolvedChatId]: {
                    ...current,
                    targetContent: current.targetContent + delta,
                  },
                },
              };
            });
            ensureAnimationLoop();
          },

          onTitleUpdated: (payload: { chat_id?: string; title: string } | string) => {
            if (!isCurrentRun()) return;
            const title = typeof payload === 'string' ? payload : payload.title;
            const targetId =
              typeof payload === 'string' ? resolvedChatId : (payload.chat_id ?? resolvedChatId);
            if (!title) return;
            setState((prev) => ({
              ...prev,
              chats: prev.chats.map((c) => (c.id === targetId ? { ...c, title } : c)),
            }));
          },

          onDone: (payload: {
            message: Message | null;
            timings?: TurnTimings;
            stopped?: boolean;
            title_pending?: boolean;
          }) => {
            if (!isCurrentRun()) return;
            if (payload.title_pending) {
              void awaitPendingTitle(resolvedChatId);
            }
            const stopped = Boolean(payload.stopped);
            const stream = state.liveStreamsByChat[resolvedChatId];
            const alreadyCaughtUp =
              !stream ||
              (stream.displayedThinking.length >= stream.targetThinking.length &&
                stream.displayedContent.length >= stream.targetContent.length);

            if (stopped || alreadyCaughtUp) {
              pendingDoneByChat.delete(resolvedChatId);
              setState((prev) => applyCompletedStream(prev, resolvedChatId, payload.message));
              return;
            }

            pendingDoneByChat.set(resolvedChatId, {
              runId,
              message: payload.message,
              stopped,
              snapAtMs: performance.now() + STREAM_FINISH_WINDOW_MS,
            });
            setState((prev) => {
              const current = prev.liveStreamsByChat[resolvedChatId];
              if (!current) {
                pendingDoneByChat.delete(resolvedChatId);
                return applyCompletedStream(prev, resolvedChatId, payload.message);
              }
              return {
                ...prev,
                liveStreamsByChat: {
                  ...prev.liveStreamsByChat,
                  [resolvedChatId]: {
                    ...current,
                    isFinishing: true,
                  },
                },
              };
            });
            ensureAnimationLoop();
          },

          onError: (payload: string | { message: string }) => {
            if (!isCurrentRun()) return;
            const message = typeof payload === 'string' ? payload : payload.message;
            pendingDoneByChat.delete(resolvedChatId);
            setState((prev) => {
              const nextLive = { ...prev.liveStreamsByChat };
              delete nextLive[resolvedChatId];
              return {
                ...prev,
                error: message || 'Generation failed',
                liveStreamsByChat: nextLive,
                chats: prev.chats.map((c) =>
                  c.id === resolvedChatId ? { ...c, status: 'idle' } : c,
                ),
              };
            });
            void refreshChatQuietly(resolvedChatId);
          },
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
        return {
          ...prev,
          error: toErrorMessage(err),
          liveStreamsByChat: nextLive,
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
      setState((prev) => ({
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
      }));
      return state.activeChatId === chatId;
    } catch (err) {
      setState((prev) => ({ ...prev, error: toErrorMessage(err) }));
      return false;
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

  setSettingsOpen(open: boolean): void {
    setState((prev) => (prev.settingsOpen === open ? prev : { ...prev, settingsOpen: open }));
  },

  clearError(): void {
    setState((prev) => (prev.error === null ? prev : { ...prev, error: null }));
  },
};

export function useHarnessStore(): HarnessState {
  return useSyncExternalStore(subscribe, getSnapshot, getSnapshot);
}
