import { useSyncExternalStore } from 'react';
import { api } from '../api/client';
import { transcribeRemoteWav } from '../api/remote';
import {
  harnessActions,
  subscribeStore,
  type HarnessState,
  type NativeSttSnapshot,
} from './store';
import type { AccessMode, ComposerImage, ComposerSegment, ReasoningLevel } from '../types';
import { BrowserAudioRecorder } from '../utils/audioWav';
import {
  extractBtwCommandSegments,
  extractCompactCommandSegments,
  getSegmentsLogicalLength,
  getTokenKindAfterOffset,
  getTokenKindBeforeOffset,
  hasSendableDraftContent,
  normalizeComposerSegments,
  replaceRangeInSegments,
  segmentsToClipboardText,
  sliceSegments,
} from '../utils/segments';
import { extractNewPrompterImages, resolveEffectivePrompterConfig } from '../utils/prompter';

export const NEW_CHAT_STT_OWNER_KEY = '__new_chat__';

export type VoicePhase = 'idle' | 'recording' | 'transcribing';
export type VoiceSurface = 'main' | 'side';

export interface VoiceSavedRange {
  start: number;
  end: number;
  anchor: number;
  focus: number;
}

export interface VoiceTargetConfig {
  provider_id: string | null;
  model: string;
  reasoning: ReasoningLevel;
  access_mode?: AccessMode;
  project_id: string | null;
}

export interface VoiceTarget {
  draftKey: string;
  sttOwnerKey: string;
  chatId: string | null;
  btwSourceChatId: string | null;
  projectId: string | null;
  surface: VoiceSurface;
  config: VoiceTargetConfig;
  hasValidModel: boolean;
  prompterEnabled?: boolean;
  selection: VoiceSavedRange | null;
}

export interface VoiceErrorState {
  draftKey: string;
  message: string;
  atMs: number;
}

export interface VoiceSessionSnapshot {
  phase: VoicePhase;
  ownerDraftKey: string | null;
  ownerSttKey: string | null;
  ownerProjectId: string | null;
  ownerSurface: VoiceSurface | null;
  startedAtMs: number;
  usingBrowserMic: boolean;
  sendAfter: boolean;
  error: VoiceErrorState | null;
}

export interface ComposerVoiceBridge {
  getTargetIdentity: () => {
    draftKey: string;
    projectId: string | null;
    surface: VoiceSurface;
  };
  getLiveSelection: () => VoiceSavedRange | null;
  onVoiceTextInserted: (
    draftKey: string,
    prevSegments: ComposerSegment[],
    prevSelection: VoiceSavedRange,
    nextSegments: ComposerSegment[],
    caretOffset: number,
  ) => void;
}

const NATIVE_STT_RETRY_ATTEMPTS = 8;
const NATIVE_STT_RETRY_DELAY_MS = 400;
const MIC_ERROR_DISPLAY_MS = 5000;

function isRetryableBackendRestartError(err: unknown): boolean {
  if (!err || typeof err !== 'object') return false;
  const status = (err as { status?: unknown }).status;
  if (status === 502 || status === 503 || status === 504) {
    return true;
  }
  const msg = err instanceof Error ? err.message.toLowerCase() : '';
  return (
    msg.includes('failed to fetch') ||
    msg.includes('networkerror') ||
    msg.includes('network error') ||
    msg.includes('load failed') ||
    msg.includes('bad gateway')
  );
}

function sleepMs(ms: number): Promise<void> {
  return new Promise((resolve) => window.setTimeout(resolve, ms));
}

function clampVoiceRange(
  range: VoiceSavedRange | null | undefined,
  maxLen: number,
): VoiceSavedRange {
  if (!range) {
    return { start: maxLen, end: maxLen, anchor: maxLen, focus: maxLen };
  }
  const start = Math.max(0, Math.min(maxLen, range.start));
  const end = Math.max(start, Math.min(maxLen, range.end));
  const anchor = Math.max(0, Math.min(maxLen, range.anchor));
  const focus = Math.max(0, Math.min(maxLen, range.focus));
  return { start, end, anchor, focus };
}

export function isVoiceSessionOwner(
  snap: VoiceSessionSnapshot,
  draftKey: string,
  projectId: string | null,
  surface: VoiceSurface,
): boolean {
  if (snap.phase === 'idle' || snap.ownerDraftKey === null) return false;
  if (snap.ownerDraftKey !== draftKey) return false;
  if (snap.ownerSurface !== null && snap.ownerSurface !== surface) return false;
  if (draftKey === '' && snap.ownerProjectId !== projectId) return false;
  return true;
}

export function resolveVoiceOwnerLabel(
  state: Pick<HarnessState, 'chats' | 'sideChatsByRoot' | 'subagentsByRoot' | 'projects'>,
  ownerKey: string | null,
  ownerProjectId: string | null = null,
): string | null {
  if (!ownerKey) return null;

  if (ownerKey === NEW_CHAT_STT_OWNER_KEY) {
    if (ownerProjectId) {
      const projectName = state.projects.find((p) => p.id === ownerProjectId)?.name.trim();
      if (projectName) return `New Chat (${projectName})`;
    }
    return 'New Chat';
  }

  const mainChat = state.chats.find((c) => c.id === ownerKey);
  if (mainChat) {
    const title = mainChat.title.trim() || 'New Chat';
    return `"${title}"`;
  }

  for (const [rootId, sideChats] of Object.entries(state.sideChatsByRoot)) {
    const sideChat = sideChats.find((c) => c.id === ownerKey);
    if (!sideChat) continue;
    const title = sideChat.title.trim() || 'Side Chat';
    const parentId = sideChat.root_chat_id || rootId;
    const parentTitle = state.chats.find((c) => c.id === parentId)?.title.trim();
    return parentTitle ? `/btw "${title}" (${parentTitle})` : `/btw "${title}"`;
  }

  for (const [rootId, subagents] of Object.entries(state.subagentsByRoot)) {
    const subagent = subagents.find((c) => c.id === ownerKey);
    if (!subagent) continue;
    const handle =
      subagent.agent_name?.trim() ||
      subagent.title.replace(/^@/, '').trim() ||
      subagent.id.slice(0, 8);
    const parentId = subagent.root_chat_id || rootId;
    const parentTitle = state.chats.find((c) => c.id === parentId)?.title.trim();
    return parentTitle ? `@${handle} (${parentTitle})` : `@${handle}`;
  }

  return null;
}

export function formatOtherMicBusyTitle(
  isTranscribing: boolean,
  ownerLabel: string | null,
): string {
  const action = isTranscribing ? 'Transcribing' : 'Recording';
  return ownerLabel ? `${action} in ${ownerLabel}` : `${action} in another chat`;
}

export function insertVoiceTextIntoSegments(
  currentSegments: ComposerSegment[],
  rawText: string,
  selection?: VoiceSavedRange | null,
): {
  segments: ComposerSegment[];
  caretOffset: number;
  clampedSelection: VoiceSavedRange;
  inserted: boolean;
} {
  const maxLen = getSegmentsLogicalLength(currentSegments);
  const clampedSelection = clampVoiceRange(selection, maxLen);
  const cleaned = rawText.replace(/\r\n/g, '\n').trim();
  if (!cleaned) {
    return {
      segments: currentSegments,
      caretOffset: clampedSelection.focus,
      clampedSelection,
      inserted: false,
    };
  }

  let needLeadingSpace = false;
  if (clampedSelection.start > 0 && !/^\s/.test(cleaned)) {
    const kindBefore = getTokenKindBeforeOffset(currentSegments, clampedSelection.start);
    if (kindBefore === 'quote') {
      needLeadingSpace = true;
    } else if (kindBefore === 'text') {
      const beforeSlice = sliceSegments(
        currentSegments,
        clampedSelection.start - 1,
        clampedSelection.start,
      );
      const prevChar = beforeSlice[0]?.type === 'text' ? beforeSlice[0].text : '';
      if (prevChar.length > 0 && !/\s/.test(prevChar)) {
        needLeadingSpace = true;
      }
    }
  }

  let needTrailingSpace = false;
  if (!/\s$/.test(cleaned)) {
    const kindAfter = getTokenKindAfterOffset(currentSegments, clampedSelection.end);
    if (kindAfter === 'quote') {
      needTrailingSpace = true;
    } else if (kindAfter === 'text') {
      const afterSlice = sliceSegments(
        currentSegments,
        clampedSelection.end,
        clampedSelection.end + 1,
      );
      const nextChar = afterSlice[0]?.type === 'text' ? afterSlice[0].text : '';
      if (nextChar.length > 0 && !/\s/.test(nextChar)) {
        needTrailingSpace = true;
      }
    }
  }

  const textToInsert = `${needLeadingSpace ? ' ' : ''}${cleaned}${needTrailingSpace ? ' ' : ''}`;
  const { segments: nextSegments, caretOffset } = replaceRangeInSegments(
    currentSegments,
    clampedSelection.start,
    clampedSelection.end,
    [{ type: 'text', text: textToInsert }],
  );
  return {
    segments: normalizeComposerSegments(nextSegments),
    caretOffset,
    clampedSelection,
    inserted: true,
  };
}

function dispatchVoiceTargetSend(
  target: VoiceTarget,
  finalSegments: ComposerSegment[],
  images: ComposerImage[],
): boolean {
  if (!target.hasValidModel) return false;
  if (!hasSendableDraftContent(finalSegments) && images.length === 0) return false;
  if (target.chatId !== null && harnessActions.isChatDeleted(target.chatId)) return false;

  const btw = extractBtwCommandSegments(finalSegments);
  if (btw.matched) {
    harnessActions.setComposerDraft(target.draftKey, []);
    harnessActions.setComposerImages(target.draftKey, []);
    void harnessActions
      .createAndOpenSideChat({
        sourceChatId: target.btwSourceChatId,
        sendSegments: btw.remaining,
        sendImages: images,
        config: target.config,
      })
      .then((created) => {
        if (!created) {
          harnessActions.restoreComposerDraftIfEmpty(
            target.draftKey,
            finalSegments,
            images,
          );
        }
      });
    return true;
  }

  if (extractCompactCommandSegments(finalSegments).matched) {
    if (!target.chatId) {
      harnessActions.setError('Cannot compact an empty chat. Start a conversation first.');
      return false;
    }
    void harnessActions.sendMessage(target.chatId, finalSegments, images);
    return true;
  }

  if (target.prompterEnabled) {
    const text = segmentsToClipboardText(finalSegments).trim();
    const existingSession = harnessActions.getPrompterSession(target.draftKey);
    const newImages = extractNewPrompterImages(existingSession?.messages ?? [], images);
    if (!text && newImages.length === 0) {
      return false;
    }
    const effective = resolveEffectivePrompterConfig(
      harnessActions.getProviders(),
      harnessActions.getPrompterConfig(),
      {
        providerId: target.config.provider_id,
        model: target.config.model,
        reasoning: target.config.reasoning,
      },
    );
    if (!effective.hasValidModel) {
      harnessActions.setError('Configure a provider and model before using Prompter Mode.');
      return false;
    }
    harnessActions.setComposerDraft(target.draftKey, []);
    void harnessActions.sendPrompterMessage({
      draftKey: target.draftKey,
      chatId: target.chatId,
      providerId: effective.providerId,
      model: effective.model,
      reasoning: effective.reasoning,
      text,
      images,
      attachmentNames: images.map((img) => img.filename).filter(Boolean),
    });
    return true;
  }

  if (target.chatId !== null) {
    void harnessActions.sendMessage(target.chatId, finalSegments, images);
    return true;
  }

  void harnessActions.sendMessage(null, finalSegments, images, target.config);
  return true;
}

const INITIAL_SNAPSHOT: VoiceSessionSnapshot = {
  phase: 'idle',
  ownerDraftKey: null,
  ownerSttKey: null,
  ownerProjectId: null,
  ownerSurface: null,
  startedAtMs: 0,
  usingBrowserMic: false,
  sendAfter: false,
  error: null,
};

let snapshot: VoiceSessionSnapshot = INITIAL_SNAPSHOT;
const listeners = new Set<() => void>();
const composerBridges = new Map<number, ComposerVoiceBridge>();
const remoteCaretOffsetByDraftKey = new Map<string, number>();

let activeTarget: VoiceTarget | null = null;
let activeOpSeq = 0;
let activeCancelSeq = 0;
let startReqPromise: Promise<unknown> | null = null;
let browserRecorder: BrowserAudioRecorder | null = null;
let lastLocalMicActionAtMs = 0;
let errorClearTimer: number | null = null;
let unsubscribeDeletionWatch: (() => void) | null = null;

function emit(): void {
  for (const listener of listeners) {
    listener();
  }
}

function updateSnapshot(patch: Partial<VoiceSessionSnapshot>): void {
  snapshot = { ...snapshot, ...patch };
  emit();
}

function stopDeletionWatch(): void {
  if (unsubscribeDeletionWatch) {
    unsubscribeDeletionWatch();
    unsubscribeDeletionWatch = null;
  }
}

function clearErrorTimer(): void {
  if (errorClearTimer !== null) {
    window.clearTimeout(errorClearTimer);
    errorClearTimer = null;
  }
}

function setVoiceError(draftKey: string, message: string): void {
  clearErrorTimer();
  const atMs = Date.now();
  updateSnapshot({ error: { draftKey, message, atMs } });
  errorClearTimer = window.setTimeout(() => {
    errorClearTimer = null;
    if (snapshot.error && snapshot.error.atMs === atMs) {
      updateSnapshot({ error: null });
    }
  }, MIC_ERROR_DISPLAY_MS);
}

function resetActiveSessionToIdle(): void {
  stopDeletionWatch();
  activeTarget = null;
  updateSnapshot({
    phase: 'idle',
    ownerDraftKey: null,
    ownerSttKey: null,
    ownerProjectId: null,
    ownerSurface: null,
    startedAtMs: 0,
    usingBrowserMic: false,
    sendAfter: false,
  });
}

function startDeletionWatchForTarget(target: VoiceTarget): void {
  stopDeletionWatch();
  const watchedChatId = target.chatId;
  if (!watchedChatId) return;
  unsubscribeDeletionWatch = subscribeStore(() => {
    if (!harnessActions.isChatDeleted(watchedChatId)) return;
    if (!activeTarget || activeTarget.chatId !== watchedChatId) return;
    void cancelActiveSessionInternal();
  });
}

function findMatchingBridge(target: VoiceTarget): ComposerVoiceBridge | null {
  for (const bridge of composerBridges.values()) {
    const id = bridge.getTargetIdentity();
    if (id.draftKey !== target.draftKey) continue;
    if (id.surface !== target.surface) continue;
    if (target.draftKey === '' && id.projectId !== target.projectId) continue;
    return bridge;
  }
  return null;
}

async function cancelActiveSessionInternal(): Promise<void> {
  if (snapshot.phase === 'idle') return;
  const wasBrowser = snapshot.usingBrowserMic;
  const pendingStart = startReqPromise;
  ++activeOpSeq;
  ++activeCancelSeq;
  lastLocalMicActionAtMs = Date.now();
  resetActiveSessionToIdle();
  clearErrorTimer();
  if (snapshot.error) {
    updateSnapshot({ error: null });
  }

  try {
    if (pendingStart) {
      await pendingStart.catch(() => {});
    }
    if (wasBrowser) {
      browserRecorder?.cancel();
      browserRecorder = null;
    } else {
      harnessActions.setNativeSttSnapshot({
        recording: false,
        recording_ms: 0,
        owner_key: null,
        transcribing: false,
      });
      for (let attempt = 0; attempt < NATIVE_STT_RETRY_ATTEMPTS; attempt++) {
        try {
          await api.cancelSttRecording();
          break;
        } catch (err: unknown) {
          if (
            attempt + 1 >= NATIVE_STT_RETRY_ATTEMPTS ||
            !isRetryableBackendRestartError(err)
          ) {
            break;
          }
          await sleepMs(NATIVE_STT_RETRY_DELAY_MS);
        }
      }
    }
  } catch {
    // Ignore cancel errors
  }
}

function subscribeVoiceSession(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

function getVoiceSessionSnapshot(): VoiceSessionSnapshot {
  return snapshot;
}

export function useVoiceSession(): VoiceSessionSnapshot {
  return useSyncExternalStore(
    subscribeVoiceSession,
    getVoiceSessionSnapshot,
    getVoiceSessionSnapshot,
  );
}

export const voiceSessionActions = {
  registerComposerBridge(instanceId: number, bridge: ComposerVoiceBridge): () => void {
    composerBridges.set(instanceId, bridge);
    return () => {
      if (composerBridges.get(instanceId) === bridge) {
        composerBridges.delete(instanceId);
      }
    };
  },

  consumeRemoteCaretOffset(draftKey: string): number | null {
    const offset = remoteCaretOffsetByDraftKey.get(draftKey);
    if (offset === undefined) return null;
    remoteCaretOffsetByDraftKey.delete(draftKey);
    return offset;
  },

  clearError(draftKey: string): void {
    if (snapshot.error?.draftKey !== draftKey) return;
    clearErrorTimer();
    updateSnapshot({ error: null });
  },

  async startRecording(target: VoiceTarget, useBrowserMic: boolean): Promise<void> {
    if (snapshot.phase !== 'idle') return;
    if (target.chatId !== null && harnessActions.isChatDeleted(target.chatId)) return;

    const opSeq = ++activeOpSeq;
    const cancelSeq = activeCancelSeq;
    const now = Date.now();
    lastLocalMicActionAtMs = now;
    activeTarget = { ...target, config: { ...target.config } };
    clearErrorTimer();
    startDeletionWatchForTarget(activeTarget);

    updateSnapshot({
      phase: 'recording',
      ownerDraftKey: target.draftKey,
      ownerSttKey: target.sttOwnerKey,
      ownerProjectId: target.projectId,
      ownerSurface: target.surface,
      startedAtMs: now,
      usingBrowserMic: useBrowserMic,
      sendAfter: false,
      error: null,
    });

    let req: Promise<unknown>;
    if (useBrowserMic) {
      const recorder = new BrowserAudioRecorder();
      browserRecorder = recorder;
      req = recorder.start();
    } else {
      browserRecorder = null;
      harnessActions.setNativeSttSnapshot({
        recording: true,
        recording_ms: 0,
        owner_key: target.sttOwnerKey,
        transcribing: false,
      });
      req = api.startSttRecording(target.sttOwnerKey);
    }
    startReqPromise = req;

    try {
      await req;
      if (activeCancelSeq !== cancelSeq && useBrowserMic && browserRecorder) {
        browserRecorder.cancel();
        browserRecorder = null;
      }
    } catch (err: unknown) {
      if (useBrowserMic) {
        browserRecorder?.cancel();
        browserRecorder = null;
      } else {
        harnessActions.setNativeSttSnapshot({
          recording: false,
          recording_ms: 0,
          owner_key: null,
          transcribing: false,
        });
      }
      if (activeOpSeq !== opSeq) return;
      resetActiveSessionToIdle();
      const msg = err instanceof Error ? err.message : 'Microphone unavailable';
      setVoiceError(target.draftKey, msg || 'Microphone unavailable');
    } finally {
      if (startReqPromise === req) {
        startReqPromise = null;
      }
    }
  },

  async stopRecording(callerTarget: VoiceTarget, sendAfter = false): Promise<void> {
    if (
      !isVoiceSessionOwner(
        snapshot,
        callerTarget.draftKey,
        callerTarget.projectId,
        callerTarget.surface,
      )
    ) {
      return;
    }

    if (snapshot.phase === 'transcribing') {
      if (sendAfter) {
        if (activeTarget) {
          activeTarget = {
            ...activeTarget,
            config: { ...callerTarget.config },
            hasValidModel: callerTarget.hasValidModel,
            selection: callerTarget.selection ?? activeTarget.selection,
          };
        }
        if (!snapshot.sendAfter) {
          updateSnapshot({ sendAfter: true });
        }
      }
      return;
    }

    if (snapshot.phase !== 'recording') return;

    const deliveryTarget: VoiceTarget = {
      ...(activeTarget ?? callerTarget),
      config: { ...callerTarget.config },
      hasValidModel: callerTarget.hasValidModel,
      selection: callerTarget.selection ?? activeTarget?.selection ?? null,
    };
    activeTarget = deliveryTarget;

    const opSeq = ++activeOpSeq;
    const useBrowser = snapshot.usingBrowserMic;
    const pendingStart = startReqPromise;
    lastLocalMicActionAtMs = Date.now();
    clearErrorTimer();
    updateSnapshot({
      phase: 'transcribing',
      sendAfter,
      error: null,
    });

    try {
      if (pendingStart) {
        await pendingStart;
      }
      if (activeOpSeq !== opSeq) return;

      let res: { text: string };
      if (useBrowser) {
        if (!browserRecorder) {
          throw new Error('Microphone recorder unavailable');
        }
        const recorder = browserRecorder;
        browserRecorder = null;
        const wavBase64 = await recorder.stop();
        if (activeOpSeq !== opSeq) return;
        res = await transcribeRemoteWav(wavBase64);
      } else {
        harnessActions.setNativeSttSnapshot({
          recording: false,
          transcribing: true,
        });
        let stopResult: { text: string } | null = null;
        let lastErr: unknown = null;
        for (let attempt = 0; attempt < NATIVE_STT_RETRY_ATTEMPTS; attempt++) {
          try {
            stopResult = await api.stopSttRecording();
            break;
          } catch (err: unknown) {
            lastErr = err;
            if (
              attempt + 1 >= NATIVE_STT_RETRY_ATTEMPTS ||
              !isRetryableBackendRestartError(err) ||
              activeOpSeq !== opSeq
            ) {
              throw err;
            }
            await sleepMs(NATIVE_STT_RETRY_DELAY_MS);
          }
        }
        if (!stopResult) {
          throw lastErr ?? new Error('Voice transcription failed');
        }
        res = stopResult;
        harnessActions.setNativeSttSnapshot({
          recording: false,
          recording_ms: 0,
          owner_key: null,
          transcribing: false,
        });
      }

      if (activeOpSeq !== opSeq) return;
      const shouldSend = snapshot.sendAfter;
      const finalTarget = activeTarget ?? deliveryTarget;
      resetActiveSessionToIdle();

      if (finalTarget.chatId !== null && harnessActions.isChatDeleted(finalTarget.chatId)) {
        return;
      }

      const currentDraft = harnessActions.getComposerDraft(finalTarget.draftKey);
      const currentImages = harnessActions.getComposerImages(finalTarget.draftKey);
      const matchingBridge = findMatchingBridge(finalTarget);
      const effectiveSelection =
        matchingBridge?.getLiveSelection() ?? finalTarget.selection;
      const rawText = typeof res?.text === 'string' ? res.text : '';
      const insertResult = insertVoiceTextIntoSegments(
        currentDraft,
        rawText,
        effectiveSelection,
      );
      const finalSegments = insertResult.segments;

      if (shouldSend) {
        const sent = dispatchVoiceTargetSend(finalTarget, finalSegments, currentImages);
        if (sent) return;
      }

      if (insertResult.inserted) {
        if (matchingBridge) {
          matchingBridge.onVoiceTextInserted(
            finalTarget.draftKey,
            currentDraft,
            insertResult.clampedSelection,
            finalSegments,
            insertResult.caretOffset,
          );
        } else {
          remoteCaretOffsetByDraftKey.set(
            finalTarget.draftKey,
            insertResult.caretOffset,
          );
          harnessActions.setComposerDraft(finalTarget.draftKey, finalSegments);
        }
      }
    } catch (err: unknown) {
      if (!useBrowser) {
        harnessActions.setNativeSttSnapshot({
          recording: false,
          recording_ms: 0,
          owner_key: null,
          transcribing: false,
        });
      }
      if (activeOpSeq !== opSeq) return;
      resetActiveSessionToIdle();
      const msg = err instanceof Error ? err.message : 'Voice transcription failed';
      setVoiceError(deliveryTarget.draftKey, msg || 'Voice transcription failed');
    }
  },

  async cancelRecording(callerTarget: VoiceTarget): Promise<void> {
    if (snapshot.phase !== 'recording') return;
    if (
      !isVoiceSessionOwner(
        snapshot,
        callerTarget.draftKey,
        callerTarget.projectId,
        callerTarget.surface,
      )
    ) {
      return;
    }
    await cancelActiveSessionInternal();
  },

  syncNativeSttSnapshot(
    nativeSttSnapshot: NativeSttSnapshot | null,
    candidateTarget: VoiceTarget,
    shouldUseBrowserMic: boolean,
  ): void {
    if (shouldUseBrowserMic || snapshot.usingBrowserMic || !nativeSttSnapshot) return;
    const st = nativeSttSnapshot.status;
    if (st.recording) {
      const ownerMatches = st.owner_key
        ? st.owner_key === candidateTarget.sttOwnerKey
        : snapshot.phase === 'idle' && candidateTarget.surface === 'main';
      if (!ownerMatches) return;

      const derivedStartMs =
        nativeSttSnapshot.syncedAtMs - Math.max(0, st.recording_ms || 0);
      if (snapshot.phase === 'idle') {
        activeTarget = { ...candidateTarget, config: { ...candidateTarget.config } };
        startDeletionWatchForTarget(activeTarget);
        updateSnapshot({
          phase: 'recording',
          ownerDraftKey: candidateTarget.draftKey,
          ownerSttKey: candidateTarget.sttOwnerKey,
          ownerProjectId: candidateTarget.projectId,
          ownerSurface: candidateTarget.surface,
          startedAtMs: derivedStartMs,
          usingBrowserMic: false,
          sendAfter: false,
        });
      } else if (
        snapshot.phase === 'recording' &&
        isVoiceSessionOwner(
          snapshot,
          candidateTarget.draftKey,
          candidateTarget.projectId,
          candidateTarget.surface,
        ) &&
        Math.abs(snapshot.startedAtMs - derivedStartMs) > 1500
      ) {
        updateSnapshot({ startedAtMs: derivedStartMs });
      }
    } else if (
      !st.transcribing &&
      snapshot.phase === 'recording' &&
      !startReqPromise &&
      nativeSttSnapshot.requestedAtMs > lastLocalMicActionAtMs
    ) {
      resetActiveSessionToIdle();
    }
  },
};

if (import.meta.hot) {
  import.meta.hot.dispose(() => {
    clearErrorTimer();
    stopDeletionWatch();
    if (snapshot.phase === 'recording' && snapshot.usingBrowserMic) {
      browserRecorder?.cancel();
      browserRecorder = null;
    }
  });
}
