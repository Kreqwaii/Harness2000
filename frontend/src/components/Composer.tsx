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
  Quote,
  Server,
  Square,
  X,
} from 'lucide-react';
import type {
  ComposerImage,
  ComposerSegment,
  MessageSegment,
  Provider,
  ReasoningLevel,
} from '../types';
import { extractImageFilesFromDataTransfer } from '../utils/images';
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
  draft: ComposerSegment[];
  images: ComposerImage[];
  isDraggingFiles?: boolean;
  onDraftChange: (segments: ComposerSegment[]) => void;
  onAddImages: (files: File[], totalDroppedCount?: number) => void;
  onRemoveImage: (imageId: string) => void;
  onPreviewImage: (index: number) => void;
  onSend: () => void;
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

const MODEL_SEARCH_THRESHOLD = 6;
const MAX_UNDO_HISTORY = 100;
const TYPING_UNDO_GROUP_MS = 650;
const SEGMENT_CLIPBOARD_MIME = 'application/x-harness2000-segments';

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
    },
    ref,
  ) {
    const [openMenu, setOpenMenu] = useState<OpenMenu>(null);
    const [modelSearch, setModelSearch] = useState('');
    const [inspectedQuote, setInspectedQuote] = useState<InspectedQuote | null>(null);

    const editorRef = useRef<HTMLDivElement | null>(null);
    const selectorsRef = useRef<HTMLDivElement | null>(null);
    const quotePreviewRef = useRef<HTMLDivElement | null>(null);
    const modelSearchInputRef = useRef<HTMLInputElement | null>(null);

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

    useImperativeHandle(
      ref,
      () => ({
        insertQuote: insertQuoteAtCursor,
        focus: focusEditorAtEnd,
      }),
      [insertQuoteAtCursor, focusEditorAtEnd],
    );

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

    const selectedProvider = useMemo(
      () => providers.find((p) => p.id === selectedProviderId) ?? null,
      [providers, selectedProviderId],
    );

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
      hasSendableInput &&
      selectedProvider !== null &&
      selectedModel.trim().length > 0;
    const showStopButton = isGenerating && !hasSendableInput;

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

    const showBtwSlashHint =
      draft.length === 1 &&
      draft[0].type === 'text' &&
      /^\/[a-z]*$/i.test(draft[0].text.trimStart()) &&
      '/btw'.startsWith(draft[0].text.trimStart().toLowerCase()) &&
      draft[0].text.trimStart().toLowerCase() !== '/btw';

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

      if (event.key === 'Tab' && showBtwSlashHint) {
        event.preventDefault();
        const completed: ComposerSegment[] = [{ type: 'text', text: '/btw ' }];
        commitSegmentsChange(completed, 5, 5, true);
        return;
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
        if (canSend) {
          onSend();
        }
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

    const handleEditorPaste = (event: React.ClipboardEvent<HTMLDivElement>) => {
      const { imageFiles } = extractImageFilesFromDataTransfer(event.clipboardData);
      if (imageFiles.length > 0) {
        onAddImages(imageFiles);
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
      : 'Ask anything (/btw for side chat)';

    const applyBtwSlashCompletion = () => {
      const completed: ComposerSegment[] = [{ type: 'text', text: '/btw ' }];
      commitSegmentsChange(completed, 5, 5, true);
      editorRef.current?.focus();
    };

    return (
      <div className="composer-wrap">
        {showBtwSlashHint && (
          <div className="composer-slash-popover" role="listbox" aria-label="Slash commands">
            <button
              type="button"
              className="composer-slash-item"
              onMouseDown={(e) => e.preventDefault()}
              onClick={applyBtwSlashCompletion}
            >
              <span className="composer-slash-cmd">/btw</span>
              <span className="composer-slash-desc">Side Chat</span>
            </button>
          </div>
        )}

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
          {images.length > 0 && (
            <div className="composer-attachments" aria-label="Attached images">
              {images.map((img, idx) => (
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
              ))}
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
              <div className="dropdown">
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
              <div className="dropdown">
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
              <div className="dropdown">
                <button
                  type="button"
                  className={`dropdown-trigger${openMenu === 'reasoning' ? ' open' : ''}`}
                  onClick={() => toggleMenu('reasoning')}
                  aria-expanded={openMenu === 'reasoning'}
                  aria-haspopup="listbox"
                  title="Reasoning effort"
                >
                  <BrainCircuit size={14} aria-hidden="true" />
                  <span className="dropdown-label">Reasoning: {reasoningLabel}</span>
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
                onClick={onSend}
                disabled={!canSend}
                title="Send message"
                aria-label="Send message"
              >
                <ArrowUp size={16} strokeWidth={2.2} aria-hidden="true" />
              </button>
            )}
          </div>
        </div>
      </div>
    );
  }),
);
