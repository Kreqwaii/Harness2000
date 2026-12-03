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
  type ReactNode,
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
  Lock,
  Mic,
  Paperclip,
  Play,
  Quote,
  Server,
  Shield,
  Sparkles,
  Square,
  Volume2,
  X,
} from 'lucide-react';
import { harnessActions, useStoreSelector, type HarnessState } from '../state/store';
import {
  formatOtherMicBusyTitle,
  isVoiceSessionOwner,
  NEW_CHAT_STT_OWNER_KEY,
  resolveVoiceOwnerLabel,
  useVoiceSession,
  voiceSessionActions,
  type VoicePhase,
  type VoiceSurface,
  type VoiceTarget,
} from '../state/voiceSession';
import {
  CONTEXT_WINDOW_LIMIT_TOKENS,
  type AccessMode,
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

export interface ComposerHandle {
  insertQuote: (text: string) => void;
  focus: () => void;
}

export interface ComposerProps {
  draftKey: string;
  chatId?: string | null;
  projectId?: string | null;
  btwSourceChatId?: string | null;
  surface?: VoiceSurface;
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
  selectedAccessMode?: AccessMode;
  onSelectProvider: (providerId: string) => void;
  onSelectModel: (model: string) => void;
  onSelectReasoning: (reasoning: ReasoningLevel) => void;
  onSelectAccessMode?: (mode: AccessMode) => void;
  onOpenSettings: () => void;
  focusTrigger: number;
  contextTokens?: number;
  contextWindow?: number;
  isRemote?: boolean;
  useBrowserMic?: boolean;
  prompterEnabled?: boolean;
  prompterHasMessages?: boolean;
  prompterHasValidModel?: boolean;
  isPrompterGenerating?: boolean;
  onTogglePrompter?: () => void;
  onStopPrompter?: () => void;
  prompterPanel?: ReactNode;
}

interface SlashCommandOption {
  command: '/btw' | '/compact';
  description: string;
}

const SLASH_COMMANDS: readonly SlashCommandOption[] = [
  { command: '/btw', description: 'Side Chat' },
  { command: '/compact', description: 'Compact (<focus> prompt)' },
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

type OpenMenu = 'provider' | 'model' | 'reasoning' | 'access' | null;

let gComposerInstanceSeq = 0;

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
const MOBILE_DEVICE_UA_RE = /Android|webOS|iPhone|iPad|iPod|BlackBerry|IEMobile|Opera Mini/i;

function isMobileTouchDevice(): boolean {
  if (typeof navigator !== 'undefined' && MOBILE_DEVICE_UA_RE.test(navigator.userAgent)) {
    return true;
  }
  if (typeof window !== 'undefined' && typeof window.matchMedia === 'function') {
    // Touch-first devices (including iPadOS with desktop UA) expose a coarse primary pointer without hover.
    return (
      window.matchMedia('(pointer: coarse)').matches &&
      window.matchMedia('(hover: none)').matches
    );
  }
  return false;
}

const REASONING_OPTIONS: ReadonlyArray<{ value: ReasoningLevel; label: string }> = [
  { value: 'off', label: 'Off' },
  { value: 'low', label: 'Low' },
  { value: 'medium', label: 'Medium' },
  { value: 'high', label: 'High' },
  { value: 'max', label: 'Max' },
];

const ACCESS_MODE_OPTIONS: ReadonlyArray<{
  value: AccessMode;
  label: string;
  description: string;
}> = [
  { value: 'all', label: 'All', description: 'Full tools and terminal' },
  { value: 'read_only', label: 'Read Only', description: 'Read only, approve commands' },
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
      chatId,
      projectId = null,
      btwSourceChatId,
      surface = 'main',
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
      selectedAccessMode = 'all',
      onSelectProvider,
      onSelectModel,
      onSelectReasoning,
      onSelectAccessMode,
      onOpenSettings,
      focusTrigger,
      contextTokens = 0,
      contextWindow = CONTEXT_WINDOW_LIMIT_TOKENS,
      isRemote = false,
      useBrowserMic = false,
      prompterEnabled = false,
      prompterHasMessages = false,
      prompterHasValidModel,
      isPrompterGenerating = false,
      onTogglePrompter,
      onStopPrompter,
      prompterPanel,
    },
    ref,
  ) {
    const [openMenu, setOpenMenu] = useState<OpenMenu>(null);
    const [modelSearch, setModelSearch] = useState('');
    const [inspectedQuote, setInspectedQuote] = useState<InspectedQuote | null>(null);
    const [recordingElapsedMs, setRecordingElapsedMs] = useState(0);

    const instanceIdRef = useRef<number>(0);
    if (instanceIdRef.current === 0) {
      instanceIdRef.current = ++gComposerInstanceSeq;
    }
    const nativeSttSnapshot = useStoreSelector((s) => s.nativeSttSnapshot);
    const voiceSession = useVoiceSession();

    const editorRef = useRef<HTMLDivElement | null>(null);
    const selectorsRef = useRef<HTMLDivElement | null>(null);
    const quotePreviewRef = useRef<HTMLDivElement | null>(null);
    const modelSearchInputRef = useRef<HTMLInputElement | null>(null);
    const fileInputRef = useRef<HTMLInputElement | null>(null);
    const shouldUseBrowserMic =
      useBrowserMic ||
      isRemote ||
      (typeof window !== 'undefined' &&
        window.location.hostname !== 'localhost' &&
        window.location.hostname !== '127.0.0.1' &&
        window.location.hostname !== '[::1]');
    const resolvedChatId = chatId !== undefined ? chatId : draftKey || null;
    const resolvedProjectId = projectId ?? null;
    const resolvedBtwSourceChatId =
      btwSourceChatId !== undefined ? btwSourceChatId : resolvedChatId;
    const sttOwnerKey = draftKey || NEW_CHAT_STT_OWNER_KEY;
    const isVoiceOwner = isVoiceSessionOwner(
      voiceSession,
      draftKey,
      resolvedProjectId,
      surface,
    );
    const micState: VoicePhase = isVoiceOwner ? voiceSession.phase : 'idle';
    const micError =
      voiceSession.error && voiceSession.error.draftKey === draftKey
        ? voiceSession.error.message
        : null;
    const otherSessionMicBusy = voiceSession.phase !== 'idle' && !isVoiceOwner;
    const otherBackendMicBusy =
      !shouldUseBrowserMic &&
      micState === 'idle' &&
      Boolean(
        (nativeSttSnapshot?.status.recording || nativeSttSnapshot?.status.transcribing) &&
          nativeSttSnapshot.status.owner_key &&
          nativeSttSnapshot.status.owner_key !== sttOwnerKey,
      );
    const effectiveOtherComposerMicBusy = otherSessionMicBusy || otherBackendMicBusy;
    const busyVoiceOwnerKey = otherSessionMicBusy
      ? voiceSession.ownerSttKey
      : otherBackendMicBusy
        ? (nativeSttSnapshot?.status.owner_key ?? null)
        : null;
    const busyVoiceOwnerProjectId = otherSessionMicBusy
      ? voiceSession.ownerProjectId
      : null;
    const selectOtherVoiceOwnerLabel = useCallback(
      (s: HarnessState) =>
        resolveVoiceOwnerLabel(s, busyVoiceOwnerKey, busyVoiceOwnerProjectId),
      [busyVoiceOwnerKey, busyVoiceOwnerProjectId],
    );
    const otherVoiceOwnerLabel = useStoreSelector(selectOtherVoiceOwnerLabel);
    const isOtherVoiceTranscribing = otherSessionMicBusy
      ? voiceSession.phase === 'transcribing'
      : Boolean(nativeSttSnapshot?.status.transcribing);
    const otherMicBusyTitle = formatOtherMicBusyTitle(
      isOtherVoiceTranscribing,
      otherVoiceOwnerLabel,
    );
    const selectedProvider = useMemo(
      () => providers.find((p) => p.id === selectedProviderId) ?? null,
      [providers, selectedProviderId],
    );
    const hasValidModel = selectedProvider !== null && selectedModel.trim().length > 0;
    const effectiveHasValidModel = prompterEnabled
      ? (prompterHasValidModel ?? hasValidModel)
      : hasValidModel;
    const micStateRef = useRef<VoicePhase>(micState);
    micStateRef.current = micState;
    const voiceTargetMetaRef = useRef({
      draftKey,
      sttOwnerKey,
      chatId: resolvedChatId,
      btwSourceChatId: resolvedBtwSourceChatId,
      projectId: resolvedProjectId,
      surface,
      selectedProviderId,
      selectedModel,
      selectedReasoning,
      selectedAccessMode,
      hasValidModel: effectiveHasValidModel,
      prompterEnabled: Boolean(prompterEnabled),
    });
    voiceTargetMetaRef.current = {
      draftKey,
      sttOwnerKey,
      chatId: resolvedChatId,
      btwSourceChatId: resolvedBtwSourceChatId,
      projectId: resolvedProjectId,
      surface,
      selectedProviderId,
      selectedModel,
      selectedReasoning,
      selectedAccessMode,
      hasValidModel: effectiveHasValidModel,
      prompterEnabled: Boolean(prompterEnabled),
    };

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

    const buildVoiceTarget = useCallback(
      (selectionOverride?: SavedRange | null): VoiceTarget => {
        const meta = voiceTargetMetaRef.current;
        return {
          draftKey: meta.draftKey,
          sttOwnerKey: meta.sttOwnerKey,
          chatId: meta.chatId,
          btwSourceChatId: meta.btwSourceChatId,
          projectId: meta.projectId,
          surface: meta.surface,
          config: {
            provider_id: meta.selectedProviderId,
            model: meta.selectedModel,
            reasoning: meta.selectedReasoning,
            access_mode: meta.selectedAccessMode,
            project_id: meta.projectId,
          },
          hasValidModel: meta.hasValidModel,
          prompterEnabled: meta.prompterEnabled,
          selection:
            selectionOverride !== undefined
              ? selectionOverride
              : getActiveOrSavedSelection(),
        };
      },
      [getActiveOrSavedSelection],
    );

    const handleStartRecording = useCallback(async () => {
      if (micStateRef.current !== 'idle' || effectiveOtherComposerMicBusy) {
        return;
      }
      const sel = getActiveOrSavedSelection();
      if (editorRef.current && document.activeElement !== editorRef.current) {
        focusEditorAtEnd();
      }
      await voiceSessionActions.startRecording(
        buildVoiceTarget(sel),
        shouldUseBrowserMic,
      );
    }, [
      buildVoiceTarget,
      effectiveOtherComposerMicBusy,
      focusEditorAtEnd,
      getActiveOrSavedSelection,
      shouldUseBrowserMic,
    ]);

    const handleStopRecording = useCallback(
      async (sendAfter = false) => {
        if (micStateRef.current !== 'recording' && micStateRef.current !== 'transcribing') {
          return;
        }
        await voiceSessionActions.stopRecording(buildVoiceTarget(), sendAfter);
      },
      [buildVoiceTarget],
    );

    const handleCancelRecording = useCallback(async () => {
      if (micStateRef.current !== 'recording') return;
      await voiceSessionActions.cancelRecording(buildVoiceTarget(null));
    }, [buildVoiceTarget]);

    useImperativeHandle(
      ref,
      () => ({
        insertQuote: insertQuoteAtCursor,
        focus: focusEditorAtEnd,
      }),
      [insertQuoteAtCursor, focusEditorAtEnd],
    );

    useEffect(() => {
      const instanceId = instanceIdRef.current;
      return voiceSessionActions.registerComposerBridge(instanceId, {
        getTargetIdentity: () => ({
          draftKey: voiceTargetMetaRef.current.draftKey,
          projectId: voiceTargetMetaRef.current.projectId,
          surface: voiceTargetMetaRef.current.surface,
        }),
        getLiveSelection: () => getActiveOrSavedSelection(),
        onVoiceTextInserted: (
          targetKey,
          prevSegments,
          prevSelection,
          nextSegments,
          caretOffset,
        ) => {
          if (draftKeyRef.current !== targetKey) {
            harnessActions.setComposerDraft(targetKey, nextSegments);
            return;
          }
          pushUndoSnapshot(prevSegments, prevSelection);
          draftRef.current = nextSegments;
          commitSegmentsChange(nextSegments, caretOffset, caretOffset, true);
        },
      });
    }, [commitSegmentsChange, getActiveOrSavedSelection, pushUndoSnapshot]);

    useEffect(() => {
      if (micState !== 'recording') {
        setRecordingElapsedMs(0);
        return;
      }
      const startedAt = voiceSession.startedAtMs;
      const updateElapsed = () => {
        setRecordingElapsedMs(Math.max(0, Date.now() - startedAt));
      };
      updateElapsed();
      const intervalId = window.setInterval(updateElapsed, 100);
      return () => window.clearInterval(intervalId);
    }, [micState, voiceSession.startedAtMs]);

    useEffect(() => {
      if (shouldUseBrowserMic) return;
      harnessActions.refreshNativeSttStatus();
    }, [shouldUseBrowserMic]);

    useEffect(() => {
      voiceSessionActions.syncNativeSttSnapshot(
        nativeSttSnapshot,
        buildVoiceTarget(null),
        shouldUseBrowserMic,
      );
    }, [
      sttOwnerKey,
      resolvedProjectId,
      surface,
      nativeSttSnapshot,
      shouldUseBrowserMic,
      buildVoiceTarget,
    ]);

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
      setInspectedQuote(null);
      const remoteCaret = voiceSessionActions.consumeRemoteCaretOffset(draftKey);
      if (remoteCaret !== null) {
        const len = getSegmentsLogicalLength(draftRef.current);
        const clamped = Math.max(0, Math.min(len, remoteCaret));
        lastSelectionByChatRef.current[draftKey] = {
          start: clamped,
          end: clamped,
          anchor: clamped,
          focus: clamped,
        };
      }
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
    const effectiveIsGenerating = prompterEnabled ? Boolean(isPrompterGenerating) : isGenerating;
    const hasSendableInput = prompterEnabled
      ? hasSendableDraftContent(draft) || (!prompterHasMessages && images.length > 0)
      : hasSendableDraftContent(draft) || images.length > 0;
    const canSend =
      (hasSendableInput || micState === 'recording' || micState === 'transcribing') &&
      effectiveHasValidModel;
    const showStopButton = effectiveIsGenerating && !hasSendableInput && micState === 'idle';

    const handleTriggerSend = useCallback(() => {
      if (micStateRef.current === 'recording' || micStateRef.current === 'transcribing') {
        void handleStopRecording(true);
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
          target instanceof HTMLTextAreaElement ||
          (target instanceof HTMLElement &&
            target.isContentEditable &&
            editorRef.current !== null &&
            !editorRef.current.contains(target))
        ) {
          return;
        }
        if (
          !isMobileTouchDevice() &&
          e.key === 'Enter' &&
          !e.shiftKey &&
          !e.ctrlKey &&
          !e.altKey &&
          !e.metaKey
        ) {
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
        if (event.shiftKey || isMobileTouchDevice()) {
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
    const isReadOnlyAccess = selectedAccessMode === 'read_only';
    const accessLabel = isReadOnlyAccess ? 'Read Only' : 'All';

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
      : prompterEnabled
        ? prompterHasMessages
          ? 'Reply to Prompter or request edits...'
          : 'Describe your task for Prompter...'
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

        {prompterPanel}

        <div
          className={`composer-box${isDraggingFiles ? ' drag-active' : ''}${
            prompterEnabled ? ' prompter-active' : ''
          }`}
        >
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
              enterKeyHint="enter"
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

              {/* Access Mode Dropdown */}
              <div className="dropdown dropdown-access">
                <button
                  type="button"
                  className={`dropdown-trigger${openMenu === 'access' ? ' open' : ''}${
                    isReadOnlyAccess ? ' access-readonly' : ''
                  }`}
                  onClick={() => toggleMenu('access')}
                  aria-expanded={openMenu === 'access'}
                  aria-haspopup="listbox"
                  title={
                    isReadOnlyAccess
                      ? 'Access mode: Read Only (approve terminal commands)'
                      : 'Access mode: All (full access)'
                  }
                >
                  {isReadOnlyAccess ? (
                    <Lock size={13} aria-hidden="true" />
                  ) : (
                    <Shield size={13} aria-hidden="true" />
                  )}
                  <span className="dropdown-label">{accessLabel}</span>
                  <ChevronUp size={13} aria-hidden="true" />
                </button>

                {openMenu === 'access' && (
                  <div className="dropdown-menu" role="listbox" aria-label="Access mode">
                    <div className="dropdown-items">
                      {ACCESS_MODE_OPTIONS.map((option) => {
                        const isSelected = option.value === selectedAccessMode;
                        return (
                          <button
                            key={option.value}
                            type="button"
                            role="option"
                            aria-selected={isSelected}
                            className={`dropdown-item${isSelected ? ' selected' : ''}`}
                            onClick={() => {
                              onSelectAccessMode?.(option.value);
                              setOpenMenu(null);
                            }}
                          >
                            <span className="dropdown-item-col">
                              <span className="dropdown-item-title">
                                {option.value === 'read_only' ? (
                                  <Lock size={13} aria-hidden="true" />
                                ) : (
                                  <Shield size={13} aria-hidden="true" />
                                )}
                                <span>{option.label}</span>
                              </span>
                              <span className="dropdown-item-desc">{option.description}</span>
                            </span>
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

              {onTogglePrompter && (
                <button
                  type="button"
                  className={prompterEnabled ? 'prompter-toggle-btn active' : 'prompter-toggle-btn'}
                  onMouseDown={(e) => e.preventDefault()}
                  onClick={onTogglePrompter}
                  aria-pressed={Boolean(prompterEnabled)}
                  title="Prompter mode (refine prompt before sending)"
                  aria-label="Toggle Prompter Mode"
                >
                  <Sparkles size={14} aria-hidden="true" />
                </button>
              )}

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
                  title={effectiveOtherComposerMicBusy ? otherMicBusyTitle : 'Voice input'}
                  aria-label="Voice input"
                >
                  <Mic size={15} aria-hidden="true" />
                </button>
              )}

              {showStopButton ? (
                <button
                  type="button"
                  className="stop-btn"
                  onClick={prompterEnabled ? () => onStopPrompter?.() : onStop}
                  title={prompterEnabled ? 'Stop prompter' : 'Stop generation'}
                  aria-label={prompterEnabled ? 'Stop prompter' : 'Stop generation'}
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
                  title={prompterEnabled ? 'Send to Prompter' : 'Send message'}
                  aria-label={prompterEnabled ? 'Send to Prompter' : 'Send message'}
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
                onClick={() => voiceSessionActions.clearError(draftKey)}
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
