import {
  forwardRef,
  memo,
  useCallback,
  useEffect,
  useImperativeHandle,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from 'react';
import {
  AlertTriangle,
  ArrowUp,
  BrainCircuit,
  Check,
  ChevronUp,
  Cpu,
  FileText,
  Loader2,
  Mic,
  Paperclip,
  Play,
  Quote,
  Server,
  Square,
  Volume2,
  X,
} from 'lucide-react';
import { api } from '../api/client';
import { transcribeRemoteWav } from '../api/remote';
import { harnessActions, useStoreSelector } from '../state/store';
import { BrowserAudioRecorder } from '../utils/audioWav';
import {
  CONTEXT_WINDOW_LIMIT_TOKENS,
  type ComposerImage,
  type ComposerSegment,
  type MessageSegment,
  type Provider,
  type ReasoningLevel,
} from '../types';
import {
  ATTACHMENT_FILE_INPUT_ACCEPT,
  extractAttachmentFilesFromDataTransfer,
  extractAttachmentFilesFromFileList,
} from '../utils/images';
import {
  readLogicalSelectionFromEditor,
  readSegmentsFromEditor,
  syncEditorDom,
  writeLogicalSelectionToEditor,
} from '../utils/composerDom';
import {
  areComposerSegmentsEqual,
  createQuoteId,
  getSegmentsLogicalLength,
  getTokenKindAfterOffset,
  getTokenKindBeforeOffset,
  hasComposerVisualContent,
  hasSendableDraftContent,
  normalizeComposerSegments,
  normalizeQuotedText,
  rangeOverlapsQuote,
  removeQuoteById,
  replaceRangeInSegments,
  segmentsToClipboardText,
  sliceSegments,
} from '../utils/segments';

const NEW_CHAT_STT_OWNER_KEY = '__new_chat__';

export interface ComposerHandle {
  insertQuote: (text: string) => void;
  focus: () => void;
}

export interface ComposerProps {
  draftKey: string;
  draft: ComposerSegment[];
  images: ComposerImage[];
  isDraggingFiles?: boolean;
  onDraftChange: (segments: ComposerSegment[]) => void;
  onAddImages: (files: File[], totalDroppedCount?: number) => void;
  onRemoveImage: (imageId: string) => void;
  onPreviewImage: (index: number) => void;
  onSend: (overrideSegments?: ComposerSegment[]) => void;
  onStop: () => void;
  isGenerating: boolean;
  providers: Provider[];
  selectedProviderId: string | null;
  selectedModel: string;
  selectedReasoning: ReasoningLevel;
  onSelectProvider: (providerId: string) => void;
  onSelectModel: (model: string) => void;
  onSelectReasoning: (reasoning: ReasoningLevel) => void;
  onOpenSettings: () => void;
  focusTrigger: number;
  contextTokens?: number;
  contextWindow?: number;
  isRemote?: boolean;
  useBrowserMic?: boolean;
}

interface SlashCommandOption {
  command: '/btw' | '/compact';
  description: string;
}

const SLASH_COMMANDS: readonly SlashCommandOption[] = [
  { command: '/btw', description: 'Side Chat' },
  { command: '/compact', description: 'Compact Context' },
];

const CONTEXT_RING_RADIUS = 7.5;
const CONTEXT_RING_CIRCUMFERENCE = 2 * Math.PI * CONTEXT_RING_RADIUS;
const CONTEXT_WARNING_RATIO = 0.65;
const CONTEXT_DANGER_RATIO = 0.85;

function formatTokenCount(tokens: number): string {
  const safe = Math.max(0, Math.round(tokens));
  if (safe === 0) return '0';
  if (safe < 1000) return String(safe);
  const k = safe / 1000;
  return `${k.toFixed(1).replace(/\.0$/, '')}k`;
}

function formatContextRingTooltip(tokens: number, limit: number): string {
  const safeTokens = Math.max(0, Math.round(tokens));
  const safeLimit = limit > 0 ? limit : CONTEXT_WINDOW_LIMIT_TOKENS;
  const pct = safeLimit > 0 ? (safeTokens / safeLimit) * 100 : 0;
  const pctStr = pct <= 0 ? '0%' : `${pct.toFixed(1).replace(/\.0$/, '')}%`;
  return `${formatTokenCount(safeTokens)} / ${formatTokenCount(safeLimit)} · ${pctStr}`;
}

interface SavedRange {
  start: number;
  end: number;
  anchor: number;
  focus: number;
}

interface UndoSnapshot {
  segments: ComposerSegment[];
  selection: SavedRange;
  timestampMs: number;
}

interface ChatHistoryStacks {
  undo: UndoSnapshot[];
  redo: UndoSnapshot[];
}

interface InspectedQuote {
  id: string;
  text: string;
}

type OpenMenu = 'provider' | 'model' | 'reasoning' | null;
type MicState = 'idle' | 'recording' | 'transcribing';

let gComposerInstanceSeq = 0;
let gActiveMicOwnerId: number | null = null;
const gMicOwnerListeners = new Set<() => void>();

function setGlobalMicOwner(ownerId: number | null): void {
  if (gActiveMicOwnerId === ownerId) return;
  gActiveMicOwnerId = ownerId;
  for (const listener of gMicOwnerListeners) {
    listener();
  }
}

function formatRecordingDuration(elapsedMs: number): string {
  const totalSeconds = Math.max(0, Math.floor(elapsedMs / 1000));
  const minutes = Math.floor(totalSeconds / 60);
  const seconds = totalSeconds % 60;
  return `${minutes}:${seconds < 10 ? '0' : ''}${seconds}`;
}

const MODEL_SEARCH_THRESHOLD = 6;
const MAX_UNDO_HISTORY = 100;
const TYPING_UNDO_GROUP_MS = 650;
const SEGMENT_CLIPBOARD_MIME = 'application/x-harness2000-segments';
const NATIVE_STT_RETRY_ATTEMPTS = 8;
const NATIVE_STT_RETRY_DELAY_MS = 400;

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

const REASONING_OPTIONS: ReadonlyArray<{ value: ReasoningLevel; label: string }> = [
  { value: 'off', label: 'Off' },
  { value: 'low', label: 'Low' },
  { value: 'medium', label: 'Medium' },
  { value: 'high', label: 'High' },
];

function clampSavedRange(range: SavedRange | undefined, maxLen: number): SavedRange {
  if (!range) {
    return { start: maxLen, end: maxLen, anchor: maxLen, focus: maxLen };
  }
  const start = Math.max(0, Math.min(maxLen, range.start));
  const end = Math.max(start, Math.min(maxLen, range.end));
  const anchor = Math.max(0, Math.min(maxLen, range.anchor));
  const focus = Math.max(0, Math.min(maxLen, range.focus));
  return { start, end, anchor, focus };
}

function parseClipboardSegments(raw: string): ComposerSegment[] | null {
  if (!raw) return null;
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return null;
    const out: ComposerSegment[] = [];
    for (const item of parsed) {
      if (typeof item !== 'object' || item === null) return null;
      const rec = item as Record<string, unknown>;
      if (rec.type === 'text' && typeof rec.text === 'string') {
        out.push({ type: 'text', text: rec.text });
      } else if (rec.type === 'quote' && typeof rec.text === 'string') {
        out.push({ type: 'quote', id: createQuoteId(), text: rec.text });
      } else {
        return null;
      }
    }
    return normalizeComposerSegments(out);
  } catch {
    return null;
  }
}

export const Composer = memo(
  forwardRef<ComposerHandle, ComposerProps>(function Composer(
    {
      draftKey,
      draft,
      images,
      isDraggingFiles = false,
      onDraftChange,
      onAddImages,
      onRemoveImage,
      onPreviewImage,
      onSend,
      onStop,
      isGenerating,
      providers,
      selectedProviderId,
      selectedModel,
      selectedReasoning,
      onSelectProvider,
      onSelectModel,
      onSelectReasoning,
      onOpenSettings,
      focusTrigger,
      contextTokens = 0,
      contextWindow = CONTEXT_WINDOW_LIMIT_TOKENS,
      isRemote = false,
      useBrowserMic = false,
    },
    ref,
  ) {
    const [openMenu, setOpenMenu] = useState<OpenMenu>(null);
    const [modelSearch, setModelSearch] = useState('');
    const [inspectedQuote, setInspectedQuote] = useState<InspectedQuote | null>(null);
    const [micState, setMicState] = useState<MicState>('idle');
    const [recordingElapsedMs, setRecordingElapsedMs] = useState(0);
    const [micError, setMicError] = useState<string | null>(null);

    const instanceIdRef = useRef<number>(0);
    if (instanceIdRef.current === 0) {
      instanceIdRef.current = ++gComposerInstanceSeq;
    }
    const [otherComposerMicBusy, setOtherComposerMicBusy] = useState<boolean>(
      () => gActiveMicOwnerId !== null && gActiveMicOwnerId !== instanceIdRef.current,
    );
    const nativeSttSnapshot = useStoreSelector((s) => s.nativeSttSnapshot);

    const editorRef = useRef<HTMLDivElement | null>(null);
    const selectorsRef = useRef<HTMLDivElement | null>(null);
    const quotePreviewRef = useRef<HTMLDivElement | null>(null);
    const modelSearchInputRef = useRef<HTMLInputElement | null>(null);
    const micStateRef = useRef<MicState>('idle');
    const startReqPromiseRef = useRef<Promise<unknown> | null>(null);
    const micOpSeqRef = useRef<number>(0);
    const recordStartMsRef = useRef<number>(0);
    const lastLocalMicActionAtMsRef = useRef<number>(0);
    const isMountedRef = useRef<boolean>(true);
    const pendingSendAfterTranscribeRef = useRef<boolean>(false);
    const browserRecorderRef = useRef<BrowserAudioRecorder | null>(null);
    const usingBrowserMicRef = useRef<boolean>(false);
    const fileInputRef = useRef<HTMLInputElement | null>(null);
    const shouldUseBrowserMic =
      useBrowserMic ||
      isRemote ||
      (typeof window !== 'undefined' &&
        window.location.hostname !== 'localhost' &&
        window.location.hostname !== '127.0.0.1' &&
        window.location.hostname !== '[::1]');
    const sttOwnerKey = draftKey || NEW_CHAT_STT_OWNER_KEY;
    const otherBackendMicBusy =
      !shouldUseBrowserMic &&
      micState === 'idle' &&
      Boolean(
        nativeSttSnapshot?.status.recording &&
          nativeSttSnapshot.status.owner_key &&
          nativeSttSnapshot.status.owner_key !== sttOwnerKey,
      );
    const effectiveOtherComposerMicBusy = otherComposerMicBusy || otherBackendMicBusy;
    const onSendRef = useRef(onSend);
    onSendRef.current = onSend;
    const imagesRef = useRef(images);
    imagesRef.current = images;
    const selectedProvider = useMemo(
      () => providers.find((p) => p.id === selectedProviderId) ?? null,
      [providers, selectedProviderId],
    );
    const hasValidModel = selectedProvider !== null && selectedModel.trim().length > 0;
    const hasValidModelRef = useRef(hasValidModel);
    hasValidModelRef.current = hasValidModel;
    micStateRef.current = micState;

    const isComposingRef = useRef(false);
    const draftRef = useRef(draft);
    const draftKeyRef = useRef(draftKey);
    const syncedDraftRef = useRef<ComposerSegment[] | null>(null);
    const syncedDraftKeyRef = useRef<string | null>(null);
    const pendingSelectionRef = useRef<{
      draftKey: string;
      anchor: number;
      focus: number;
      shouldFocus: boolean;
    } | null>(null);
    const lastSelectionByChatRef = useRef<Record<string, SavedRange>>({});
    const historyByChatRef = useRef<Record<string, ChatHistoryStacks>>({});

    draftRef.current = draft;
    draftKeyRef.current = draftKey;

    const getChatStacks = useCallback((key: string): ChatHistoryStacks => {
      let stacks = historyByChatRef.current[key];
      if (!stacks) {
        stacks = { undo: [], redo: [] };
        historyByChatRef.current[key] = stacks;
      }
      return stacks;
    }, []);

    const getActiveOrSavedSelection = useCallback((): SavedRange => {
      const key = draftKeyRef.current;
      const currentDraft = draftRef.current;
      const maxLen = getSegmentsLogicalLength(currentDraft);
      const editor = editorRef.current;
      if (editor && document.activeElement === editor) {
        const live = readLogicalSelectionFromEditor(editor);
        if (live) {
          lastSelectionByChatRef.current[key] = live;
          return live;
        }
      }
      return clampSavedRange(lastSelectionByChatRef.current[key], maxLen);
    }, []);

    const pushUndoSnapshot = useCallback(
      (
        segments: ComposerSegment[],
        selection: SavedRange,
        groupableTyping = false,
      ) => {
        const stacks = getChatStacks(draftKeyRef.current);
        const now = Date.now();
        const top = stacks.undo[stacks.undo.length - 1];
        if (
          groupableTyping &&
          top &&
          now - top.timestampMs < TYPING_UNDO_GROUP_MS
        ) {
          stacks.redo = [];
          return;
        }
        stacks.undo.push({
          segments,
          selection,
          timestampMs: now,
        });
        if (stacks.undo.length > MAX_UNDO_HISTORY) {
          stacks.undo.shift();
        }
        stacks.redo = [];
      },
      [getChatStacks],
    );

    const commitSegmentsChange = useCallback(
      (
        nextSegments: ComposerSegment[],
        nextAnchor: number,
        nextFocus: number = nextAnchor,
        shouldFocus = true,
      ) => {
        const key = draftKeyRef.current;
        const normalized = normalizeComposerSegments(nextSegments);
        const maxLen = getSegmentsLogicalLength(normalized);
        const clampedAnchor = Math.max(0, Math.min(maxLen, nextAnchor));
        const clampedFocus = Math.max(0, Math.min(maxLen, nextFocus));
        const saved: SavedRange = {
          start: Math.min(clampedAnchor, clampedFocus),
          end: Math.max(clampedAnchor, clampedFocus),
          anchor: clampedAnchor,
          focus: clampedFocus,
        };
        lastSelectionByChatRef.current[key] = saved;
        pendingSelectionRef.current = {
          draftKey: key,
          anchor: clampedAnchor,
          focus: clampedFocus,
          shouldFocus,
        };
        onDraftChange(normalized);
      },
      [onDraftChange],
    );

    const focusEditorAtEnd = useCallback(() => {
      const editor = editorRef.current;
      if (!editor) return;
      const key = draftKeyRef.current;
      const len = getSegmentsLogicalLength(draftRef.current);
      const saved = clampSavedRange(lastSelectionByChatRef.current[key], len);
      editor.focus();
      writeLogicalSelectionToEditor(editor, saved.anchor, saved.focus);
      lastSelectionByChatRef.current[key] = saved;
    }, []);

    const insertQuoteAtCursor = useCallback(
      (rawText: string) => {
        const cleaned = normalizeQuotedText(rawText);
        if (!cleaned) return;

        const currentSegments = draftRef.current;
        const sel = getActiveOrSavedSelection();
        pushUndoSnapshot(currentSegments, sel);

        const inserted: ComposerSegment[] = [
          { type: 'quote', id: createQuoteId(), text: cleaned },
        ];
        const { segments: nextSegments, caretOffset } = replaceRangeInSegments(
          currentSegments,
          sel.start,
          sel.end,
          inserted,
        );
        commitSegmentsChange(nextSegments, caretOffset, caretOffset, true);
      },
      [commitSegmentsChange, getActiveOrSavedSelection, pushUndoSnapshot],
    );

    const insertVoiceTextAtCursor = useCallback(
      (rawText: string): ComposerSegment[] => {
        const cleaned = rawText.replace(/\r\n/g, '\n').trim();
        if (!cleaned) return draftRef.current;

        const currentSegments = draftRef.current;
        const sel = getActiveOrSavedSelection();
        pushUndoSnapshot(currentSegments, sel);

        let needLeadingSpace = false;
        if (sel.start > 0 && !/^\s/.test(cleaned)) {
          const kindBefore = getTokenKindBeforeOffset(currentSegments, sel.start);
          if (kindBefore === 'quote') {
            needLeadingSpace = true;
          } else if (kindBefore === 'text') {
            const beforeSlice = sliceSegments(currentSegments, sel.start - 1, sel.start);
            const prevChar = beforeSlice[0]?.type === 'text' ? beforeSlice[0].text : '';
            if (prevChar.length > 0 && !/\s/.test(prevChar)) {
              needLeadingSpace = true;
            }
          }
        }

        let needTrailingSpace = false;
        if (!/\s$/.test(cleaned)) {
          const kindAfter = getTokenKindAfterOffset(currentSegments, sel.end);
          if (kindAfter === 'quote') {
            needTrailingSpace = true;
          } else if (kindAfter === 'text') {
            const afterSlice = sliceSegments(currentSegments, sel.end, sel.end + 1);
            const nextChar = afterSlice[0]?.type === 'text' ? afterSlice[0].text : '';
            if (nextChar.length > 0 && !/\s/.test(nextChar)) {
              needTrailingSpace = true;
            }
          }
        }

        const textToInsert = `${needLeadingSpace ? ' ' : ''}${cleaned}${needTrailingSpace ? ' ' : ''}`;
        const { segments: nextSegments, caretOffset } = replaceRangeInSegments(
          currentSegments,
          sel.start,
          sel.end,
          [{ type: 'text', text: textToInsert }],
        );
        const normalized = normalizeComposerSegments(nextSegments);
        draftRef.current = normalized;
        commitSegmentsChange(normalized, caretOffset, caretOffset, true);
        return normalized;
      },
      [commitSegmentsChange, getActiveOrSavedSelection, pushUndoSnapshot],
    );

    const handleStartRecording = useCallback(async () => {
      if (
        micStateRef.current !== 'idle' ||
        effectiveOtherComposerMicBusy ||
        (gActiveMicOwnerId !== null && gActiveMicOwnerId !== instanceIdRef.current)
      ) {
        return;
      }
      getActiveOrSavedSelection();
      if (editorRef.current && document.activeElement !== editorRef.current) {
        focusEditorAtEnd();
      }
      pendingSendAfterTranscribeRef.current = false;
      const opSeq = ++micOpSeqRef.current;
      const now = Date.now();
      const ownerKey = draftKeyRef.current || NEW_CHAT_STT_OWNER_KEY;
      lastLocalMicActionAtMsRef.current = now;
      micStateRef.current = 'recording';
      setMicError(null);
      setGlobalMicOwner(instanceIdRef.current);
      recordStartMsRef.current = now;
      setRecordingElapsedMs(0);
      setMicState('recording');

      const useBrowser = shouldUseBrowserMic;
      usingBrowserMicRef.current = useBrowser;
      let req: Promise<unknown>;
      if (useBrowser) {
        const recorder = new BrowserAudioRecorder();
        browserRecorderRef.current = recorder;
        req = recorder.start();
      } else {
        browserRecorderRef.current = null;
        harnessActions.setNativeSttSnapshot({
          recording: true,
          recording_ms: 0,
          owner_key: ownerKey,
          transcribing: false,
        });
        req = api.startSttRecording(ownerKey);
      }
      startReqPromiseRef.current = req;
      try {
        await req;
        if (micOpSeqRef.current !== opSeq) {
          if (useBrowser) {
            browserRecorderRef.current?.cancel();
            browserRecorderRef.current = null;
          } else {
            harnessActions.setNativeSttSnapshot({
              recording: false,
              recording_ms: 0,
              owner_key: null,
              transcribing: false,
            });
            void api.cancelSttRecording().catch(() => {});
          }
        }
      } catch (err: unknown) {
        if (useBrowser) {
          browserRecorderRef.current?.cancel();
          browserRecorderRef.current = null;
        } else {
          harnessActions.setNativeSttSnapshot({
            recording: false,
            recording_ms: 0,
            owner_key: null,
            transcribing: false,
          });
        }
        if (micOpSeqRef.current !== opSeq || !isMountedRef.current) return;
        pendingSendAfterTranscribeRef.current = false;
        micStateRef.current = 'idle';
        setMicState('idle');
        if (gActiveMicOwnerId === instanceIdRef.current) {
          setGlobalMicOwner(null);
        }
        const msg = err instanceof Error ? err.message : 'Microphone unavailable';
        setMicError(msg || 'Microphone unavailable');
      } finally {
        if (startReqPromiseRef.current === req) {
          startReqPromiseRef.current = null;
        }
      }
    }, [
      effectiveOtherComposerMicBusy,
      focusEditorAtEnd,
      getActiveOrSavedSelection,
      shouldUseBrowserMic,
    ]);

    const handleStopRecording = useCallback(
      async (sendAfter = false) => {
        if (micStateRef.current === 'transcribing') {
          if (sendAfter) {
            pendingSendAfterTranscribeRef.current = true;
          }
          return;
        }
        if (micStateRef.current !== 'recording') return;
        if (sendAfter) {
          pendingSendAfterTranscribeRef.current = true;
        }
        const opSeq = ++micOpSeqRef.current;
        lastLocalMicActionAtMsRef.current = Date.now();
        micStateRef.current = 'transcribing';
        setMicState('transcribing');
        setMicError(null);

        try {
          if (startReqPromiseRef.current) {
            await startReqPromiseRef.current;
          }
          let res: { text: string };
          if (usingBrowserMicRef.current && browserRecorderRef.current) {
            const recorder = browserRecorderRef.current;
            browserRecorderRef.current = null;
            const wavBase64 = await recorder.stop();
            if (micOpSeqRef.current !== opSeq || !isMountedRef.current) return;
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
                  micOpSeqRef.current !== opSeq ||
                  !isMountedRef.current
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
          if (micOpSeqRef.current !== opSeq || !isMountedRef.current) return;
          micStateRef.current = 'idle';
          setMicState('idle');
          if (gActiveMicOwnerId === instanceIdRef.current) {
            setGlobalMicOwner(null);
          }
          let finalSegments = draftRef.current;
          if (res && typeof res.text === 'string' && res.text.trim().length > 0) {
            finalSegments = insertVoiceTextAtCursor(res.text);
          }
          const shouldSend = sendAfter || pendingSendAfterTranscribeRef.current;
          pendingSendAfterTranscribeRef.current = false;
          if (
            shouldSend &&
            hasValidModelRef.current &&
            (hasSendableDraftContent(finalSegments) || imagesRef.current.length > 0)
          ) {
            onSendRef.current(finalSegments);
          }
        } catch (err: unknown) {
          if (!usingBrowserMicRef.current) {
            harnessActions.setNativeSttSnapshot({
              recording: false,
              recording_ms: 0,
              owner_key: null,
              transcribing: false,
            });
          }
          if (micOpSeqRef.current !== opSeq || !isMountedRef.current) return;
          pendingSendAfterTranscribeRef.current = false;
          micStateRef.current = 'idle';
          setMicState('idle');
          if (gActiveMicOwnerId === instanceIdRef.current) {
            setGlobalMicOwner(null);
          }
          const msg = err instanceof Error ? err.message : 'Voice transcription failed';
          setMicError(msg || 'Voice transcription failed');
        }
      },
      [insertVoiceTextAtCursor],
    );

    const handleCancelRecording = useCallback(async () => {
      if (micStateRef.current !== 'recording') return;
      ++micOpSeqRef.current;
      lastLocalMicActionAtMsRef.current = Date.now();
      pendingSendAfterTranscribeRef.current = false;
      micStateRef.current = 'idle';
      setMicState('idle');
      setMicError(null);
      if (gActiveMicOwnerId === instanceIdRef.current) {
        setGlobalMicOwner(null);
      }
      try {
        if (startReqPromiseRef.current) {
          await startReqPromiseRef.current.catch(() => {});
        }
        if (usingBrowserMicRef.current) {
          browserRecorderRef.current?.cancel();
          browserRecorderRef.current = null;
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
    }, []);

    useImperativeHandle(
      ref,
      () => ({
        insertQuote: insertQuoteAtCursor,
        focus: focusEditorAtEnd,
      }),
      [insertQuoteAtCursor, focusEditorAtEnd],
    );

    useEffect(() => {
      const syncOwner = () => {
        setOtherComposerMicBusy(
          gActiveMicOwnerId !== null && gActiveMicOwnerId !== instanceIdRef.current,
        );
      };
      gMicOwnerListeners.add(syncOwner);
      syncOwner();
      return () => {
        gMicOwnerListeners.delete(syncOwner);
      };
    }, []);

    useEffect(() => {
      if (micState !== 'recording') {
        setRecordingElapsedMs(0);
        return;
      }
      const updateElapsed = () => {
        setRecordingElapsedMs(Math.max(0, Date.now() - recordStartMsRef.current));
      };
      updateElapsed();
      const intervalId = window.setInterval(updateElapsed, 100);
      return () => window.clearInterval(intervalId);
    }, [micState]);

    useEffect(() => {
      if (!micError) return;
      const timerId = window.setTimeout(() => {
        setMicError(null);
      }, 5000);
      return () => window.clearTimeout(timerId);
    }, [micError]);

    useEffect(() => {
      if (shouldUseBrowserMic) return;
      harnessActions.refreshNativeSttStatus();
    }, [shouldUseBrowserMic]);

    useEffect(() => {
      if (shouldUseBrowserMic || usingBrowserMicRef.current || !nativeSttSnapshot) return;
      const st = nativeSttSnapshot.status;
      if (st.recording) {
        const ownerMatches = st.owner_key
          ? st.owner_key === sttOwnerKey
          : gActiveMicOwnerId === null || gActiveMicOwnerId === instanceIdRef.current;
        if (!ownerMatches) return;

        const derivedStartMs = nativeSttSnapshot.syncedAtMs - Math.max(0, st.recording_ms || 0);
        if (micStateRef.current === 'idle') {
          usingBrowserMicRef.current = false;
          recordStartMsRef.current = derivedStartMs;
          setRecordingElapsedMs(Math.max(0, Date.now() - derivedStartMs));
          setGlobalMicOwner(instanceIdRef.current);
          micStateRef.current = 'recording';
          setMicState('recording');
        } else if (
          micStateRef.current === 'recording' &&
          Math.abs(recordStartMsRef.current - derivedStartMs) > 1500
        ) {
          recordStartMsRef.current = derivedStartMs;
          setRecordingElapsedMs(Math.max(0, Date.now() - derivedStartMs));
        }
      } else if (
        !st.transcribing &&
        micStateRef.current === 'recording' &&
        !startReqPromiseRef.current &&
        nativeSttSnapshot.requestedAtMs > lastLocalMicActionAtMsRef.current
      ) {
        micStateRef.current = 'idle';
        setMicState('idle');
        if (gActiveMicOwnerId === instanceIdRef.current) {
          setGlobalMicOwner(null);
        }
      }
    }, [sttOwnerKey, nativeSttSnapshot, shouldUseBrowserMic]);

    useEffect(() => {
      isMountedRef.current = true;
      const instanceId = instanceIdRef.current;
      return () => {
        isMountedRef.current = false;
        // Only cancel browser-owned MediaStream on unmount. Native PC recording lives on the backend
        // so Vite HMR or page reloads reattach seamlessly without losing any spoken audio.
        if (micStateRef.current === 'recording' && usingBrowserMicRef.current) {
          browserRecorderRef.current?.cancel();
          browserRecorderRef.current = null;
        }
        if (gActiveMicOwnerId === instanceId) {
          setGlobalMicOwner(null);
        }
      };
    }, []);

    // Sync external draft updates (initial mount, chat switch, quote insert, rewind, send clear, undo)
    // without disturbing native DOM typing when `onInput` already updated the DOM.
    useLayoutEffect(() => {
      const editor = editorRef.current;
      if (!editor) return;

      const keyChanged = syncedDraftKeyRef.current !== draftKey;
      const alreadySynced =
        !keyChanged &&
        syncedDraftRef.current !== null &&
        areComposerSegmentsEqual(syncedDraftRef.current, draft);

      const prevScrollTop = keyChanged ? 0 : editor.scrollTop;
      const wasNearBottom =
        !keyChanged &&
        prevScrollTop + editor.clientHeight >= editor.scrollHeight - 12;

      if (!alreadySynced) {
        syncEditorDom(editor, draft);
        syncedDraftRef.current = draft;
        syncedDraftKeyRef.current = draftKey;
      }

      const pending = pendingSelectionRef.current;
      if (pending && pending.draftKey === draftKey) {
        pendingSelectionRef.current = null;
        if (pending.shouldFocus && document.activeElement !== editor) {
          editor.focus();
        }
        if (pending.shouldFocus || document.activeElement === editor) {
          writeLogicalSelectionToEditor(editor, pending.anchor, pending.focus);
        }
        if (!alreadySynced) {
          const totalLen = getSegmentsLogicalLength(draft);
          if (wasNearBottom && pending.focus === totalLen) {
            editor.scrollTop = editor.scrollHeight;
          } else {
            editor.scrollTop = prevScrollTop;
          }
        }
      } else if (!alreadySynced) {
        editor.scrollTop = prevScrollTop;
      }
    }, [draft, draftKey]);

    useEffect(() => {
      if (draft.length === 0) {
        const len = 0;
        lastSelectionByChatRef.current[draftKey] = {
          start: len,
          end: len,
          anchor: len,
          focus: len,
        };
      }
      if (
        inspectedQuote &&
        !draft.some((s) => s.type === 'quote' && s.id === inspectedQuote.id)
      ) {
        setInspectedQuote(null);
      }
    }, [draft, draftKey, inspectedQuote]);

    useEffect(() => {
      pendingSendAfterTranscribeRef.current = false;
      setInspectedQuote(null);
    }, [draftKey]);

    useEffect(() => {
      if (focusTrigger === 0) return;
      const editor = editorRef.current;
      if (!editor) return;
      const len = getSegmentsLogicalLength(draftRef.current);
      editor.focus();
      writeLogicalSelectionToEditor(editor, len, len);
      lastSelectionByChatRef.current[draftKeyRef.current] = {
        start: len,
        end: len,
        anchor: len,
        focus: len,
      };
    }, [focusTrigger]);

    // Track composer caret continuously while focused so selecting text in messages preserves insertion point.
    useEffect(() => {
      const recordCaret = () => {
        const editor = editorRef.current;
        if (!editor || document.activeElement !== editor) return;
        const live = readLogicalSelectionFromEditor(editor);
        if (live) {
          lastSelectionByChatRef.current[draftKeyRef.current] = live;
        }
      };

      document.addEventListener('selectionchange', recordCaret);
      return () => document.removeEventListener('selectionchange', recordCaret);
    }, []);

    useEffect(() => {
      if (!inspectedQuote) return;
      const handleMouseDown = (event: MouseEvent) => {
        const target = event.target as Node | null;
        if (quotePreviewRef.current && target && quotePreviewRef.current.contains(target)) {
          return;
        }
        if (
          editorRef.current &&
          target instanceof HTMLElement &&
          target.closest(`[data-quote-id="${CSS.escape(inspectedQuote.id)}"]`)
        ) {
          return;
        }
        setInspectedQuote(null);
      };
      const handleKeyDown = (event: KeyboardEvent) => {
        if (event.key === 'Escape') {
          setInspectedQuote(null);
        }
      };
      document.addEventListener('mousedown', handleMouseDown);
      document.addEventListener('keydown', handleKeyDown);
      return () => {
        document.removeEventListener('mousedown', handleMouseDown);
        document.removeEventListener('keydown', handleKeyDown);
      };
    }, [inspectedQuote]);

    const availableModels = useMemo(
      () => selectedProvider?.selected_models ?? [],
      [selectedProvider],
    );
    const showModelSearch = availableModels.length > MODEL_SEARCH_THRESHOLD;

    const filteredModels = useMemo(() => {
      const query = modelSearch.trim().toLowerCase();
      if (!query) return availableModels;
      return availableModels.filter((m) => m.toLowerCase().includes(query));
    }, [availableModels, modelSearch]);

    const closeMenu = () => {
      setOpenMenu(null);
      setModelSearch('');
    };

    useEffect(() => {
      if (openMenu === 'model' && showModelSearch) {
        requestAnimationFrame(() => {
          modelSearchInputRef.current?.focus();
        });
      }
    }, [openMenu, showModelSearch]);

    useEffect(() => {
      if (openMenu === null) return;

      const handleMouseDown = (event: MouseEvent) => {
        if (selectorsRef.current && !selectorsRef.current.contains(event.target as Node)) {
          closeMenu();
        }
      };

      const handleKeyDown = (event: KeyboardEvent) => {
        if (event.key === 'Escape') {
          closeMenu();
        }
      };

      document.addEventListener('mousedown', handleMouseDown);
      document.addEventListener('keydown', handleKeyDown);
      return () => {
        document.removeEventListener('mousedown', handleMouseDown);
        document.removeEventListener('keydown', handleKeyDown);
      };
    }, [openMenu]);

    const hasVisualContent = hasComposerVisualContent(draft);
    const hasSendableInput = hasSendableDraftContent(draft) || images.length > 0;
    const canSend =
      (hasSendableInput || micState === 'recording' || micState === 'transcribing') &&
      hasValidModel;
    const showStopButton = isGenerating && !hasSendableInput && micState === 'idle';

    const handleTriggerSend = useCallback(() => {
      if (micStateRef.current === 'recording') {
        void handleStopRecording(true);
        return;
      }
      if (micStateRef.current === 'transcribing') {
        pendingSendAfterTranscribeRef.current = true;
        return;
      }
      if (canSend) {
        onSend();
      }
    }, [canSend, handleStopRecording, onSend]);

    useEffect(() => {
      if (micState !== 'recording' && micState !== 'transcribing') return;
      const onWindowKeyDown = (e: KeyboardEvent) => {
        if (e.defaultPrevented || e.isComposing || isComposingRef.current) return;
        const target = e.target;
        if (
          target instanceof HTMLInputElement ||
          target instanceof HTMLTextAreaElement
        ) {
          return;
        }
        if (e.key === 'Enter' && !e.shiftKey && !e.ctrlKey && !e.altKey && !e.metaKey) {
          e.preventDefault();
          e.stopPropagation();
          handleTriggerSend();
          return;
        }
        if (e.key === 'Escape' && micStateRef.current === 'recording') {
          e.preventDefault();
          e.stopPropagation();
          void handleCancelRecording();
        }
      };
      window.addEventListener('keydown', onWindowKeyDown, true);
      return () => {
        window.removeEventListener('keydown', onWindowKeyDown, true);
      };
    }, [micState, handleTriggerSend, handleCancelRecording]);

    const syncFromDomInput = useCallback(() => {
      const editor = editorRef.current;
      if (!editor) return;

      const currentDraft = draftRef.current;
      const prevSel =
        lastSelectionByChatRef.current[draftKeyRef.current] ??
        clampSavedRange(undefined, getSegmentsLogicalLength(currentDraft));
      const nextSegments = readSegmentsFromEditor(editor);
      const liveSel = readLogicalSelectionFromEditor(editor);
      if (liveSel) {
        lastSelectionByChatRef.current[draftKeyRef.current] = liveSel;
      }

      if (areComposerSegmentsEqual(currentDraft, nextSegments)) {
        // Strip stale sentinel <br> when content is emptied or no longer ends with newline/quote.
        if (nextSegments.length === 0 && editor.childNodes.length > 0) {
          syncEditorDom(editor, nextSegments);
          writeLogicalSelectionToEditor(editor, 0, 0);
        }
        return;
      }

      pushUndoSnapshot(currentDraft, prevSel, true);
      syncedDraftRef.current = nextSegments;
      syncedDraftKeyRef.current = draftKeyRef.current;

      // Keep trailing sentinel in sync when trailing newline/quote state changes.
      const lastSeg = nextSegments[nextSegments.length - 1];
      const needsSentinel =
        lastSeg?.type === 'quote' || (lastSeg?.type === 'text' && lastSeg.text.endsWith('\n'));
      const hasSentinel = Boolean(editor.querySelector('br[data-sentinel="true"]'));
      if (hasSentinel !== needsSentinel && liveSel) {
        syncEditorDom(editor, nextSegments);
        writeLogicalSelectionToEditor(editor, liveSel.anchor, liveSel.focus);
      }

      onDraftChange(nextSegments);
    }, [onDraftChange, pushUndoSnapshot]);

    const handleUndoRedo = useCallback(
      (isRedo: boolean) => {
        const stacks = getChatStacks(draftKeyRef.current);
        const source = isRedo ? stacks.redo : stacks.undo;
        const target = isRedo ? stacks.undo : stacks.redo;
        const snap = source.pop();
        if (!snap) return;

        const currentSel = getActiveOrSavedSelection();
        target.push({
          segments: draftRef.current,
          selection: currentSel,
          timestampMs: Date.now(),
        });

        commitSegmentsChange(
          snap.segments,
          snap.selection.anchor,
          snap.selection.focus,
          true,
        );
      },
      [commitSegmentsChange, getActiveOrSavedSelection, getChatStacks],
    );

    const [slashSelectedIndex, setSlashSelectedIndex] = useState(0);

    const matchingSlashCommands = useMemo(() => {
      if (draft.length !== 1 || draft[0].type !== 'text') return [];
      const trimmedStart = draft[0].text.trimStart();
      if (!/^\/[a-z]*$/i.test(trimmedStart)) return [];
      const lower = trimmedStart.toLowerCase();
      return SLASH_COMMANDS.filter(
        (item) => item.command.startsWith(lower) && item.command !== lower,
      );
    }, [draft]);

    const effectiveSlashIndex =
      matchingSlashCommands.length > 0
        ? Math.min(slashSelectedIndex, matchingSlashCommands.length - 1)
        : 0;

    const applySlashCompletion = useCallback(
      (cmd: SlashCommandOption['command']) => {
        const text = `${cmd} `;
        const completed: ComposerSegment[] = [{ type: 'text', text }];
        commitSegmentsChange(completed, text.length, text.length, true);
        editorRef.current?.focus();
      },
      [commitSegmentsChange],
    );

    const handleEditorKeyDown = (event: React.KeyboardEvent<HTMLDivElement>) => {
      if (event.nativeEvent.isComposing || isComposingRef.current) {
        return;
      }

      const mod = event.ctrlKey || event.metaKey;
      const keyLower = event.key.toLowerCase();

      if (mod && !event.altKey && keyLower === 'z') {
        event.preventDefault();
        handleUndoRedo(event.shiftKey);
        return;
      }
      if (mod && !event.altKey && keyLower === 'y') {
        event.preventDefault();
        handleUndoRedo(true);
        return;
      }

      if (matchingSlashCommands.length > 0) {
        if (event.key === 'ArrowDown') {
          event.preventDefault();
          setSlashSelectedIndex((prev) => (prev + 1) % matchingSlashCommands.length);
          return;
        }
        if (event.key === 'ArrowUp') {
          event.preventDefault();
          setSlashSelectedIndex(
            (prev) => (prev - 1 + matchingSlashCommands.length) % matchingSlashCommands.length,
          );
          return;
        }
        if (event.key === 'Tab') {
          event.preventDefault();
          const chosen = matchingSlashCommands[effectiveSlashIndex] ?? matchingSlashCommands[0];
          if (chosen) {
            applySlashCompletion(chosen.command);
          }
          return;
        }
      }

      if (event.key === 'Enter') {
        if (event.shiftKey) {
          event.preventDefault();
          const current = draftRef.current;
          const sel = getActiveOrSavedSelection();
          pushUndoSnapshot(current, sel);
          const { segments: nextSegments, caretOffset } = replaceRangeInSegments(
            current,
            sel.start,
            sel.end,
            [{ type: 'text', text: '\n' }],
          );
          commitSegmentsChange(nextSegments, caretOffset, caretOffset, true);
          return;
        }
        event.preventDefault();
        handleTriggerSend();
        return;
      }

      const editor = editorRef.current;
      if (!editor) return;
      const current = draftRef.current;
      const sel = readLogicalSelectionFromEditor(editor);
      if (!sel) return;

      if (event.key === 'Backspace') {
        if (sel.start !== sel.end && rangeOverlapsQuote(current, sel.start, sel.end)) {
          event.preventDefault();
          pushUndoSnapshot(current, sel);
          const { segments: nextSegments, caretOffset } = replaceRangeInSegments(
            current,
            sel.start,
            sel.end,
            [],
          );
          commitSegmentsChange(nextSegments, caretOffset, caretOffset, true);
          return;
        }
        if (
          sel.start === sel.end &&
          getTokenKindBeforeOffset(current, sel.start) === 'quote'
        ) {
          event.preventDefault();
          pushUndoSnapshot(current, sel);
          const { segments: nextSegments, caretOffset } = replaceRangeInSegments(
            current,
            sel.start - 1,
            sel.start,
            [],
          );
          commitSegmentsChange(nextSegments, caretOffset, caretOffset, true);
          return;
        }
      }

      if (event.key === 'Delete') {
        if (sel.start !== sel.end && rangeOverlapsQuote(current, sel.start, sel.end)) {
          event.preventDefault();
          pushUndoSnapshot(current, sel);
          const { segments: nextSegments, caretOffset } = replaceRangeInSegments(
            current,
            sel.start,
            sel.end,
            [],
          );
          commitSegmentsChange(nextSegments, caretOffset, caretOffset, true);
          return;
        }
        if (
          sel.start === sel.end &&
          getTokenKindAfterOffset(current, sel.start) === 'quote'
        ) {
          event.preventDefault();
          pushUndoSnapshot(current, sel);
          const { segments: nextSegments, caretOffset } = replaceRangeInSegments(
            current,
            sel.start,
            sel.start + 1,
            [],
          );
          commitSegmentsChange(nextSegments, caretOffset, caretOffset, true);
          return;
        }
      }

      if (
        !mod &&
        !event.altKey &&
        event.key === 'ArrowLeft' &&
        (event.shiftKey
          ? getTokenKindBeforeOffset(current, sel.focus) === 'quote'
          : sel.start === sel.end && getTokenKindBeforeOffset(current, sel.start) === 'quote')
      ) {
        event.preventDefault();
        const nextFocus = Math.max(0, sel.focus - 1);
        const nextAnchor = event.shiftKey ? sel.anchor : nextFocus;
        writeLogicalSelectionToEditor(editor, nextAnchor, nextFocus);
        lastSelectionByChatRef.current[draftKeyRef.current] = {
          start: Math.min(nextAnchor, nextFocus),
          end: Math.max(nextAnchor, nextFocus),
          anchor: nextAnchor,
          focus: nextFocus,
        };
        return;
      }

      if (
        !mod &&
        !event.altKey &&
        event.key === 'ArrowRight' &&
        (event.shiftKey
          ? getTokenKindAfterOffset(current, sel.focus) === 'quote'
          : sel.start === sel.end && getTokenKindAfterOffset(current, sel.start) === 'quote')
      ) {
        event.preventDefault();
        const maxLen = getSegmentsLogicalLength(current);
        const nextFocus = Math.min(maxLen, sel.focus + 1);
        const nextAnchor = event.shiftKey ? sel.anchor : nextFocus;
        writeLogicalSelectionToEditor(editor, nextAnchor, nextFocus);
        lastSelectionByChatRef.current[draftKeyRef.current] = {
          start: Math.min(nextAnchor, nextFocus),
          end: Math.max(nextAnchor, nextFocus),
          anchor: nextAnchor,
          focus: nextFocus,
        };
      }
    };

    const handleOpenFilePicker = () => {
      const input = fileInputRef.current;
      if (!input) return;
      input.value = '';
      input.click();
    };

    const handleFileInputChange = (event: React.ChangeEvent<HTMLInputElement>) => {
      const input = event.currentTarget;
      const selected = input.files ? Array.from(input.files) : [];
      input.value = '';
      if (selected.length === 0) return;
      const { files, totalFileCount } = extractAttachmentFilesFromFileList(selected);
      onAddImages(files, totalFileCount);
    };

    const handleEditorPaste = (event: React.ClipboardEvent<HTMLDivElement>) => {
      const { files, totalFileCount } = extractAttachmentFilesFromDataTransfer(event.clipboardData);
      if (files.length > 0) {
        onAddImages(files, totalFileCount);
      } else if (totalFileCount > 0) {
        event.preventDefault();
        onAddImages(files, totalFileCount);
        return;
      }

      const rawSegments = event.clipboardData.getData(SEGMENT_CLIPBOARD_MIME);
      const parsedSegments = parseClipboardSegments(rawSegments);
      if (parsedSegments && parsedSegments.length > 0) {
        event.preventDefault();
        const current = draftRef.current;
        const sel = getActiveOrSavedSelection();
        pushUndoSnapshot(current, sel);
        const { segments: nextSegments, caretOffset } = replaceRangeInSegments(
          current,
          sel.start,
          sel.end,
          parsedSegments,
        );
        commitSegmentsChange(nextSegments, caretOffset, caretOffset, true);
        return;
      }

      const plainText = event.clipboardData.getData('text/plain');
      event.preventDefault();
      if (plainText) {
        const current = draftRef.current;
        const sel = getActiveOrSavedSelection();
        pushUndoSnapshot(current, sel);
        const { segments: nextSegments, caretOffset } = replaceRangeInSegments(
          current,
          sel.start,
          sel.end,
          [{ type: 'text', text: plainText }],
        );
        commitSegmentsChange(nextSegments, caretOffset, caretOffset, true);
      }
    };

    const handleEditorCopyOrCut = (
      event: React.ClipboardEvent<HTMLDivElement>,
      isCut: boolean,
    ) => {
      const editor = editorRef.current;
      if (!editor) return;
      const sel = readLogicalSelectionFromEditor(editor);
      if (!sel || sel.start === sel.end) return;

      const current = draftRef.current;
      const selected = sliceSegments(current, sel.start, sel.end);
      if (selected.length === 0) return;

      event.preventDefault();
      event.clipboardData.setData('text/plain', segmentsToClipboardText(selected));
      const wireCopy: MessageSegment[] = selected.map((s) =>
        s.type === 'quote'
          ? { type: 'quote', text: s.text }
          : { type: 'text', text: s.text },
      );
      event.clipboardData.setData(SEGMENT_CLIPBOARD_MIME, JSON.stringify(wireCopy));

      if (isCut) {
        pushUndoSnapshot(current, sel);
        const { segments: nextSegments, caretOffset } = replaceRangeInSegments(
          current,
          sel.start,
          sel.end,
          [],
        );
        commitSegmentsChange(nextSegments, caretOffset, caretOffset, true);
      }
    };

    const handleEditorMouseDown = (event: React.MouseEvent<HTMLDivElement>) => {
      const target = event.target;
      if (!(target instanceof HTMLElement)) return;
      if (target.closest('[data-quote-remove]')) {
        event.preventDefault();
        event.stopPropagation();
      }
    };

    const handleEditorClick = (event: React.MouseEvent<HTMLDivElement>) => {
      const target = event.target;
      if (!(target instanceof HTMLElement)) return;

      const removeEl = target.closest<HTMLElement>('[data-quote-remove]');
      if (removeEl) {
        event.preventDefault();
        event.stopPropagation();
        const quoteId = removeEl.dataset.quoteRemove;
        if (!quoteId) return;

        const current = draftRef.current;
        const sel = getActiveOrSavedSelection();
        pushUndoSnapshot(current, sel);

        // Find logical index of removed quote so caret lands cleanly near removal point.
        let removedAt = 0;
        for (const seg of current) {
          if (seg.type === 'quote') {
            if (seg.id === quoteId) break;
            removedAt += 1;
          } else {
            removedAt += seg.text.length;
          }
        }
        const nextSegments = removeQuoteById(current, quoteId);
        const nextCaret =
          sel.start > removedAt ? Math.max(removedAt, sel.start - 1) : sel.start;
        commitSegmentsChange(nextSegments, nextCaret, nextCaret, true);
        return;
      }

      const chipEl = target.closest<HTMLElement>('[data-quote-id]');
      if (chipEl) {
        const quoteId = chipEl.dataset.quoteId ?? '';
        const quoteText = chipEl.dataset.quoteText ?? '';
        if (!quoteId || !quoteText) return;
        setInspectedQuote((prev) =>
          prev?.id === quoteId ? null : { id: quoteId, text: quoteText },
        );
      }
    };

    const toggleMenu = (menu: Exclude<OpenMenu, null>) => {
      setModelSearch('');
      setOpenMenu((prev) => (prev === menu ? null : menu));
    };

    const reasoningLabel =
      REASONING_OPTIONS.find((opt) => opt.value === selectedReasoning)?.label ?? 'Off';

    const hasProviders = providers.length > 0;
    const providerLabel = selectedProvider
      ? selectedProvider.name
      : hasProviders
        ? 'Select provider'
        : 'No provider';

    const hasModelsForProvider = selectedProvider !== null && availableModels.length > 0;
    const modelLabel = !selectedProvider
      ? 'No model'
      : !hasModelsForProvider
        ? 'No models selected'
        : selectedModel || 'Select model';

    const modelWarning =
      selectedProvider !== null && (!hasModelsForProvider || !selectedModel);

    const placeholderText = !hasProviders
      ? 'Configure a provider in Settings to start chatting...'
      : 'Ask anything (/btw, /compact)';

    const safeContextLimit =
      contextWindow > 0 ? contextWindow : CONTEXT_WINDOW_LIMIT_TOKENS;
    const safeContextTokens = Math.max(0, Math.round(contextTokens || 0));
    const contextRatio = Math.max(
      0,
      Math.min(1, safeContextTokens / safeContextLimit),
    );
    const contextDashOffset = CONTEXT_RING_CIRCUMFERENCE * (1 - contextRatio);
    const contextLevel =
      contextRatio >= CONTEXT_DANGER_RATIO
        ? 'danger'
        : contextRatio >= CONTEXT_WARNING_RATIO
          ? 'warning'
          : 'normal';
    const contextLevelClass =
      contextLevel === 'danger'
        ? ' is-danger'
        : contextLevel === 'warning'
          ? ' is-warning'
          : '';
    const contextTooltipText = formatContextRingTooltip(
      safeContextTokens,
      safeContextLimit,
    );

    return (
      <div className="composer-wrap">
        {inspectedQuote && (
          <div
            ref={quotePreviewRef}
            className="quote-preview-popover composer-quote-preview"
            role="dialog"
            aria-label="Quoted excerpt"
          >
            <div className="quote-preview-header">
              <span className="quote-preview-title">
                <Quote size={12} aria-hidden="true" />
                <span>Quoted text</span>
              </span>
              <button
                type="button"
                className="quote-preview-close"
                onClick={() => setInspectedQuote(null)}
                aria-label="Close quote preview"
              >
                <X size={13} aria-hidden="true" />
              </button>
            </div>
            <div className="quote-preview-body">{inspectedQuote.text}</div>
          </div>
        )}

        <div className={`composer-box${isDraggingFiles ? ' drag-active' : ''}`}>
          {matchingSlashCommands.length > 0 && (
            <div className="composer-slash-popover" role="listbox" aria-label="Slash commands">
              {matchingSlashCommands.map((item, idx) => {
                const isSelected = idx === effectiveSlashIndex;
                return (
                  <button
                    key={item.command}
                    type="button"
                    role="option"
                    aria-selected={isSelected}
                    className={`composer-slash-item${isSelected ? ' selected active' : ''}`}
                    onMouseDown={(e) => e.preventDefault()}
                    onMouseEnter={() => setSlashSelectedIndex(idx)}
                    onClick={() => applySlashCompletion(item.command)}
                  >
                    <span className="composer-slash-cmd">{item.command}</span>
                    <span className="composer-slash-desc">{item.description}</span>
                  </button>
                );
              })}
            </div>
          )}
          {images.length > 0 && (
            <div className="composer-attachments" aria-label="Attached files">
              {images.map((img, idx) => {
                if (img.mimeType.startsWith('image/')) {
                  return (
                    <div key={img.id} className="composer-thumb">
                      <button
                        type="button"
                        className="composer-thumb-preview"
                        onClick={() => onPreviewImage(idx)}
                        title={img.filename}
                        aria-label={`Preview ${img.filename}`}
                      >
                        <img src={img.previewUrl} alt={img.filename} />
                      </button>
                      <button
                        type="button"
                        className="composer-thumb-remove"
                        onClick={(e) => {
                          e.stopPropagation();
                          onRemoveImage(img.id);
                        }}
                        title={`Remove ${img.filename}`}
                        aria-label={`Remove ${img.filename}`}
                      >
                        <X size={11} strokeWidth={2.4} aria-hidden="true" />
                      </button>
                    </div>
                  );
                }

                if (img.mimeType.startsWith('video/')) {
                  return (
                    <div key={img.id} className="composer-thumb composer-thumb-video">
                      <button
                        type="button"
                        className="composer-thumb-preview composer-thumb-preview-video"
                        onClick={() => onPreviewImage(idx)}
                        title={img.filename}
                        aria-label={`Preview ${img.filename}`}
                      >
                        <video
                          src={img.previewUrl}
                          muted
                          preload="metadata"
                          playsInline
                        />
                        <span className="composer-thumb-play" aria-hidden="true">
                          <Play size={11} fill="currentColor" />
                        </span>
                        <span className="composer-thumb-name">{img.filename}</span>
                      </button>
                      <button
                        type="button"
                        className="composer-thumb-remove"
                        onClick={(e) => {
                          e.stopPropagation();
                          onRemoveImage(img.id);
                        }}
                        title={`Remove ${img.filename}`}
                        aria-label={`Remove ${img.filename}`}
                      >
                        <X size={11} strokeWidth={2.4} aria-hidden="true" />
                      </button>
                    </div>
                  );
                }

                const isAudio = img.mimeType.startsWith('audio/');
                const isPdf = img.mimeType === 'application/pdf';
                return (
                  <div key={img.id} className="composer-file-chip">
                    {isAudio ? (
                      <button
                        type="button"
                        className="composer-file-chip-main"
                        onClick={() => onPreviewImage(idx)}
                        title={img.filename}
                        aria-label={`Preview ${img.filename}`}
                      >
                        <Volume2 size={13} aria-hidden="true" />
                        <span className="composer-file-chip-name">{img.filename}</span>
                      </button>
                    ) : (
                      <div className="composer-file-chip-main" title={img.filename}>
                        <FileText size={13} aria-hidden="true" />
                        <span className="composer-file-chip-name">{img.filename}</span>
                        {isPdf && <span className="media-pdf-tag">PDF</span>}
                      </div>
                    )}
                    <button
                      type="button"
                      className="composer-file-chip-remove"
                      onClick={(e) => {
                        e.stopPropagation();
                        onRemoveImage(img.id);
                      }}
                      title={`Remove ${img.filename}`}
                      aria-label={`Remove ${img.filename}`}
                    >
                      <X size={11} strokeWidth={2.4} aria-hidden="true" />
                    </button>
                  </div>
                );
              })}
            </div>
          )}

          <div className="composer-editor-wrap">
            {!hasVisualContent && (
              <div className="composer-placeholder" aria-hidden="true">
                {placeholderText}
              </div>
            )}
            <div
              ref={editorRef}
              className="composer-editor"
              contentEditable
              suppressContentEditableWarning
              role="textbox"
              aria-multiline="true"
              aria-label="Message input"
              spellCheck
              onInput={() => {
                if (!isComposingRef.current) {
                  syncFromDomInput();
                }
              }}
              onCompositionStart={() => {
                isComposingRef.current = true;
              }}
              onCompositionEnd={() => {
                isComposingRef.current = false;
                syncFromDomInput();
              }}
              onKeyDown={handleEditorKeyDown}
              onPaste={handleEditorPaste}
              onCopy={(e) => handleEditorCopyOrCut(e, false)}
              onCut={(e) => handleEditorCopyOrCut(e, true)}
              onMouseDown={handleEditorMouseDown}
              onClick={handleEditorClick}
              onKeyUp={() => {
                const editor = editorRef.current;
                if (!editor || document.activeElement !== editor) return;
                const live = readLogicalSelectionFromEditor(editor);
                if (live) {
                  lastSelectionByChatRef.current[draftKeyRef.current] = live;
                }
              }}
              onMouseUp={() => {
                const editor = editorRef.current;
                if (!editor || document.activeElement !== editor) return;
                const live = readLogicalSelectionFromEditor(editor);
                if (live) {
                  lastSelectionByChatRef.current[draftKeyRef.current] = live;
                }
              }}
            />
          </div>

          <div className="composer-controls">
            <div className="composer-selectors" ref={selectorsRef}>
              {/* Provider Dropdown */}
              <div className="dropdown dropdown-provider">
                <button
                  type="button"
                  className={`dropdown-trigger${openMenu === 'provider' ? ' open' : ''}${
                    !hasProviders || !selectedProvider ? ' warning' : ''
                  }`}
                  onClick={() => toggleMenu('provider')}
                  aria-expanded={openMenu === 'provider'}
                  aria-haspopup="listbox"
                  title="Select provider"
                >
                  <Server size={14} aria-hidden="true" />
                  <span className="dropdown-label">{providerLabel}</span>
                  <ChevronUp size={13} aria-hidden="true" />
                </button>

                {openMenu === 'provider' && (
                  <div className="dropdown-menu" role="listbox" aria-label="Providers">
                    {!hasProviders ? (
                      <div className="dropdown-items">
                        <div className="dropdown-empty">No providers configured yet.</div>
                        <button
                          type="button"
                          className="dropdown-item"
                          onClick={() => {
                            setOpenMenu(null);
                            onOpenSettings();
                          }}
                        >
                          <span>Open Settings</span>
                        </button>
                      </div>
                    ) : (
                      <div className="dropdown-items">
                        {providers.map((provider) => {
                          const isSelected = provider.id === selectedProviderId;
                          return (
                            <button
                              key={provider.id}
                              type="button"
                              role="option"
                              aria-selected={isSelected}
                              className={`dropdown-item${isSelected ? ' selected' : ''}`}
                              onClick={() => {
                                onSelectProvider(provider.id);
                                setOpenMenu(null);
                              }}
                            >
                              <span className="dropdown-label">{provider.name}</span>
                              {isSelected && <Check size={14} aria-hidden="true" />}
                            </button>
                          );
                        })}
                      </div>
                    )}
                  </div>
                )}
              </div>

              {/* Model Dropdown */}
              <div className="dropdown dropdown-model">
                <button
                  type="button"
                  className={`dropdown-trigger${openMenu === 'model' ? ' open' : ''}${
                    modelWarning ? ' warning' : ''
                  }`}
                  onClick={() => toggleMenu('model')}
                  disabled={!selectedProvider}
                  aria-expanded={openMenu === 'model'}
                  aria-haspopup="listbox"
                  title="Select model"
                >
                  {modelWarning ? (
                    <AlertTriangle size={14} aria-hidden="true" />
                  ) : (
                    <Cpu size={14} aria-hidden="true" />
                  )}
                  <span className="dropdown-label">{modelLabel}</span>
                  <ChevronUp size={13} aria-hidden="true" />
                </button>

                {openMenu === 'model' && selectedProvider && (
                  <div className="dropdown-menu" role="listbox" aria-label="Models">
                    {!hasModelsForProvider ? (
                      <div className="dropdown-items">
                        <div className="dropdown-empty">
                          No models selected for {selectedProvider.name}.
                        </div>
                        <button
                          type="button"
                          className="dropdown-item"
                          onClick={() => {
                            setOpenMenu(null);
                            onOpenSettings();
                          }}
                        >
                          <span>Configure models in Settings</span>
                        </button>
                      </div>
                    ) : (
                      <>
                        {showModelSearch && (
                          <input
                            ref={modelSearchInputRef}
                            type="text"
                            className="dropdown-search"
                            value={modelSearch}
                            onChange={(e) => setModelSearch(e.target.value)}
                            placeholder="Search models..."
                            aria-label="Search models"
                          />
                        )}
                        <div className="dropdown-items">
                          {filteredModels.length === 0 ? (
                            <div className="dropdown-empty">No matching models</div>
                          ) : (
                            filteredModels.map((modelId) => {
                              const isSelected = modelId === selectedModel;
                              return (
                                <button
                                  key={modelId}
                                  type="button"
                                  role="option"
                                  aria-selected={isSelected}
                                  className={`dropdown-item${isSelected ? ' selected' : ''}`}
                                  onClick={() => {
                                    onSelectModel(modelId);
                                    setOpenMenu(null);
                                  }}
                                >
                                  <span className="dropdown-label" title={modelId}>
                                    {modelId}
                                  </span>
                                  {isSelected && <Check size={14} aria-hidden="true" />}
                                </button>
                              );
                            })
                          )}
                        </div>
                      </>
                    )}
                  </div>
                )}
              </div>

              {/* Reasoning Dropdown */}
              <div className="dropdown dropdown-reasoning">
                <button
                  type="button"
                  className={`dropdown-trigger${openMenu === 'reasoning' ? ' open' : ''}`}
                  onClick={() => toggleMenu('reasoning')}
                  aria-expanded={openMenu === 'reasoning'}
                  aria-haspopup="listbox"
                  title="Reasoning effort"
                >
                  <BrainCircuit size={14} aria-hidden="true" />
                  <span className="dropdown-label">
                    <span className="composer-reasoning-prefix">Reasoning: </span>
                    {reasoningLabel}
                  </span>
                  <ChevronUp size={13} aria-hidden="true" />
                </button>

                {openMenu === 'reasoning' && (
                  <div className="dropdown-menu" role="listbox" aria-label="Reasoning level">
                    <div className="dropdown-items">
                      {REASONING_OPTIONS.map((option) => {
                        const isSelected = option.value === selectedReasoning;
                        return (
                          <button
                            key={option.value}
                            type="button"
                            role="option"
                            aria-selected={isSelected}
                            className={`dropdown-item${isSelected ? ' selected' : ''}`}
                            onClick={() => {
                              onSelectReasoning(option.value);
                              setOpenMenu(null);
                            }}
                          >
                            <span>{option.label}</span>
                            {isSelected && <Check size={14} aria-hidden="true" />}
                          </button>
                        );
                      })}
                    </div>
                  </div>
                )}
              </div>
            </div>

            <div className="composer-actions">
              <div
                className={`context-ring-wrap${contextLevelClass}`}
                data-level={contextLevel}
                aria-label={`Context usage: ${contextTooltipText}`}
              >
                <svg className="context-ring-svg" viewBox="0 0 20 20" aria-hidden="true">
                  <circle
                    className="context-ring-track"
                    cx="10"
                    cy="10"
                    r={CONTEXT_RING_RADIUS}
                  />
                  <circle
                    className={`context-ring-fill${contextLevelClass}`}
                    cx="10"
                    cy="10"
                    r={CONTEXT_RING_RADIUS}
                    strokeDasharray={CONTEXT_RING_CIRCUMFERENCE}
                    strokeDashoffset={contextDashOffset}
                  />
                </svg>
                <div className="context-ring-tooltip" role="tooltip">
                  {contextTooltipText}
                </div>
              </div>

              <input
                ref={fileInputRef}
                type="file"
                className="composer-file-input"
                accept={ATTACHMENT_FILE_INPUT_ACCEPT}
                multiple
                tabIndex={-1}
                aria-hidden="true"
                onChange={handleFileInputChange}
              />

              <button
                type="button"
                className="attach-btn"
                onMouseDown={(e) => e.preventDefault()}
                onClick={handleOpenFilePicker}
                title="Attach photo or file"
                aria-label="Attach photo or file"
              >
                <Paperclip size={15} aria-hidden="true" />
              </button>

              {micState === 'recording' ? (
                <div className="mic-recording-pill" role="group" aria-label="Voice recording">
                  <button
                    type="button"
                    className="mic-cancel-btn"
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={() => void handleCancelRecording()}
                    title="Cancel recording"
                    aria-label="Cancel recording"
                  >
                    <X size={13} aria-hidden="true" />
                  </button>
                  <span className="mic-recording-dot" aria-hidden="true" />
                  <span className="mic-recording-timer tabular-nums">
                    {formatRecordingDuration(recordingElapsedMs)}
                  </span>
                  <button
                    type="button"
                    className="mic-stop-btn"
                    onMouseDown={(e) => e.preventDefault()}
                    onClick={() => void handleStopRecording()}
                    title="Stop recording"
                    aria-label="Stop recording"
                  >
                    <Square size={10} fill="currentColor" aria-hidden="true" />
                  </button>
                </div>
              ) : micState === 'transcribing' ? (
                <button
                  type="button"
                  className="mic-btn transcribing"
                  onMouseDown={(e) => e.preventDefault()}
                  disabled
                  title="Transcribing..."
                  aria-label="Transcribing..."
                >
                  <Loader2 size={15} className="spin" aria-hidden="true" />
                </button>
              ) : (
                <button
                  type="button"
                  className="mic-btn"
                  onMouseDown={(e) => e.preventDefault()}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter') {
                      e.preventDefault();
                      e.stopPropagation();
                    }
                  }}
                  onClick={() => void handleStartRecording()}
                  disabled={effectiveOtherComposerMicBusy}
                  title={effectiveOtherComposerMicBusy ? 'Microphone in use' : 'Voice input'}
                  aria-label="Voice input"
                >
                  <Mic size={15} aria-hidden="true" />
                </button>
              )}

              {showStopButton ? (
                <button
                  type="button"
                  className="stop-btn"
                  onClick={onStop}
                  title="Stop generation"
                  aria-label="Stop generation"
                >
                  <Square size={14} fill="currentColor" aria-hidden="true" />
                </button>
              ) : (
                <button
                  type="button"
                  className="send-btn"
                  onMouseDown={(e) => e.preventDefault()}
                  onClick={() => handleTriggerSend()}
                  disabled={!canSend}
                  title="Send message"
                  aria-label="Send message"
                >
                  <ArrowUp size={16} strokeWidth={2.2} aria-hidden="true" />
                </button>
              )}
            </div>
          </div>

          {micError && (
            <div className="composer-mic-error" role="status" aria-live="polite">
              <AlertTriangle size={12} aria-hidden="true" />
              <span className="composer-mic-error-text">{micError}</span>
              <button
                type="button"
                className="composer-mic-error-close"
                onMouseDown={(e) => e.preventDefault()}
                onClick={() => setMicError(null)}
                title="Dismiss"
                aria-label="Dismiss"
              >
                <X size={12} aria-hidden="true" />
              </button>
            </div>
          )}
        </div>
      </div>
    );
  }),
);
