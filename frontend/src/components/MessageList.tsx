import {
  memo,
  useCallback,
  useEffect,
  useLayoutEffect,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
  type UIEvent,
} from 'react';
import {
  ArrowRightLeft,
  Bot,
  Check,
  ChevronDown,
  ChevronRight,
  Clock,
  Copy,
  ExternalLink,
  FilePen,
  FileSearch,
  FileText,
  GitFork,
  Image as ImageIcon,
  ListChecks,
  Loader2,
  MessageSquare,
  MessageSquarePlus,
  Minimize2,
  OctagonX,
  Plug,
  RotateCcw,
  Search,
  Send,
  Settings,
  Terminal,
  Trash2,
  Users,
  Volume2,
  Wrench,
  X,
} from 'lucide-react';
import { api } from '../api/client';
import type {
  Compaction,
  LightboxImage,
  LiveStreamState,
  LiveTurnBlock,
  Message,
  MessageImage,
  QueuedSteerMessage,
  TurnBlock,
} from '../types';
import {
  formatQuotePreview,
  normalizeQuotedText,
  segmentsToClipboardText,
} from '../utils/segments';
import { MarkdownRenderer } from './MarkdownRenderer';
import { StageTimer } from './StageTimer';

export interface MessageListProps {
  chatId?: string | null;
  messages: Message[];
  compactions?: Compaction[];
  queuedMessages?: QueuedSteerMessage[];
  liveStream: LiveStreamState | null;
  isGenerating?: boolean;
  disableRewind?: boolean;
  loading: boolean;
  hideRewind?: boolean;
  emptyTitle?: string;
  emptySubtitle?: string;
  onCopy: (text: string) => void;
  onRewind: (seq: number) => void;
  onQuoteText: (text: string) => void;
  onAskBtw?: (text: string) => void;
  onPreviewImages: (images: LightboxImage[], index: number) => void;
  onOpenAgentByHandle?: (handle: string) => void;
  hasProviders: boolean;
  onOpenSettings: () => void;
}

const COPY_FEEDBACK_MS = 1800;
const AUTO_SCROLL_THRESHOLD_PX = 48;
const DETACH_SCROLL_UP_PX = 4;
const SELECTION_POPOVER_WIDTH_SINGLE = 86;
const SELECTION_POPOVER_WIDTH_DUAL = 188;
const SELECTION_POPOVER_HEIGHT = 30;
const SELECTION_POPOVER_MARGIN = 8;
const SELECTION_POPOVER_GAP = 8;
const TALL_SELECTION_THRESHOLD_PX = 44;

interface SelectionQuotePopoverState {
  text: string;
  top: number;
  left: number;
}

function QuoteMarkIcon() {
  return (
    <svg viewBox="0 0 16 16" width="12" height="12" fill="currentColor" aria-hidden="true">
      <path d="M6.2 3.2C4 4.4 2.7 6.4 2.7 8.9c0 2.1 1.3 3.6 3.1 3.6 1.5 0 2.7-1.1 2.7-2.6 0-1.4-1-2.5-2.4-2.5-.3 0-.6.1-.9.2.3-1.4 1.2-2.6 2.5-3.4L6.2 3.2zm6.4 0c-2.2 1.2-3.5 3.2-3.5 5.7 0 2.1 1.3 3.6 3.1 3.6 1.5 0 2.7-1.1 2.7-2.6 0-1.4-1-2.5-2.4-2.5-.3 0-.6.1-.9.2.3-1.4 1.2-2.6 2.5-3.4l-1.5-1z" />
    </svg>
  );
}

function isNodeInside(container: HTMLElement, node: Node | null): boolean {
  return node ? container.contains(node) : false;
}

function isInsideIgnoredQuoteSource(node: Node | null): boolean {
  if (!node) return false;
  const el = node instanceof HTMLElement ? node : node.parentElement;
  if (!el) return false;
  return Boolean(
    el.closest(
      '.quote-preview-popover, .selection-quote-popover, .msg-action-btn, .code-copy-btn, .composer-wrap',
    ),
  );
}

function isSelectionBackward(selection: Selection): boolean {
  const { anchorNode, anchorOffset, focusNode, focusOffset } = selection;
  if (!anchorNode || !focusNode) return false;
  if (anchorNode === focusNode) return focusOffset < anchorOffset;
  return (anchorNode.compareDocumentPosition(focusNode) & Node.DOCUMENT_POSITION_PRECEDING) !== 0;
}

function getCaretFocusRect(selection: Selection, columnEl: HTMLElement): DOMRect | null {
  const focusNode = selection.focusNode;
  if (!focusNode || !isNodeInside(columnEl, focusNode)) return null;
  try {
    const caretRange = document.createRange();
    const maxOffset =
      focusNode.nodeType === Node.TEXT_NODE
        ? (focusNode.textContent?.length ?? 0)
        : focusNode.childNodes.length;
    const clampedOffset = Math.max(0, Math.min(selection.focusOffset, maxOffset));
    caretRange.setStart(focusNode, clampedOffset);
    caretRange.collapse(true);
    const rects = caretRange.getClientRects();
    for (let i = 0; i < rects.length; i += 1) {
      if (rects[i].height > 0) return rects[i];
    }
    const bounding = caretRange.getBoundingClientRect();
    return bounding.height > 0 ? bounding : null;
  } catch {
    return null;
  }
}

function clampValue(value: number, min: number, max: number): number {
  if (max <= min) return min;
  return Math.max(min, Math.min(max, value));
}

function computeSelectionPopover(
  scrollEl: HTMLElement,
  columnEl: HTMLElement,
  popoverWidth: number,
): SelectionQuotePopoverState | null {
  const selection = window.getSelection();
  if (!selection || selection.rangeCount === 0 || selection.isCollapsed) return null;

  const range = selection.getRangeAt(0);
  if (!isNodeInside(columnEl, range.commonAncestorContainer)) return null;
  if (
    isInsideIgnoredQuoteSource(selection.anchorNode) ||
    isInsideIgnoredQuoteSource(selection.focusNode)
  ) {
    return null;
  }

  const text = normalizeQuotedText(selection.toString());
  if (!text) return null;

  const scrollRect = scrollEl.getBoundingClientRect();
  const rangeRect = range.getBoundingClientRect();
  const clientRects = Array.from(range.getClientRects()).filter(
    (rect) => rect.width > 0 || rect.height > 0,
  );
  if (clientRects.length === 0 && rangeRect.width === 0 && rangeRect.height === 0) return null;
  if (rangeRect.bottom < scrollRect.top || rangeRect.top > scrollRect.bottom) return null;

  const minTop = scrollRect.top + SELECTION_POPOVER_MARGIN;
  const maxTop = scrollRect.bottom - SELECTION_POPOVER_HEIGHT - SELECTION_POPOVER_MARGIN;
  const minLeft = scrollRect.left + SELECTION_POPOVER_MARGIN;
  const maxLeft = scrollRect.right - popoverWidth - SELECTION_POPOVER_MARGIN;

  let top: number;
  let left: number;

  if (rangeRect.height <= TALL_SELECTION_THRESHOLD_PX) {
    left = (rangeRect.left + rangeRect.right) / 2 - popoverWidth / 2;
    const aboveTop = rangeRect.top - SELECTION_POPOVER_HEIGHT - SELECTION_POPOVER_GAP;
    const belowTop = rangeRect.bottom + SELECTION_POPOVER_GAP;
    top = aboveTop >= minTop ? aboveTop : belowTop;
  } else {
    const backward = isSelectionBackward(selection);
    const focusRect = getCaretFocusRect(selection, columnEl);
    const visibleRects = clientRects.filter(
      (rect) => rect.bottom >= scrollRect.top - 4 && rect.top <= scrollRect.bottom + 4,
    );
    const focusVisible =
      focusRect &&
      focusRect.bottom >= scrollRect.top - 4 &&
      focusRect.top <= scrollRect.bottom + 4;

    const anchorRect = focusVisible
      ? focusRect
      : backward
        ? (visibleRects[0] ?? rangeRect)
        : (visibleRects[visibleRects.length - 1] ?? rangeRect);

    left = anchorRect.left + anchorRect.width / 2 - popoverWidth / 2;
    const aboveTop = anchorRect.top - SELECTION_POPOVER_HEIGHT - SELECTION_POPOVER_GAP;
    const belowTop = anchorRect.bottom + SELECTION_POPOVER_GAP;
    if (backward) {
      top = aboveTop >= minTop ? aboveTop : belowTop;
    } else {
      top = belowTop <= maxTop ? belowTop : aboveTop;
    }
  }

  return {
    text,
    top: Math.round(clampValue(top, minTop, maxTop)),
    left: Math.round(clampValue(left, minLeft, maxLeft)),
  };
}

function parseTimestamp(raw: string): Date | null {
  if (!raw) return null;
  const normalized =
    raw.includes(' ') && !raw.includes('T') ? `${raw.replace(' ', 'T')}Z` : raw;
  const parsed = new Date(normalized);
  return Number.isNaN(parsed.getTime()) ? null : parsed;
}

function formatShortTime(raw: string): string {
  const date = parseTimestamp(raw);
  if (!date) return '';
  return date.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
}

function formatFullTime(raw: string): string {
  const date = parseTimestamp(raw);
  if (!date) return raw;
  return date.toLocaleString();
}

function formatToolArguments(raw: string): string {
  const trimmed = raw.trim();
  if (!trimmed) return '{}';
  try {
    const parsed: unknown = JSON.parse(trimmed);
    return JSON.stringify(parsed, null, 2);
  } catch {
    return raw;
  }
}

function renderToolIcon(name: string, isRunning: boolean) {
  if (isRunning) {
    return <Loader2 size={13} className="spin" aria-hidden="true" />;
  }
  if (name.startsWith('mcp__')) {
    return <Plug size={13} aria-hidden="true" />;
  }
  switch (name) {
    case 'Read_File':
      return <FileText size={13} aria-hidden="true" />;
    case 'Write_File':
    case 'Edit_File':
      return <FilePen size={13} aria-hidden="true" />;
    case 'Move_File':
      return <ArrowRightLeft size={13} aria-hidden="true" />;
    case 'Delete_File':
      return <Trash2 size={13} aria-hidden="true" />;
    case 'View_Media':
    case 'View_Image':
      return <ImageIcon size={13} aria-hidden="true" />;
    case 'Ask_Choice':
      return <ListChecks size={13} aria-hidden="true" />;
    case 'Grep':
      return <Search size={13} aria-hidden="true" />;
    case 'Find_Files':
      return <FileSearch size={13} aria-hidden="true" />;
    case 'Powershell':
    case 'Background_Terminal':
    case 'Manage_Terminal':
      return <Terminal size={13} aria-hidden="true" />;
    case 'Spawn_Subagent':
      return <GitFork size={13} aria-hidden="true" />;
    case 'Send_Agent_Message':
      return <Send size={13} aria-hidden="true" />;
    case 'List_Agents':
      return <Users size={13} aria-hidden="true" />;
    case 'Read_Agent_Chat':
      return <MessageSquare size={13} aria-hidden="true" />;
    case 'Stop_Subagent':
      return <OctagonX size={13} aria-hidden="true" />;
    case 'Delete_Subagent':
    case 'Delete_Terminal':
      return <Trash2 size={13} aria-hidden="true" />;
    case 'Compact':
      return <Minimize2 size={13} aria-hidden="true" />;
    case 'Schedule_Wakeup':
      return <Clock size={13} aria-hidden="true" />;
    default:
      return <Wrench size={13} aria-hidden="true" />;
  }
}

function formatToolDisplayName(name: string): string {
  if (!name.startsWith('mcp__')) return name;
  const rest = name.slice('mcp__'.length);
  const sepIdx = rest.indexOf('__');
  if (sepIdx > 0) {
    const server = rest.slice(0, sepIdx);
    const tool = rest.slice(sepIdx + 2);
    if (tool) return `MCP · ${server} / ${tool}`;
  }
  return `MCP · ${rest}`;
}

interface ParsedChoiceOption {
  label: string;
  description?: string;
}

interface ParsedChoiceArgs {
  question: string;
  options: ParsedChoiceOption[];
}

function parseAskChoiceArgs(raw: string): ParsedChoiceArgs | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(trimmed);
  } catch {
    return null;
  }
  if (typeof parsed !== 'object' || parsed === null || Array.isArray(parsed)) {
    return null;
  }
  const record = parsed as Record<string, unknown>;
  if (!Array.isArray(record.options) || record.options.length === 0) {
    return null;
  }

  const options: ParsedChoiceOption[] = [];
  for (const item of record.options) {
    if (typeof item === 'string') {
      const label = item.trim();
      if (label) options.push({ label });
    } else if (typeof item === 'object' && item !== null) {
      const optRec = item as Record<string, unknown>;
      const rawLabel =
        typeof optRec.label === 'string'
          ? optRec.label
          : typeof optRec.title === 'string'
            ? optRec.title
            : '';
      const label = rawLabel.trim();
      if (!label) continue;
      const desc =
        typeof optRec.description === 'string' && optRec.description.trim()
          ? optRec.description.trim()
          : undefined;
      options.push({ label, description: desc });
    }
  }

  if (options.length === 0) return null;
  const question =
    typeof record.question === 'string' && record.question.trim()
      ? record.question.trim()
      : 'Choose an option';
  return { question, options };
}

function extractAgentWakeupParts(
  wakeupSource: string,
  content: string,
): { senderHandle: string; isAutoFinish: boolean; body: string; preview: string } {
  const senderHandle = wakeupSource.slice('agent:'.length).trim() || 'agent';
  const isAutoFinish = content.startsWith('[Subagent @');
  const lines = content.split(/\r?\n/);
  let bodyStartIdx = 0;
  for (let i = 0; i < Math.min(lines.length, 4); i += 1) {
    if (lines[i].startsWith('Message:') || lines[i].startsWith('Report:')) {
      bodyStartIdx = i + 1;
      break;
    }
  }
  const body =
    bodyStartIdx > 0 ? lines.slice(bodyStartIdx).join('\n').trim() : content.trim();
  const collapsed = body.replace(/\s+/g, ' ').trim();
  const preview =
    collapsed.length > 84 ? `${collapsed.slice(0, 81)}...` : collapsed || 'Message received';
  return { senderHandle, isAutoFinish, body, preview };
}

function parseWakeupSummary(content: string): string {
  const lines = content
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0);

  let command = '';
  let exitCode = '';

  for (const line of lines) {
    if (!command && line.startsWith('Command:')) {
      command = line.slice('Command:'.length).trim();
    } else if (!exitCode && line.startsWith('Exit Code:')) {
      exitCode = line.slice('Exit Code:'.length).trim();
    }
    if (command && exitCode) break;
  }

  if (command) {
    return exitCode ? `${command} — exit ${exitCode}` : command;
  }

  const firstMeaningful =
    lines.find((line) => !line.startsWith('[Background Terminal')) ?? lines[0] ?? '';
  return firstMeaningful || 'Background terminal finished';
}

interface CopyActionButtonProps {
  text: string;
  onCopy: (text: string) => void;
}

const CopyActionButton = memo(function CopyActionButton({
  text,
  onCopy,
}: CopyActionButtonProps) {
  const [copied, setCopied] = useState(false);
  const timerRef = useRef<number | null>(null);

  useEffect(() => {
    return () => {
      if (timerRef.current !== null) {
        window.clearTimeout(timerRef.current);
      }
    };
  }, []);

  const handleClick = () => {
    onCopy(text);
    setCopied(true);
    if (timerRef.current !== null) {
      window.clearTimeout(timerRef.current);
    }
    timerRef.current = window.setTimeout(() => {
      setCopied(false);
      timerRef.current = null;
    }, COPY_FEEDBACK_MS);
  };

  return (
    <button
      type="button"
      className={copied ? 'msg-action-btn copied' : 'msg-action-btn'}
      onClick={handleClick}
      title="Copy message"
    >
      {copied ? <Check size={13} /> : <Copy size={13} />}
      <span>{copied ? 'Copied' : 'Copy'}</span>
    </button>
  );
});

interface ThoughtsBlockProps {
  thinking: string;
  isLiveThinking: boolean;
  autoScroll?: boolean;
  defaultOpen: boolean;
}

const ThoughtsBlock = memo(function ThoughtsBlock({
  thinking,
  isLiveThinking,
  autoScroll,
  defaultOpen,
}: ThoughtsBlockProps) {
  const [manualOpen, setManualOpen] = useState<boolean | null>(null);
  const bodyRef = useRef<HTMLDivElement | null>(null);
  const stickToBottomRef = useRef<boolean>(true);
  const prevScrollTopRef = useRef<number>(0);

  const isOpen = manualOpen !== null ? manualOpen : defaultOpen;
  const shouldAutoScroll = autoScroll ?? isLiveThinking;

  const handleBodyScroll = () => {
    const el = bodyRef.current;
    if (!el) return;
    const distanceFromBottom = el.scrollHeight - el.scrollTop - el.clientHeight;
    if (el.scrollTop < prevScrollTopRef.current - 1) {
      stickToBottomRef.current = distanceFromBottom <= DETACH_SCROLL_UP_PX;
    } else if (distanceFromBottom <= AUTO_SCROLL_THRESHOLD_PX) {
      stickToBottomRef.current = true;
    }
    prevScrollTopRef.current = el.scrollTop;
  };

  useLayoutEffect(() => {
    if (!shouldAutoScroll || !isOpen) return;
    const el = bodyRef.current;
    if (!el || !stickToBottomRef.current) return;
    el.scrollTop = el.scrollHeight;
    prevScrollTopRef.current = el.scrollTop;
  }, [thinking, isOpen, shouldAutoScroll]);

  return (
    <div className="thoughts-box">
      <button
        type="button"
        className={`thoughts-header${isLiveThinking ? ' active' : ''}`}
        onClick={() => {
          const nextOpen = !isOpen;
          if (nextOpen && shouldAutoScroll) {
            stickToBottomRef.current = true;
          }
          setManualOpen(nextOpen);
        }}
        aria-expanded={isOpen}
      >
        <span>{isLiveThinking ? 'Thinking...' : 'Thoughts'}</span>
        {isOpen ? (
          <ChevronDown size={14} aria-hidden="true" />
        ) : (
          <ChevronRight size={14} aria-hidden="true" />
        )}
      </button>
      {isOpen && (
        <div className="thoughts-body" ref={bodyRef} onScroll={handleBodyScroll}>
          {thinking}
        </div>
      )}
    </div>
  );
});

interface MediaAttachmentPreviewProps {
  media: MessageImage;
  variant: 'tool' | 'user';
  onOpenImage?: () => void;
}

const MediaAttachmentPreview = memo(function MediaAttachmentPreview({
  media,
  variant,
  onOpenImage,
}: MediaAttachmentPreviewProps) {
  if (media.mime_type.startsWith('image/')) {
    return (
      <button
        type="button"
        className={variant === 'tool' ? 'tool-image-thumb-btn' : 'message-user-img-btn'}
        onClick={onOpenImage}
        title={media.filename}
        aria-label={`Preview ${media.filename}`}
      >
        <img src={media.url} alt={media.filename} loading="lazy" />
      </button>
    );
  }

  if (media.mime_type.startsWith('audio/')) {
    return (
      <div className="media-audio-card">
        <div className="media-audio-header">
          <Volume2 size={13} aria-hidden="true" />
          <span className="media-filename" title={media.filename}>
            {media.filename}
          </span>
        </div>
        <audio controls preload="metadata" src={media.url} className="media-audio-player" />
      </div>
    );
  }

  if (media.mime_type.startsWith('video/')) {
    return (
      <div className="media-video-card">
        <video controls preload="metadata" src={media.url} className="media-video-player" />
        <div className="media-video-caption" title={media.filename}>
          {media.filename}
        </div>
      </div>
    );
  }

  const isPdf = media.mime_type === 'application/pdf';
  return (
    <a
      className="media-pdf-chip"
      href={media.url}
      target="_blank"
      rel="noreferrer"
      title={media.filename}
    >
      <FileText size={13} aria-hidden="true" />
      <span className="media-filename">{media.filename}</span>
      {isPdf && <span className="media-pdf-tag">PDF</span>}
      <ExternalLink size={12} aria-hidden="true" />
    </a>
  );
});

interface ChoiceToolCardProps {
  chatId?: string | null;
  toolCallId: string;
  parsed: ParsedChoiceArgs;
  result?: string | null;
  isError: boolean;
}

const ChoiceToolCard = memo(function ChoiceToolCard({
  chatId,
  toolCallId,
  parsed,
  result,
  isError,
}: ChoiceToolCardProps) {
  const [submittingChoice, setSubmittingChoice] = useState<string | null>(null);
  const [submittedChoice, setSubmittedChoice] = useState<string | null>(null);
  const [submitError, setSubmitError] = useState<string | null>(null);

  const isPending = result === null || result === undefined;
  const selectedOption =
    typeof result === 'string' && result.startsWith('Selected: ')
      ? result.slice('Selected: '.length).trim()
      : null;
  const isCustomAnswered =
    typeof result === 'string' &&
    !result.startsWith('Selected: ') &&
    result.includes('custom message');
  const isCancelled =
    typeof result === 'string' &&
    !result.startsWith('Selected: ') &&
    !isCustomAnswered &&
    (isError || result.length > 0);

  const handleSelectOption = async (label: string) => {
    if (!isPending || !chatId || submittingChoice !== null || submittedChoice !== null) {
      return;
    }
    setSubmittingChoice(label);
    setSubmitError(null);
    try {
      await api.submitChatChoice(chatId, toolCallId, label);
      setSubmittedChoice(label);
    } catch (err) {
      setSubmitError(err instanceof Error ? err.message : 'Failed to submit choice');
    } finally {
      setSubmittingChoice(null);
    }
  };

  const lockPending = submittingChoice !== null || submittedChoice !== null || !chatId;

  return (
    <div className="choice-card">
      <div className="choice-question">{parsed.question}</div>
      <div className="choice-options">
        {parsed.options.map((opt, idx) => {
          if (isPending) {
            const isThisSubmitting = submittingChoice === opt.label;
            const isThisSubmitted = submittedChoice === opt.label;
            const isDimmed =
              (submittingChoice !== null || submittedChoice !== null) &&
              !isThisSubmitting &&
              !isThisSubmitted;
            return (
              <button
                key={`${toolCallId}-opt-${idx}`}
                type="button"
                className={`choice-option-btn${isThisSubmitted ? ' selected' : ''}${isDimmed ? ' dimmed' : ''}`}
                disabled={lockPending}
                onClick={() => void handleSelectOption(opt.label)}
              >
                <span className="choice-option-text">
                  <span className="choice-option-label">{opt.label}</span>
                  {opt.description && (
                    <span className="choice-option-desc">{opt.description}</span>
                  )}
                </span>
                {isThisSubmitting && (
                  <Loader2 size={13} className="spin choice-status-icon" aria-hidden="true" />
                )}
                {isThisSubmitted && (
                  <Check size={13} className="choice-check-icon" aria-hidden="true" />
                )}
              </button>
            );
          }

          const isSelected = selectedOption === opt.label;
          return (
            <div
              key={`${toolCallId}-opt-${idx}`}
              className={`choice-option-row${isSelected ? ' selected' : ' dimmed'}`}
            >
              <span className="choice-option-text">
                <span className="choice-option-label">{opt.label}</span>
                {opt.description && (
                  <span className="choice-option-desc">{opt.description}</span>
                )}
              </span>
              {isSelected && (
                <Check size={13} className="choice-check-icon" aria-hidden="true" />
              )}
            </div>
          );
        })}
      </div>

      {submitError && <div className="choice-error">{submitError}</div>}

      <div className="choice-footer">
        {isPending
          ? 'Select an option or type below'
          : isCustomAnswered
            ? 'Answered in chat'
            : isCancelled && selectedOption === null
              ? 'Cancelled'
              : null}
      </div>
    </div>
  );
});

interface ToolCallBlockProps {
  name: string;
  summary: string;
  argumentsText: string;
  result?: string | null;
  isError: boolean;
  durationMs?: number | null;
  isRunning?: boolean;
  image?: MessageImage | null;
  onPreviewImages: (images: LightboxImage[], index: number) => void;
}

const ToolCallBlock = memo(function ToolCallBlock({
  name,
  summary,
  argumentsText,
  result,
  isError,
  durationMs,
  isRunning,
  image,
  onPreviewImages,
}: ToolCallBlockProps) {
  const [isOpen, setIsOpen] = useState(false);
  const running = isRunning ?? result == null;
  const formattedArgs = isOpen ? formatToolArguments(argumentsText) : '';
  const displayName = formatToolDisplayName(name);

  return (
    <div className="tool-box">
      <button
        type="button"
        className={`tool-header${running ? ' active' : ''}`}
        onClick={() => setIsOpen((prev) => !prev)}
        aria-expanded={isOpen}
      >
        {renderToolIcon(name, running)}
        <span className="tool-name">{displayName}</span>
        <span className="tool-summary" title={summary}>
          {summary}
        </span>
        {durationMs != null && (
          <span className="tool-duration tabular-nums">
            {(durationMs / 1000).toFixed(2)}s
          </span>
        )}
        {isOpen ? (
          <ChevronDown size={14} aria-hidden="true" />
        ) : (
          <ChevronRight size={14} aria-hidden="true" />
        )}
      </button>
      {isOpen && (
        <div className="tool-body">
          <pre className="tool-pre">{formattedArgs}</pre>
          {image && (
            <div className="tool-image-row">
              <MediaAttachmentPreview
                media={image}
                variant="tool"
                onOpenImage={() => onPreviewImages([{ src: image.url, alt: image.filename }], 0)}
              />
            </div>
          )}
          {result != null && (
            <pre className={`tool-pre${isError ? ' error' : ''}`}>
              {result.length > 0 ? result : '(empty output)'}
            </pre>
          )}
        </div>
      )}
    </div>
  );
});

interface TerminalWakeupRowProps {
  msg: Message;
}

const TerminalWakeupRow = memo(function TerminalWakeupRow({ msg }: TerminalWakeupRowProps) {
  const [isOpen, setIsOpen] = useState(false);
  const summary = parseWakeupSummary(msg.content);

  return (
    <div className="wakeup-row">
      <button
        type="button"
        className="wakeup-header"
        onClick={() => setIsOpen((prev) => !prev)}
        aria-expanded={isOpen}
      >
        <Terminal size={13} aria-hidden="true" />
        <span className="tool-summary" title={summary}>
          {summary}
        </span>
        {isOpen ? (
          <ChevronDown size={14} aria-hidden="true" />
        ) : (
          <ChevronRight size={14} aria-hidden="true" />
        )}
      </button>
      {isOpen && (
        <div className="wakeup-body">
          <pre className="tool-pre">{msg.content}</pre>
        </div>
      )}
    </div>
  );
});

interface AgentWakeupRowProps {
  msg: Message;
  onOpenAgentByHandle?: (handle: string) => void;
}

const AgentWakeupRow = memo(function AgentWakeupRow({
  msg,
  onOpenAgentByHandle,
}: AgentWakeupRowProps) {
  const [isOpen, setIsOpen] = useState(false);
  const { senderHandle, isAutoFinish, body, preview } = extractAgentWakeupParts(
    msg.wakeup_source ?? 'agent:subagent',
    msg.content,
  );

  return (
    <div className="wakeup-row agent-wakeup-row">
      <div className="agent-wakeup-bar">
        <button
          type="button"
          className="wakeup-header"
          onClick={() => setIsOpen((prev) => !prev)}
          aria-expanded={isOpen}
        >
          <Bot size={13} className="agent-wakeup-icon" aria-hidden="true" />
          <span
            className={`agent-wakeup-handle${onOpenAgentByHandle ? ' clickable' : ''}`}
            onClick={(e) => {
              if (onOpenAgentByHandle) {
                e.stopPropagation();
                onOpenAgentByHandle(senderHandle);
              }
            }}
            title={onOpenAgentByHandle ? `Open @${senderHandle}` : undefined}
          >
            @{senderHandle}
          </span>
          <span className="tool-summary" title={preview}>
            {isAutoFinish ? `finished: ${preview}` : preview}
          </span>
          {isOpen ? (
            <ChevronDown size={14} aria-hidden="true" />
          ) : (
            <ChevronRight size={14} aria-hidden="true" />
          )}
        </button>
      </div>
      {isOpen && (
        <div className="wakeup-body">
          <pre className="tool-pre">{body}</pre>
        </div>
      )}
    </div>
  );
});

interface UserMessageRowProps {
  msg: Message;
  disabledRewind: boolean;
  hideRewind?: boolean;
  onCopy: (text: string) => void;
  onRewind: (seq: number) => void;
  onPreviewImages: (images: LightboxImage[], index: number) => void;
}

const UserMessageRow = memo(function UserMessageRow({
  msg,
  disabledRewind,
  hideRewind,
  onCopy,
  onRewind,
  onPreviewImages,
}: UserMessageRowProps) {
  const [inspectedQuoteState, setInspectedQuoteState] = useState<{
    msgKey: string;
    idx: number;
  } | null>(null);
  const bubbleRef = useRef<HTMLDivElement | null>(null);
  const previewRef = useRef<HTMLDivElement | null>(null);

  const images = msg.images ?? [];
  const imageOnlyAttachments = images.filter((item) => item.mime_type.startsWith('image/'));
  const lightboxImages: LightboxImage[] = imageOnlyAttachments.map((img) => ({
    src: img.url,
    alt: img.filename,
  }));

  const msgKey = `${msg.id}:${msg.content}`;
  const inspectedQuoteIdx =
    inspectedQuoteState?.msgKey === msgKey ? inspectedQuoteState.idx : null;

  const segments = msg.segments && msg.segments.length > 0 ? msg.segments : null;
  const inspectedQuote =
    segments && inspectedQuoteIdx !== null && segments[inspectedQuoteIdx]?.type === 'quote'
      ? segments[inspectedQuoteIdx].text
      : null;
  const copyText = segments ? segmentsToClipboardText(segments) : msg.content;
  const hasTextContent = copyText.length > 0;

  useEffect(() => {
    if (inspectedQuoteIdx === null) return;
    const handleMouseDown = (event: MouseEvent) => {
      const target = event.target as Node | null;
      if (previewRef.current && target && previewRef.current.contains(target)) {
        return;
      }
      if (
        bubbleRef.current &&
        target instanceof HTMLElement &&
        bubbleRef.current.contains(target) &&
        target.closest('.msg-quote-chip')
      ) {
        return;
      }
      setInspectedQuoteState(null);
    };
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        setInspectedQuoteState(null);
      }
    };
    document.addEventListener('mousedown', handleMouseDown);
    document.addEventListener('keydown', handleKeyDown);
    return () => {
      document.removeEventListener('mousedown', handleMouseDown);
      document.removeEventListener('keydown', handleKeyDown);
    };
  }, [inspectedQuoteIdx]);

  const toggleInspectedQuote = (idx: number) => {
    setInspectedQuoteState((prev) =>
      prev && prev.msgKey === msgKey && prev.idx === idx ? null : { msgKey, idx },
    );
  };

  const handleChipKeyDown = (event: ReactKeyboardEvent<HTMLSpanElement>, idx: number) => {
    if (event.key !== 'Enter' && event.key !== ' ') return;
    event.preventDefault();
    toggleInspectedQuote(idx);
  };

  return (
    <div className="message-user">
      <div className="message-user-bubble" ref={bubbleRef}>
        {images.length > 0 && (
          <div className="message-user-images">
            {images.map((img) => {
              const imageIdx = img.mime_type.startsWith('image/')
                ? imageOnlyAttachments.findIndex((item) => item.id === img.id)
                : -1;
              return (
                <MediaAttachmentPreview
                  key={img.id}
                  media={img}
                  variant="user"
                  onOpenImage={
                    imageIdx >= 0
                      ? () => onPreviewImages(lightboxImages, imageIdx)
                      : undefined
                  }
                />
              );
            })}
          </div>
        )}
        {hasTextContent && (
          <div className="message-user-text">
            {segments
              ? segments.map((seg, idx) =>
                  seg.type === 'text' ? (
                    <span key={`t-${idx}`}>{seg.text}</span>
                  ) : (
                    <span
                      key={`q-${idx}`}
                      role="button"
                      tabIndex={0}
                      className={`msg-quote-chip${inspectedQuoteIdx === idx ? ' active' : ''}`}
                      onClick={() => toggleInspectedQuote(idx)}
                      onKeyDown={(e) => handleChipKeyDown(e, idx)}
                      title={seg.text}
                      aria-expanded={inspectedQuoteIdx === idx}
                      aria-label="Inspect quoted text"
                    >
                      <span className="msg-quote-icon" aria-hidden="true">
                        <QuoteMarkIcon />
                      </span>
                      <span className="msg-quote-label">{formatQuotePreview(seg.text)}</span>
                    </span>
                  ),
                )
              : msg.content}
          </div>
        )}
      </div>

      {inspectedQuote !== null && (
        <div
          ref={previewRef}
          className="quote-preview-popover user-quote-preview"
          role="dialog"
          aria-label="Quoted excerpt"
        >
          <div className="quote-preview-header">
            <span className="quote-preview-title">
              <QuoteMarkIcon />
              <span>Quoted text</span>
            </span>
            <button
              type="button"
              className="quote-preview-close"
              onClick={() => setInspectedQuoteState(null)}
              aria-label="Close quote preview"
            >
              <X size={13} aria-hidden="true" />
            </button>
          </div>
          <div className="quote-preview-body">{inspectedQuote}</div>
        </div>
      )}

      <div className="message-user-actions">
        {hasTextContent && <CopyActionButton text={copyText} onCopy={onCopy} />}
        {!hideRewind && (
          <button
            type="button"
            className="msg-action-btn"
            onClick={() => onRewind(msg.seq)}
            disabled={disabledRewind}
            title="Rewind to this message"
          >
            <RotateCcw size={13} />
            <span>Rewind</span>
          </button>
        )}
      </div>
    </div>
  );
});

const CompactedDivider = memo(function CompactedDivider({
  compaction,
}: {
  compaction: Compaction;
}) {
  const [isOpen, setIsOpen] = useState(false);

  return (
    <div className="compacted-divider" data-compaction-id={compaction.id}>
      <span className="compacted-divider-line" aria-hidden="true" />
      <button
        type="button"
        className="compacted-divider-btn"
        aria-expanded={isOpen}
        onClick={() => setIsOpen((prev) => !prev)}
      >
        {isOpen ? (
          <ChevronDown size={13} aria-hidden="true" />
        ) : (
          <ChevronRight size={13} aria-hidden="true" />
        )}
        <span>Compacted</span>
      </button>
      <span className="compacted-divider-line" aria-hidden="true" />
      {isOpen && compaction.summary.trim().length > 0 && (
        <div className="compacted-body">
          <MarkdownRenderer content={compaction.summary} />
        </div>
      )}
    </div>
  );
});

function renderPersistedBlocks(
  chatId: string | null | undefined,
  msgId: string,
  blocks: TurnBlock[],
  onPreviewImages: (images: LightboxImage[], index: number) => void,
  midTurnCompactions?: Compaction[],
) {
  const hasCompactions = Boolean(midTurnCompactions && midTurnCompactions.length > 0);
  const leadingCompactions = hasCompactions
    ? midTurnCompactions!.filter((c) => (c.after_block_idx ?? 0) <= 0)
    : [];

  return (
    <>
      {leadingCompactions.map((c) => (
        <CompactedDivider key={c.id} compaction={c} />
      ))}
      {blocks.map((block, idx) => {
        let blockNode = null;
        if (block.type === 'thinking') {
          if (block.content.trim().length > 0) {
            blockNode = (
              <ThoughtsBlock
                key={`${msgId}-thinking-${idx}`}
                thinking={block.content}
                isLiveThinking={false}
                defaultOpen={false}
              />
            );
          }
        } else if (block.type === 'tool_call') {
          if (block.name === 'Ask_Choice') {
            const parsedChoice = parseAskChoiceArgs(block.arguments);
            if (parsedChoice) {
              blockNode = (
                <ChoiceToolCard
                  key={block.id || `${msgId}-choice-${idx}`}
                  chatId={chatId}
                  toolCallId={block.id}
                  parsed={parsedChoice}
                  result={block.result ?? null}
                  isError={block.is_error}
                />
              );
            }
          }
          if (!blockNode) {
            blockNode = (
              <ToolCallBlock
                key={block.id || `${msgId}-tool-${idx}`}
                name={block.name}
                summary={block.summary}
                argumentsText={block.arguments}
                result={block.result ?? null}
                isError={block.is_error}
                durationMs={block.duration_ms ?? null}
                image={block.image ?? null}
                onPreviewImages={onPreviewImages}
              />
            );
          }
        } else if (block.content.length > 0) {
          blockNode = (
            <MarkdownRenderer
              key={`${msgId}-content-${idx}`}
              content={block.content}
            />
          );
        }

        const isLastBlock = idx === blocks.length - 1;
        const afterThisBlockCompactions = hasCompactions
          ? midTurnCompactions!.filter((c) => {
              const targetIdx = c.after_block_idx ?? 0;
              return isLastBlock
                ? targetIdx >= blocks.length
                : targetIdx === idx + 1;
            })
          : [];

        if (!blockNode && afterThisBlockCompactions.length === 0) {
          return null;
        }

        return (
          <div key={`${msgId}-block-wrap-${idx}`} style={{ display: 'contents' }}>
            {blockNode}
            {afterThisBlockCompactions.map((c) => (
              <CompactedDivider key={c.id} compaction={c} />
            ))}
          </div>
        );
      })}
    </>
  );
}

function renderLiveBlocks(
  chatId: string | null | undefined,
  liveStream: LiveStreamState,
  blocks: LiveTurnBlock[],
  onPreviewImages: (images: LightboxImage[], index: number) => void,
  liveCompactions?: Compaction[],
) {
  let lastThinkingIdx = -1;
  let lastContentIdx = -1;
  for (let i = 0; i < blocks.length; i += 1) {
    if (blocks[i].type === 'thinking') lastThinkingIdx = i;
    if (blocks[i].type === 'content') lastContentIdx = i;
  }

  const hasCompactions = Boolean(liveCompactions && liveCompactions.length > 0);
  const leadingCompactions = hasCompactions
    ? liveCompactions!.filter(
        (c) => typeof c.after_block_idx === 'number' && c.after_block_idx <= 0,
      )
    : [];

  return (
    <>
      {leadingCompactions.map((c) => (
        <CompactedDivider key={c.id} compaction={c} />
      ))}
      {blocks.map((block, idx) => {
        let blockNode = null;
        if (block.type === 'thinking') {
          if (block.displayedContent.length > 0) {
            const isLiveThinking =
              liveStream.activeStage === 'thinking' && idx === lastThinkingIdx;
            const isAnimatingThinking =
              isLiveThinking || block.displayedContent.length < block.targetContent.length;
            blockNode = (
              <ThoughtsBlock
                key={`${liveStream.totalStartedAtMs}-thinking-${idx}`}
                thinking={block.displayedContent}
                isLiveThinking={isLiveThinking}
                autoScroll={isAnimatingThinking}
                defaultOpen={isLiveThinking}
              />
            );
          }
        } else if (block.type === 'tool_call') {
          if (block.name === 'Ask_Choice') {
            const parsedChoice = parseAskChoiceArgs(block.arguments);
            if (parsedChoice) {
              blockNode = (
                <ChoiceToolCard
                  key={block.id || `${liveStream.totalStartedAtMs}-choice-${idx}`}
                  chatId={chatId}
                  toolCallId={block.id}
                  parsed={parsedChoice}
                  result={block.result}
                  isError={block.is_error}
                />
              );
            }
          }
          if (!blockNode) {
            blockNode = (
              <ToolCallBlock
                key={block.id || `${liveStream.totalStartedAtMs}-tool-${idx}`}
                name={block.name}
                summary={block.summary}
                argumentsText={block.arguments}
                result={block.result}
                isError={block.is_error}
                durationMs={block.duration_ms}
                isRunning={block.result === null}
                image={block.image ?? null}
                onPreviewImages={onPreviewImages}
              />
            );
          }
        } else if (block.displayedContent.length > 0) {
          blockNode = (
            <MarkdownRenderer
              key={`${liveStream.totalStartedAtMs}-content-${idx}`}
              content={block.displayedContent}
              streaming={idx === lastContentIdx}
            />
          );
        }

        const isLastBlock = idx === blocks.length - 1;
        const afterThisBlockCompactions = hasCompactions
          ? liveCompactions!.filter((c) => {
              if (c.after_block_idx === undefined || c.after_block_idx === null) {
                return isLastBlock;
              }
              return isLastBlock
                ? c.after_block_idx >= blocks.length
                : c.after_block_idx === idx + 1;
            })
          : [];

        if (!blockNode && afterThisBlockCompactions.length === 0) {
          return null;
        }

        return (
          <div
            key={`${liveStream.totalStartedAtMs}-live-block-wrap-${idx}`}
            style={{ display: 'contents' }}
          >
            {blockNode}
            {afterThisBlockCompactions.map((c) => (
              <CompactedDivider key={c.id} compaction={c} />
            ))}
          </div>
        );
      })}
    </>
  );
}

interface AssistantMessageRowProps {
  chatId?: string | null;
  msg: Message;
  midTurnCompactions?: Compaction[];
  onCopy: (text: string) => void;
  onPreviewImages: (images: LightboxImage[], index: number) => void;
}

const AssistantMessageRow = memo(function AssistantMessageRow({
  chatId,
  msg,
  midTurnCompactions,
  onCopy,
  onPreviewImages,
}: AssistantMessageRowProps) {
  const hasBlocks = Array.isArray(msg.blocks) && msg.blocks.length > 0;
  const copyText =
    msg.content ||
    (hasBlocks
      ? msg.blocks
          .filter(
            (b): b is Extract<TurnBlock, { type: 'content' }> => b.type === 'content',
          )
          .map((b) => b.content)
          .join('\n\n')
      : '');

  return (
    <div className="message-assistant">
      {hasBlocks ? (
        renderPersistedBlocks(
          chatId,
          msg.id,
          msg.blocks,
          onPreviewImages,
          midTurnCompactions,
        )
      ) : (
        <>
          {midTurnCompactions
            ?.filter((c) => (c.after_block_idx ?? 0) <= 0)
            .map((c) => (
              <CompactedDivider key={c.id} compaction={c} />
            ))}
          {msg.thinking.trim().length > 0 && (
            <ThoughtsBlock
              thinking={msg.thinking}
              isLiveThinking={false}
              defaultOpen={false}
            />
          )}
          {msg.content.length > 0 && <MarkdownRenderer content={msg.content} />}
          {midTurnCompactions
            ?.filter((c) => (c.after_block_idx ?? 0) > 0)
            .map((c) => (
              <CompactedDivider key={c.id} compaction={c} />
            ))}
        </>
      )}
      {msg.stopped && <span className="stopped-badge">Stopped</span>}
      <StageTimer timings={msg.timings} />
      <div className="message-assistant-footer">
        <CopyActionButton text={copyText} onCopy={onCopy} />
        {msg.created_at && (
          <span className="message-timestamp" title={formatFullTime(msg.created_at)}>
            {formatShortTime(msg.created_at)}
          </span>
        )}
      </div>
    </div>
  );
});

interface MessageHistoryProps {
  chatId?: string | null;
  messages: Message[];
  compactions: Compaction[];
  hasLiveStream: boolean;
  disabledRewind: boolean;
  hideRewind?: boolean;
  onCopy: (text: string) => void;
  onRewind: (seq: number) => void;
  onPreviewImages: (images: LightboxImage[], index: number) => void;
  onOpenAgentByHandle?: (handle: string) => void;
}

const MessageHistory = memo(function MessageHistory({
  chatId,
  messages,
  compactions,
  hasLiveStream,
  disabledRewind,
  hideRewind,
  onCopy,
  onRewind,
  onPreviewImages,
  onOpenAgentByHandle,
}: MessageHistoryProps) {
  const initialCompactions = compactions.filter((c) => c.after_seq <= 0);
  const lastPersistedSeq = messages.length > 0 ? messages[messages.length - 1].seq : 0;
  const trailingCompactions = !hasLiveStream
    ? compactions.filter((c) => c.after_seq > lastPersistedSeq)
    : [];

  return (
    <>
      {initialCompactions.map((c) => (
        <CompactedDivider key={c.id} compaction={c} />
      ))}
      {messages.map((msg, idx) => {
        const isLastMsg = idx === messages.length - 1;
        const midTurnForMsg = compactions.filter(
          (c) =>
            c.after_seq === msg.seq &&
            typeof c.after_block_idx === 'number' &&
            !(hasLiveStream && isLastMsg && msg.role === 'user'),
        );
        const postMsgCompactions = compactions.filter(
          (c) =>
            c.after_seq === msg.seq &&
            (c.after_block_idx === undefined ||
              c.after_block_idx === null ||
              (msg.role === 'user' && !(hasLiveStream && isLastMsg))),
        );

        let rowNode = null;
        if (msg.role === 'user') {
          if (msg.wakeup_source?.startsWith('agent:')) {
            rowNode = (
              <AgentWakeupRow
                key={msg.id}
                msg={msg}
                onOpenAgentByHandle={onOpenAgentByHandle}
              />
            );
          } else {
            rowNode = msg.wakeup_source ? (
              <TerminalWakeupRow key={msg.id} msg={msg} />
            ) : (
              <UserMessageRow
                key={msg.id}
                msg={msg}
                disabledRewind={disabledRewind}
                hideRewind={hideRewind}
                onCopy={onCopy}
                onRewind={onRewind}
                onPreviewImages={onPreviewImages}
              />
            );
          }
        } else {
          rowNode = (
            <AssistantMessageRow
              key={msg.id}
              chatId={chatId}
              msg={msg}
              midTurnCompactions={midTurnForMsg}
              onCopy={onCopy}
              onPreviewImages={onPreviewImages}
            />
          );
        }

        if (postMsgCompactions.length === 0) {
          return rowNode;
        }

        return (
          <div key={`${msg.id}-with-compactions`} style={{ display: 'contents' }}>
            {rowNode}
            {postMsgCompactions.map((c) => (
              <CompactedDivider key={c.id} compaction={c} />
            ))}
          </div>
        );
      })}
      {trailingCompactions.map((c) => (
        <CompactedDivider key={c.id} compaction={c} />
      ))}
    </>
  );
});

export function MessageList({
  chatId,
  messages,
  compactions = [],
  queuedMessages,
  liveStream,
  isGenerating,
  disableRewind,
  loading,
  hideRewind,
  emptyTitle,
  emptySubtitle,
  onCopy,
  onRewind,
  onQuoteText,
  onAskBtw,
  onPreviewImages,
  onOpenAgentByHandle,
  hasProviders,
  onOpenSettings,
}: MessageListProps) {
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const messageColumnRef = useRef<HTMLDivElement | null>(null);
  const selectionPopoverRef = useRef<HTMLDivElement | null>(null);
  const isPointerSelectingRef = useRef<boolean>(false);
  const rafIdRef = useRef<number | null>(null);
  const currentChatKey = chatId ?? '';
  const currentChatKeyRef = useRef<string>(currentChatKey);
  const [selectionState, setSelectionState] = useState<{
    chatKey: string;
    popover: SelectionQuotePopoverState;
  } | null>(null);
  const selectionPopover =
    selectionState?.chatKey === currentChatKey ? selectionState.popover : null;

  const stickToBottomRef = useRef<boolean>(true);
  const prevOuterScrollTopRef = useRef<number>(0);
  const prevChatIdRef = useRef<string | null | undefined>(chatId);
  const prevMessageCountRef = useRef<number>(messages.length);
  const prevQueuedCountRef = useRef<number>(queuedMessages?.length ?? 0);
  const prevHasLiveRef = useRef<boolean>(Boolean(liveStream));
  const effectiveGenerating = isGenerating ?? liveStream !== null;

  const hasAskBtw = Boolean(onAskBtw);
  const updateSelectionPopover = useCallback(() => {
    const scrollEl = scrollRef.current;
    const columnEl = messageColumnRef.current;
    if (!scrollEl || !columnEl) {
      setSelectionState((prev) => (prev === null ? prev : null));
      return;
    }
    const width = hasAskBtw ? SELECTION_POPOVER_WIDTH_DUAL : SELECTION_POPOVER_WIDTH_SINGLE;
    const next = computeSelectionPopover(scrollEl, columnEl, width);
    const activeChatKey = currentChatKeyRef.current;
    setSelectionState((prev) => {
      if (!next) return prev === null ? prev : null;
      if (
        prev &&
        prev.chatKey === activeChatKey &&
        prev.popover.text === next.text &&
        prev.popover.top === next.top &&
        prev.popover.left === next.left
      ) {
        return prev;
      }
      return { chatKey: activeChatKey, popover: next };
    });
  }, [hasAskBtw]);

  useEffect(() => {
    currentChatKeyRef.current = currentChatKey;
    isPointerSelectingRef.current = false;
  }, [currentChatKey]);

  useEffect(() => {
    const handleMouseDown = (event: MouseEvent) => {
      const target = event.target as Node | null;
      if (selectionPopoverRef.current && target && selectionPopoverRef.current.contains(target)) {
        return;
      }
      isPointerSelectingRef.current = true;
      setSelectionState((prev) => (prev === null ? prev : null));
    };

    const handleMouseUp = () => {
      if (!isPointerSelectingRef.current) return;
      isPointerSelectingRef.current = false;
      if (rafIdRef.current !== null) cancelAnimationFrame(rafIdRef.current);
      rafIdRef.current = requestAnimationFrame(() => {
        rafIdRef.current = null;
        updateSelectionPopover();
      });
    };

    const handleKeyUp = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        setSelectionState(null);
        return;
      }
      updateSelectionPopover();
    };

    const handleSelectionChange = () => {
      if (isPointerSelectingRef.current) return;
      updateSelectionPopover();
    };

    const handleResize = () => {
      updateSelectionPopover();
    };

    document.addEventListener('mousedown', handleMouseDown);
    document.addEventListener('mouseup', handleMouseUp);
    document.addEventListener('keyup', handleKeyUp);
    document.addEventListener('selectionchange', handleSelectionChange);
    window.addEventListener('resize', handleResize);
    return () => {
      if (rafIdRef.current !== null) {
        cancelAnimationFrame(rafIdRef.current);
        rafIdRef.current = null;
      }
      document.removeEventListener('mousedown', handleMouseDown);
      document.removeEventListener('mouseup', handleMouseUp);
      document.removeEventListener('keyup', handleKeyUp);
      document.removeEventListener('selectionchange', handleSelectionChange);
      window.removeEventListener('resize', handleResize);
    };
  }, [updateSelectionPopover]);

  const handleQuoteSelectionClick = useCallback(() => {
    if (!selectionPopover) return;
    const text = selectionPopover.text;
    setSelectionState(null);
    const selection = window.getSelection();
    if (selection) {
      selection.removeAllRanges();
    }
    onQuoteText(text);
  }, [onQuoteText, selectionPopover]);

  const handleAskBtwSelectionClick = useCallback(() => {
    if (!selectionPopover || !onAskBtw) return;
    const text = selectionPopover.text;
    setSelectionState(null);
    const selection = window.getSelection();
    if (selection) {
      selection.removeAllRanges();
    }
    onAskBtw(text);
  }, [onAskBtw, selectionPopover]);

  const handleScroll = (e: UIEvent<HTMLDivElement>) => {
    if (e.target !== e.currentTarget) return;
    const el = scrollRef.current;
    if (!el) return;
    const distanceFromBottom = el.scrollHeight - el.scrollTop - el.clientHeight;
    if (el.scrollTop < prevOuterScrollTopRef.current - 1) {
      stickToBottomRef.current = distanceFromBottom <= DETACH_SCROLL_UP_PX;
    } else if (distanceFromBottom <= AUTO_SCROLL_THRESHOLD_PX) {
      stickToBottomRef.current = true;
    }
    prevOuterScrollTopRef.current = el.scrollTop;
    if (!isPointerSelectingRef.current) {
      updateSelectionPopover();
    }
  };

  useLayoutEffect(() => {
    const hasLive = Boolean(liveStream);
    const queuedCount = queuedMessages?.length ?? 0;
    const chatChanged = chatId !== prevChatIdRef.current;
    const grewMessages = messages.length > prevMessageCountRef.current;
    const grewQueued = queuedCount > prevQueuedCountRef.current;
    const startedLive = hasLive && !prevHasLiveRef.current;

    if (chatChanged || grewMessages || grewQueued || startedLive) {
      stickToBottomRef.current = true;
    }

    prevChatIdRef.current = chatId;
    prevMessageCountRef.current = messages.length;
    prevQueuedCountRef.current = queuedCount;
    prevHasLiveRef.current = hasLive;

    const el = scrollRef.current;
    if (el && stickToBottomRef.current) {
      el.scrollTop = el.scrollHeight;
      prevOuterScrollTopRef.current = el.scrollTop;
    }
  }, [
    chatId,
    messages,
    queuedMessages,
    liveStream,
    effectiveGenerating,
    liveStream?.displayedContent,
    liveStream?.displayedThinking,
    liveStream?.activeStage,
    liveStream?.blocks,
  ]);

  if (loading && messages.length === 0 && !liveStream && !queuedMessages?.length) {
    return (
      <div className="message-scroll" ref={scrollRef} onScroll={handleScroll}>
        <div className="empty-state">
          <div className="loading-row">
            <Loader2 size={18} className="spin" />
            <span>Loading conversation...</span>
          </div>
        </div>
      </div>
    );
  }

  if (
    messages.length === 0 &&
    compactions.length === 0 &&
    !liveStream &&
    !effectiveGenerating &&
    !queuedMessages?.length
  ) {
    return (
      <div className="message-scroll" ref={scrollRef} onScroll={handleScroll}>
        <div className="empty-state">
          <h1 className="empty-state-title">{emptyTitle ?? 'HARNESS2000'}</h1>
          <p className="empty-state-subtitle">
            {emptySubtitle ??
              'Select a model below or configure a provider to start chatting.'}
          </p>
          {!hasProviders && (
            <button type="button" className="empty-state-btn" onClick={onOpenSettings}>
              <Settings size={15} aria-hidden="true" />
              <span>Open Settings</span>
            </button>
          )}
        </div>
      </div>
    );
  }

  const hasLiveBlocks = Boolean(liveStream?.blocks && liveStream.blocks.length > 0);
  const lastPersistedSeq = messages.length > 0 ? messages[messages.length - 1].seq : 0;
  const lastPersistedRole = messages.length > 0 ? messages[messages.length - 1].role : null;
  const liveTurnCompactions = liveStream
    ? compactions.filter(
        (c) =>
          c.after_seq > lastPersistedSeq ||
          (c.after_seq === lastPersistedSeq &&
            lastPersistedRole === 'user' &&
            typeof c.after_block_idx === 'number'),
      )
    : [];

  return (
    <div className="message-scroll" ref={scrollRef} onScroll={handleScroll}>
      <div className="message-column" ref={messageColumnRef}>
        <MessageHistory
          chatId={chatId}
          messages={messages}
          compactions={compactions}
          hasLiveStream={Boolean(liveStream)}
          disabledRewind={effectiveGenerating || Boolean(disableRewind)}
          hideRewind={hideRewind}
          onCopy={onCopy}
          onRewind={onRewind}
          onPreviewImages={onPreviewImages}
          onOpenAgentByHandle={onOpenAgentByHandle}
        />

        {liveStream && (
          <div className="message-assistant message-assistant-live">
            {hasLiveBlocks ? (
              renderLiveBlocks(
                chatId,
                liveStream,
                liveStream.blocks,
                onPreviewImages,
                liveTurnCompactions,
              )
            ) : (
              <>
                {liveStream.displayedThinking.length > 0 && (
                  <ThoughtsBlock
                    key={liveStream.totalStartedAtMs}
                    thinking={liveStream.displayedThinking}
                    isLiveThinking={liveStream.activeStage === 'thinking'}
                    autoScroll={
                      liveStream.activeStage === 'thinking' ||
                      liveStream.displayedThinking.length < liveStream.targetThinking.length
                    }
                    defaultOpen={
                      liveStream.activeStage === 'thinking' ||
                      liveStream.displayedContent.length === 0
                    }
                  />
                )}
                {liveStream.displayedContent.length > 0 && (
                  <MarkdownRenderer content={liveStream.displayedContent} streaming />
                )}
                {liveTurnCompactions.map((c) => (
                  <CompactedDivider key={c.id} compaction={c} />
                ))}
              </>
            )}
            <StageTimer live={liveStream} />
          </div>
        )}

        {queuedMessages &&
          queuedMessages.map((qm) => (
            <div key={qm.id} className="message-user" style={{ opacity: 0.72 }}>
              <div className="message-user-bubble">
                {qm.images.length > 0 && (
                  <div className="message-user-images">
                    {qm.images.map((img, idx) => (
                      <button
                        key={img.id}
                        type="button"
                        className="message-user-img-btn"
                        onClick={() =>
                          onPreviewImages(
                            qm.images.map((i) => ({ src: i.previewUrl, alt: i.filename })),
                            idx,
                          )
                        }
                        title={img.filename}
                        aria-label={`Preview ${img.filename}`}
                      >
                        <img src={img.previewUrl} alt={img.filename} loading="lazy" />
                      </button>
                    ))}
                  </div>
                )}
                {qm.segments.length > 0 && (
                  <div className="message-user-text">
                    {qm.segments.map((seg, idx) =>
                      seg.type === 'text' ? (
                        <span key={`qt-${idx}`}>{seg.text}</span>
                      ) : (
                        <span key={`qq-${idx}`} className="msg-quote-chip" title={seg.text}>
                          {formatQuotePreview(seg.text)}
                        </span>
                      ),
                    )}
                  </div>
                )}
              </div>
            </div>
          ))}

        {!liveStream && effectiveGenerating && (
          <div className="message-assistant message-assistant-live">
            <div className="timings-bar timings-bar-live" aria-live="polite">
              <span className="timings-total-wrap">
                <Loader2 size={12} className="spin" aria-hidden="true" />
                <span className="timings-total">Generating…</span>
              </span>
            </div>
          </div>
        )}
      </div>

      {selectionPopover && (
        <div
          ref={selectionPopoverRef}
          className="selection-quote-popover"
          style={{ top: selectionPopover.top, left: selectionPopover.left }}
          onMouseDown={(e) => {
            e.preventDefault();
            e.stopPropagation();
          }}
        >
          <button
            type="button"
            className="selection-popover-btn"
            onClick={handleQuoteSelectionClick}
            title="Quote selection in chat"
            aria-label="Quote selection in chat"
          >
            <QuoteMarkIcon />
            <span>Quote</span>
          </button>
          {onAskBtw && (
            <>
              <span className="selection-popover-sep" aria-hidden="true" />
              <button
                type="button"
                className="selection-popover-btn selection-popover-btn-btw"
                onClick={handleAskBtwSelectionClick}
                title="Open selection in a new /btw side chat"
                aria-label="Ask in /btw side chat"
              >
                <MessageSquarePlus size={13} aria-hidden="true" />
                <span>Ask /btw</span>
              </button>
            </>
          )}
        </div>
      )}
    </div>
  );
}
