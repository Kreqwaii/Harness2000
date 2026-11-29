import {
  memo,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
  type ReactNode,
  type RefObject,
  type TouchEvent as ReactTouchEvent,
  type UIEvent,
  type WheelEvent as ReactWheelEvent,
} from 'react';
import {
  AlertTriangle,
  ArrowDown,
  ArrowRightLeft,
  BellRing,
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
  RefreshCw,
  RotateCcw,
  Search,
  Send,
  Settings,
  ShieldCheck,
  Terminal,
  Trash2,
  Users,
  Volume2,
  Wrench,
  X,
} from 'lucide-react';
import { api } from '../api/client';
import { harnessActions } from '../state/store';
import type {
  ApprovalDecision,
  Compaction,
  LightboxImage,
  LiveStreamState,
  LiveTurnBlock,
  Message,
  MessageImage,
  OpenFileRequest,
  PendingApprovalInfo,
  QueuedSteerMessage,
  TurnBlock,
} from '../types';
import {
  formatQuotePreview,
  normalizeQuotedText,
  segmentsToClipboardText,
} from '../utils/segments';
import { ChangedFilesCard } from './ChangedFilesCard';
import { MarkdownRenderer } from './MarkdownRenderer';
import { StageTimer } from './StageTimer';

type OpenAgentHandler = (handle: string, fallbackHandle?: string) => boolean | void;

export interface MessageListProps {
  chatId?: string | null;
  projectPath?: string | null;
  messages: Message[];
  compactions?: Compaction[];
  queuedMessages?: QueuedSteerMessage[];
  pendingApprovals?: PendingApprovalInfo[];
  liveStream: LiveStreamState | null;
  isGenerating?: boolean;
  disableRewind?: boolean;
  rewindDisabledTitle?: string;
  loading: boolean;
  hideRewind?: boolean;
  emptyTitle?: string;
  emptySubtitle?: string;
  onCopy: (text: string) => void;
  onRewind: (seq: number, toolCallId?: string) => void;
  onQuoteText: (text: string) => void;
  onAskBtw?: (text: string) => void;
  onPreviewImages: (images: LightboxImage[], index: number) => void;
  onOpenAgentByHandle?: OpenAgentHandler;
  onOpenFile?: (req: OpenFileRequest) => void;
  onOpenBrowserUrl?: (url: string) => void;
  hasProviders: boolean;
  onOpenSettings: () => void;
}

const COPY_FEEDBACK_MS = 1800;
const REATTACH_BOTTOM_THRESHOLD_PX = 20;
const SCROLL_BOTTOM_BTN_THRESHOLD_PX = 180;
const TOUCH_DETACH_DELTA_PX = 3;
const SCROLL_DELTA_EPSILON_PX = 0.5;
const VIRTUALIZATION_THRESHOLD = 24;
const OVERSCAN_PX = 1000;
const MAX_CACHED_CHATS = 16;
const DEFAULT_COLUMN_GAP_PX = 18;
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

const globalHeightCacheByChat = new Map<string, Map<string, number>>();
const globalSpoilerOpenCacheByChat = new Map<string, Set<string>>();

function getOrCreateChatHeightMap(chatKey: string): Map<string, number> {
  let map = globalHeightCacheByChat.get(chatKey);
  if (map) {
    globalHeightCacheByChat.delete(chatKey);
    globalHeightCacheByChat.set(chatKey, map);
    return map;
  }
  map = new Map<string, number>();
  globalHeightCacheByChat.set(chatKey, map);
  while (globalHeightCacheByChat.size > MAX_CACHED_CHATS) {
    const oldestKey = globalHeightCacheByChat.keys().next().value;
    if (oldestKey === undefined) break;
    globalHeightCacheByChat.delete(oldestKey);
  }
  return map;
}

function getOrCreateChatSpoilerSet(chatKey: string): Set<string> {
  let set = globalSpoilerOpenCacheByChat.get(chatKey);
  if (set) {
    globalSpoilerOpenCacheByChat.delete(chatKey);
    globalSpoilerOpenCacheByChat.set(chatKey, set);
    return set;
  }
  set = new Set<string>();
  globalSpoilerOpenCacheByChat.set(chatKey, set);
  while (globalSpoilerOpenCacheByChat.size > MAX_CACHED_CHATS) {
    const oldestKey = globalSpoilerOpenCacheByChat.keys().next().value;
    if (oldestKey === undefined) break;
    globalSpoilerOpenCacheByChat.delete(oldestKey);
  }
  return set;
}

function estimateVirtualRowHeight(
  msg: Message,
  postCompactionsCount: number,
  midCompactionsCount: number,
  columnGapPx: number,
): number {
  let height: number;
  if (msg.role === 'user') {
    if (msg.wakeup_source) {
      height = 38;
    } else {
      const textLen = msg.content.length;
      const newlineCount = (msg.content.match(/\n/g) ?? []).length;
      const lines = Math.max(1, Math.ceil(textLen / 64) + newlineCount);
      const imageExtra = (msg.images?.length ?? 0) > 0 ? 140 : 0;
      height = 56 + lines * 21 + imageExtra;
    }
  } else {
    height = 48;
    const blocks = msg.blocks;
    if (Array.isArray(blocks) && blocks.length > 0) {
      for (let i = 0; i < blocks.length; i += 1) {
        const block = blocks[i];
        if (block.type === 'thinking') {
          if (block.content.trim().length > 0) height += 36;
        } else if (block.type === 'tool_call') {
          height += block.name === 'Ask_Choice' ? 148 : 36;
        } else if (block.type === 'wakeup') {
          height += 38;
        } else if (block.type === 'retry') {
          height += 36;
        } else if (block.content.length > 0) {
          const newlineCount = (block.content.match(/\n/g) ?? []).length;
          const lines = Math.max(1, Math.ceil(block.content.length / 72) + newlineCount * 0.85);
          height += 18 + lines * 22;
        }
      }
    } else {
      if (msg.thinking.trim().length > 0) height += 36;
      if (msg.content.length > 0) {
        const newlineCount = (msg.content.match(/\n/g) ?? []).length;
        const lines = Math.max(1, Math.ceil(msg.content.length / 72) + newlineCount * 0.85);
        height += 18 + lines * 22;
      }
    }
    if (midCompactionsCount > 0) {
      height += midCompactionsCount * 36;
    }
  }

  if (postCompactionsCount > 0) {
    height += postCompactionsCount * (32 + columnGapPx);
  }
  return Math.max(36, Math.round(height));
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
    case 'Manage_Tasks':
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
    case 'Create_Chat':
      return <MessageSquarePlus size={13} aria-hidden="true" />;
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
    case 'Manage_Mcp':
      return <Plug size={13} aria-hidden="true" />;
    case 'Notify_Owner_Urgent':
      return <BellRing size={13} aria-hidden="true" />;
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

function extractTaskWakeupParts(
  wakeupSource: string,
  content: string,
): {
  kind: 'continue' | 'verify' | 'retry';
  label: string;
  preview: string;
  body: string;
} {
  const lines = content.split(/\r?\n/);
  const firstLine = lines[0]?.trim() ?? '';
  const isVerify =
    wakeupSource.startsWith('tasks:verify:') || firstLine === '[Final Verification]';
  const isRetry =
    wakeupSource.startsWith('tasks:retry:') || firstLine === '[Task Recovery]';

  const hasHeader =
    firstLine === '[Task Verification]' ||
    firstLine === '[Final Verification]' ||
    firstLine === '[Task Recovery]';
  const cleanedLines = hasHeader ? lines.slice(1) : lines;
  const body = cleanedLines.join('\n').trim();

  if (isVerify) {
    const parts = wakeupSource.split(':');
    const passNum = parts.length >= 3 && /^\d+$/.test(parts[2]) ? Number(parts[2]) : null;
    const label = passNum ? `Final verification · pass ${passNum}` : 'Final verification';
    const summaryLine = cleanedLines.find((line) => line.trim().length > 0 && !line.trim().startsWith('- ['));
    const rawPreview = summaryLine
      ? summaryLine.trim().replace(/^[-*]\s+/, '')
      : 'Review completed tasks and confirm verification';
    const preview = rawPreview.length > 84 ? `${rawPreview.slice(0, 81)}...` : rawPreview;
    return { kind: 'verify', label, preview, body: body || content.trim() };
  }

  if (isRetry) {
    const parts = wakeupSource.split(':');
    const attemptNum = parts.length >= 3 && /^\d+$/.test(parts[2]) ? Number(parts[2]) : null;
    const label = attemptNum ? `Auto-retry · attempt ${attemptNum}` : 'Auto-retry';
    const errorLine = cleanedLines.find((line) => line.trim().startsWith('Previous error:'));
    const firstNonEmpty = cleanedLines.find((line) => line.trim().length > 0);
    const rawPreview = errorLine
      ? errorLine.trim().replace(/^Previous error:\s*/, '')
      : firstNonEmpty?.trim() || 'Resuming active tasks after transient error';
    const preview = rawPreview.length > 84 ? `${rawPreview.slice(0, 81)}...` : rawPreview;
    return { kind: 'retry', label, preview, body: body || content.trim() };
  }

  const bulletLine = cleanedLines.find((line) => line.trim().startsWith('- ['));
  const rawPreview = bulletLine
    ? bulletLine.trim().replace(/^-\s*\[[^\]]+\]\s*/, '')
    : 'Continue remaining tasks before finishing';
  const preview =
    rawPreview.length > 84 ? `${rawPreview.slice(0, 81)}...` : rawPreview;
  return { kind: 'continue', label: 'Tasks', preview, body: body || content.trim() };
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
  spoilerId?: string;
  persistedOpen?: boolean;
  onToggleSpoiler?: (spoilerId: string, nextOpen: boolean) => void;
  thinking: string;
  isLiveThinking: boolean;
  autoScroll?: boolean;
  defaultOpen: boolean;
}

const ThoughtsBlock = memo(function ThoughtsBlock({
  spoilerId,
  persistedOpen,
  onToggleSpoiler,
  thinking,
  isLiveThinking,
  autoScroll,
  defaultOpen,
}: ThoughtsBlockProps) {
  const [manualOpen, setManualOpen] = useState<boolean | null>(null);
  const bodyRef = useRef<HTMLDivElement | null>(null);
  const stickToBottomRef = useRef<boolean>(true);
  const prevScrollTopRef = useRef<number>(0);
  const autoScrollRafRef = useRef<number | null>(null);
  const isTouchingRef = useRef<boolean>(false);
  const touchMinYRef = useRef<number | null>(null);
  const isProgrammaticScrollRef = useRef<boolean>(false);

  const isOpen =
    manualOpen !== null
      ? manualOpen
      : persistedOpen !== undefined
        ? persistedOpen
        : defaultOpen;
  const shouldAutoScroll = autoScroll ?? isLiveThinking;

  const applyProgrammaticBodyScroll = useCallback((el: HTMLDivElement, nextTop: number) => {
    const prevTop = el.scrollTop;
    isProgrammaticScrollRef.current = true;
    el.scrollTop = nextTop;
    const appliedTop = el.scrollTop;
    prevScrollTopRef.current = appliedTop;
    if (Math.abs(appliedTop - prevTop) < SCROLL_DELTA_EPSILON_PX) {
      isProgrammaticScrollRef.current = false;
    } else {
      requestAnimationFrame(() => {
        isProgrammaticScrollRef.current = false;
      });
    }
  }, []);

  const scheduleBodyScrollToBottom = useCallback(() => {
    if (
      !stickToBottomRef.current ||
      isTouchingRef.current ||
      autoScrollRafRef.current !== null
    ) {
      return;
    }
    autoScrollRafRef.current = requestAnimationFrame(() => {
      autoScrollRafRef.current = null;
      const el = bodyRef.current;
      if (!el || !stickToBottomRef.current || isTouchingRef.current) return;
      applyProgrammaticBodyScroll(el, el.scrollHeight);
    });
  }, [applyProgrammaticBodyScroll]);

  const handleBodyScroll = () => {
    const el = bodyRef.current;
    if (!el) return;
    if (isProgrammaticScrollRef.current) {
      isProgrammaticScrollRef.current = false;
      prevScrollTopRef.current = el.scrollTop;
      return;
    }
    const distanceFromBottom = el.scrollHeight - el.scrollTop - el.clientHeight;
    const delta = el.scrollTop - prevScrollTopRef.current;
    if (delta < -SCROLL_DELTA_EPSILON_PX && distanceFromBottom > 2) {
      stickToBottomRef.current = false;
      if (autoScrollRafRef.current !== null) {
        cancelAnimationFrame(autoScrollRafRef.current);
        autoScrollRafRef.current = null;
      }
    } else if (
      delta > SCROLL_DELTA_EPSILON_PX &&
      distanceFromBottom <= REATTACH_BOTTOM_THRESHOLD_PX
    ) {
      stickToBottomRef.current = true;
    }
    prevScrollTopRef.current = el.scrollTop;
  };

  const handleBodyTouchStart = (e: ReactTouchEvent<HTMLDivElement>) => {
    isTouchingRef.current = true;
    touchMinYRef.current = e.touches.length > 0 ? e.touches[0].clientY : null;
  };

  const handleBodyTouchMove = (e: ReactTouchEvent<HTMLDivElement>) => {
    if (e.touches.length === 0) return;
    const currentY = e.touches[0].clientY;
    if (touchMinYRef.current === null) {
      touchMinYRef.current = currentY;
      return;
    }
    if (currentY < touchMinYRef.current) {
      touchMinYRef.current = currentY;
    } else if (currentY - touchMinYRef.current >= TOUCH_DETACH_DELTA_PX) {
      stickToBottomRef.current = false;
      if (autoScrollRafRef.current !== null) {
        cancelAnimationFrame(autoScrollRafRef.current);
        autoScrollRafRef.current = null;
      }
    }
  };

  const handleBodyTouchEnd = (e: ReactTouchEvent<HTMLDivElement>) => {
    if (e.touches.length > 0) return;
    isTouchingRef.current = false;
    touchMinYRef.current = null;
    if (stickToBottomRef.current && shouldAutoScroll && isOpen) {
      scheduleBodyScrollToBottom();
    }
  };

  const handleBodyTouchCancel = () => {
    isTouchingRef.current = false;
    touchMinYRef.current = null;
  };

  const handleBodyWheel = (e: ReactWheelEvent<HTMLDivElement>) => {
    if (e.deltaY < 0) {
      stickToBottomRef.current = false;
      if (autoScrollRafRef.current !== null) {
        cancelAnimationFrame(autoScrollRafRef.current);
        autoScrollRafRef.current = null;
      }
    }
  };

  useEffect(() => {
    if (!shouldAutoScroll || !isOpen) {
      if (autoScrollRafRef.current !== null) {
        cancelAnimationFrame(autoScrollRafRef.current);
        autoScrollRafRef.current = null;
      }
      return;
    }
    scheduleBodyScrollToBottom();
  }, [thinking, isOpen, shouldAutoScroll, scheduleBodyScrollToBottom]);

  useEffect(() => {
    return () => {
      if (autoScrollRafRef.current !== null) {
        cancelAnimationFrame(autoScrollRafRef.current);
        autoScrollRafRef.current = null;
      }
    };
  }, []);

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
          if (spoilerId && onToggleSpoiler) {
            onToggleSpoiler(spoilerId, nextOpen);
          }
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
        <div
          className="thoughts-body"
          ref={bodyRef}
          onScroll={handleBodyScroll}
          onTouchStart={handleBodyTouchStart}
          onTouchMove={handleBodyTouchMove}
          onTouchEnd={handleBodyTouchEnd}
          onTouchCancel={handleBodyTouchCancel}
          onWheel={handleBodyWheel}
        >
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
  isHistoricalSettled?: boolean;
}

const ChoiceToolCard = memo(function ChoiceToolCard({
  chatId,
  toolCallId,
  parsed,
  result,
  isError,
  isHistoricalSettled = false,
}: ChoiceToolCardProps) {
  const [submittingChoice, setSubmittingChoice] = useState<string | null>(null);
  const [submittedChoice, setSubmittedChoice] = useState<string | null>(null);
  const [submitError, setSubmitError] = useState<string | null>(null);

  const isPending = !isHistoricalSettled && (result === null || result === undefined);
  const selectedOption =
    typeof result === 'string' && result.startsWith('Selected: ')
      ? result.slice('Selected: '.length).trim()
      : null;
  const isCustomAnswered =
    typeof result === 'string' &&
    !result.startsWith('Selected: ') &&
    result.includes('custom message');
  const isCancelled =
    (isHistoricalSettled && (result === null || result === undefined)) ||
    (typeof result === 'string' &&
      !result.startsWith('Selected: ') &&
      !isCustomAnswered &&
      (isError || result.length > 0));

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

function formatApprovalTitle(action: string): string {
  switch (action) {
    case 'powershell':
      return 'Run command';
    case 'powershell_detached':
      return 'Run detached command';
    case 'background_terminal':
      return 'Start background terminal';
    case 'terminal_stdin':
      return 'Send input to terminal';
    case 'terminal_kill':
      return 'Stop terminal';
    default:
      return 'Confirm terminal action';
  }
}

interface TerminalApprovalCardProps {
  chatId?: string | null;
  approval: PendingApprovalInfo;
}

const TerminalApprovalCard = memo(function TerminalApprovalCard({
  chatId,
  approval,
}: TerminalApprovalCardProps) {
  const [submitting, setSubmitting] = useState<ApprovalDecision | null>(null);
  const [submitted, setSubmitted] = useState<ApprovalDecision | null>(null);
  const [error, setError] = useState<string | null>(null);

  const handleDecision = async (decision: ApprovalDecision) => {
    if (!chatId || submitting !== null || submitted !== null) return;
    setSubmitting(decision);
    setError(null);
    try {
      await api.submitToolApproval(chatId, approval.tool_call_id, decision);
      setSubmitted(decision);
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Failed to submit decision');
    } finally {
      setSubmitting(null);
    }
  };

  const isLocked = submitting !== null || submitted !== null || !chatId;

  return (
    <div className="approval-card" data-approval-tool-id={approval.tool_call_id}>
      <div className="approval-header">
        <span className="approval-title">
          <Terminal size={14} aria-hidden="true" />
          <span>{formatApprovalTitle(approval.action)}</span>
        </span>
        <span className="approval-badge">Approval required</span>
      </div>

      <pre className="approval-command">
        <code>{approval.command}</code>
      </pre>

      {approval.action === 'terminal_stdin' && approval.input != null && (
        <div className="approval-input-block">
          <div className="approval-field-label">Input to send</div>
          <pre className="approval-command">
            <code>{approval.input}</code>
          </pre>
        </div>
      )}

      {(approval.cwd ||
        approval.terminal_id ||
        approval.detached ||
        approval.action === 'background_terminal') && (
        <div className="approval-meta">
          {approval.cwd && <span>cwd: {approval.cwd}</span>}
          {approval.terminal_id && <span>terminal: {approval.terminal_id}</span>}
          {approval.detached && <span>detached</span>}
          {approval.action === 'background_terminal' && (
            <span>{approval.wake_on_exit ? 'wake on exit' : 'no auto-wake'}</span>
          )}
        </div>
      )}

      {error && <div className="approval-error">{error}</div>}

      <div className="approval-actions">
        <button
          type="button"
          className="approval-btn approval-btn-approve"
          disabled={isLocked}
          onClick={() => void handleDecision('approve')}
        >
          {submitting === 'approve' ? (
            <Loader2 size={14} className="spin" aria-hidden="true" />
          ) : (
            <Check size={14} aria-hidden="true" />
          )}
          <span>{submitted === 'approve' ? 'Approved' : 'Approve'}</span>
        </button>
        <button
          type="button"
          className="approval-btn approval-btn-deny"
          disabled={isLocked}
          onClick={() => void handleDecision('deny')}
        >
          {submitting === 'deny' ? (
            <Loader2 size={14} className="spin" aria-hidden="true" />
          ) : (
            <X size={14} aria-hidden="true" />
          )}
          <span>{submitted === 'deny' ? 'Denied' : 'Deny'}</span>
        </button>
      </div>
    </div>
  );
});

const AGENT_LINK_TOOLS = new Set([
  'Spawn_Subagent',
  'Send_Agent_Message',
  'Read_Agent_Chat',
  'Stop_Subagent',
  'Manage_Mcp',
]);

interface ToolAgentSummaryLink {
  before: string;
  label: string;
  after: string;
  ref: string;
  fallbackRef?: string;
}

function extractToolAgentSummaryLink(
  name: string,
  summary: string,
  result?: string | null,
): ToolAgentSummaryLink | null {
  if (!summary || !AGENT_LINK_TOOLS.has(name)) {
    return null;
  }
  if (name === 'Spawn_Subagent') {
    const m = summary.match(/^(@[^\s·]+)(.*)$/);
    if (!m) return null;
    const handleFromSummary = m[1].slice(1);
    const idMatch = result?.match(
      /(?:Spawned subagent|Subagent)\s+'@?[^']+'\s+\(id:\s*([0-9a-f-]{8,36})/i,
    );
    return {
      before: '',
      label: m[1],
      after: m[2],
      ref: idMatch ? idMatch[1] : handleFromSummary,
      fallbackRef: idMatch ? handleFromSummary : undefined,
    };
  }
  if (name === 'Send_Agent_Message') {
    const m = summary.match(/^(->\s*)(@[^\s:]+)(.*)$/);
    if (!m) return null;
    return {
      before: m[1],
      label: m[2],
      after: m[3],
      ref: m[2].slice(1),
    };
  }
  if (name === 'Stop_Subagent') {
    const m = summary.match(/^(@\S+)(.*)$/);
    if (!m) return null;
    return {
      before: '',
      label: m[1],
      after: m[2],
      ref: m[1].slice(1),
    };
  }
  if (name === 'Read_Agent_Chat') {
    const m = summary.match(/^(chat\s+)(\S+)(.*)$/);
    if (!m) return null;
    return {
      before: m[1],
      label: m[2],
      after: m[3],
      ref: m[2].replace(/^@/, ''),
    };
  }
  if (name === 'Manage_Mcp') {
    const m = summary.match(/^(.*\()(@[^\s)]+)(\))$/);
    if (!m) return null;
    const target = m[2].slice(1);
    const lower = target.toLowerCase();
    if (lower === 'all_subagents' || lower === 'self') return null;
    return {
      before: m[1],
      label: m[2],
      after: m[3],
      ref: target,
    };
  }
  return null;
}

interface ToolCallBlockProps {
  chatId?: string | null;
  messageId?: string;
  toolCallId?: string;
  truncated?: boolean;
  spoilerId?: string;
  persistedOpen?: boolean;
  onToggleSpoiler?: (spoilerId: string, nextOpen: boolean) => void;
  name: string;
  summary: string;
  argumentsText: string;
  result?: string | null;
  isError: boolean;
  durationMs?: number | null;
  isRunning?: boolean;
  image?: MessageImage | null;
  images?: MessageImage[];
  onPreviewImages: (images: LightboxImage[], index: number) => void;
  onOpenAgentByHandle?: OpenAgentHandler;
  onRewind?: () => void;
  disableRewind?: boolean;
  rewindDisabledTitle?: string;
}

const ToolCallBlock = memo(function ToolCallBlock({
  chatId,
  messageId,
  toolCallId,
  truncated,
  spoilerId,
  persistedOpen,
  onToggleSpoiler,
  name,
  summary,
  argumentsText,
  result,
  isError,
  durationMs,
  isRunning,
  image,
  images,
  onPreviewImages,
  onOpenAgentByHandle,
  onRewind,
  disableRewind,
  rewindDisabledTitle,
}: ToolCallBlockProps) {
  const [localOpen, setLocalOpen] = useState<boolean | null>(null);
  const [completedDetailKey, setCompletedDetailKey] = useState<string | null>(null);
  const isOpen = localOpen !== null ? localOpen : (persistedOpen ?? false);
  const running = isRunning ?? result == null;
  const formattedArgs = isOpen ? formatToolArguments(argumentsText) : '';
  const displayName = formatToolDisplayName(name);
  const agentLink = useMemo(
    () => (onOpenAgentByHandle ? extractToolAgentSummaryLink(name, summary, result) : null),
    [name, summary, result, onOpenAgentByHandle],
  );
  const detailRequestKey =
    isOpen && truncated && chatId && messageId && toolCallId
      ? `${chatId}:${messageId}:${toolCallId}`
      : null;
  const loadingFullOutput =
    detailRequestKey !== null && completedDetailKey !== detailRequestKey;

  useEffect(() => {
    if (!detailRequestKey || !chatId || !messageId || !toolCallId) {
      return;
    }
    let cancelled = false;
    void harnessActions.loadToolCallDetail(chatId, messageId, toolCallId).finally(() => {
      if (!cancelled) {
        setCompletedDetailKey(detailRequestKey);
      }
    });
    return () => {
      cancelled = true;
    };
  }, [detailRequestKey, chatId, messageId, toolCallId]);

  const handleToggle = () => {
    const nextOpen = !isOpen;
    if (nextOpen) {
      setCompletedDetailKey(null);
    }
    setLocalOpen(nextOpen);
    if (spoilerId && onToggleSpoiler) {
      onToggleSpoiler(spoilerId, nextOpen);
    }
  };

  return (
    <div className="tool-box">
      <div className="tool-header-row">
        <button
          type="button"
          className={`tool-header${running ? ' active' : ''}`}
          onClick={handleToggle}
          aria-expanded={isOpen}
        >
          {renderToolIcon(name, running)}
          <span className="tool-name">{displayName}</span>
          <span className="tool-summary" title={summary}>
            {agentLink && onOpenAgentByHandle ? (
              <>
                {agentLink.before}
                <span
                  className="tool-agent-link"
                  title={`Open ${agentLink.label}`}
                  onClick={(e) => {
                    const opened = onOpenAgentByHandle(agentLink.ref, agentLink.fallbackRef);
                    if (opened !== false) {
                      e.stopPropagation();
                      e.preventDefault();
                    }
                  }}
                >
                  {agentLink.label}
                </span>
                {agentLink.after}
              </>
            ) : (
              summary
            )}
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
        {onRewind && !running && (
          <button
            type="button"
            className="tool-rewind-btn"
            disabled={disableRewind}
            title={
              disableRewind
                ? (rewindDisabledTitle ?? 'Cannot rewind while generating')
                : 'Rewind to before this tool'
            }
            aria-label="Rewind to before this tool"
            onClick={(e) => {
              e.stopPropagation();
              if (!disableRewind) onRewind();
            }}
          >
            <RotateCcw size={12} aria-hidden="true" />
          </button>
        )}
      </div>
      {isOpen && (
        <div className="tool-body">
          <pre className="tool-pre">{formattedArgs}</pre>
          {(() => {
            const mediaList =
              images && images.length > 0 ? images : image ? [image] : [];
            if (mediaList.length === 0) return null;
            const lightboxList: LightboxImage[] = mediaList.map((m) => ({
              src: m.url,
              alt: m.filename,
              mimeType: m.mime_type,
            }));
            return (
              <div className="tool-image-row">
                {mediaList.map((mediaItem, mediaIdx) => (
                  <MediaAttachmentPreview
                    key={mediaItem.id || `${mediaItem.url}-${mediaIdx}`}
                    media={mediaItem}
                    variant="tool"
                    onOpenImage={() => onPreviewImages(lightboxList, mediaIdx)}
                  />
                ))}
              </div>
            );
          })()}
          {result != null && (
            <pre className={`tool-pre${isError ? ' error' : ''}`}>
              {result.length > 0 ? result : '(empty output)'}
            </pre>
          )}
          {truncated && loadingFullOutput && (
            <div
              style={{
                display: 'flex',
                alignItems: 'center',
                gap: '6px',
                fontSize: '11px',
                color: 'var(--text-muted)',
                paddingTop: '2px',
              }}
            >
              <Loader2 size={11} className="spin" aria-hidden="true" />
              <span>Loading full output…</span>
            </div>
          )}
        </div>
      )}
    </div>
  );
});

interface WakeupNoticeBlockProps {
  spoilerId?: string;
  persistedOpen?: boolean;
  onToggleSpoiler?: (spoilerId: string, nextOpen: boolean) => void;
  wakeupSource: string;
  content: string;
  onOpenAgentByHandle?: OpenAgentHandler;
  onOpenFile?: (req: OpenFileRequest) => void;
  onOpenBrowserUrl?: (url: string) => void;
}

const WakeupNoticeBlock = memo(function WakeupNoticeBlock({
  spoilerId,
  persistedOpen,
  onToggleSpoiler,
  wakeupSource,
  content,
  onOpenAgentByHandle,
  onOpenFile,
  onOpenBrowserUrl,
}: WakeupNoticeBlockProps) {
  const [localOpen, setLocalOpen] = useState<boolean | null>(null);
  const isOpen = localOpen !== null ? localOpen : (persistedOpen ?? false);

  const handleToggle = () => {
    const nextOpen = !isOpen;
    setLocalOpen(nextOpen);
    if (spoilerId && onToggleSpoiler) {
      onToggleSpoiler(spoilerId, nextOpen);
    }
  };

  if (wakeupSource.startsWith('tasks:')) {
    const { kind, label, preview, body } = extractTaskWakeupParts(wakeupSource, content);
    const toneClass = kind === 'retry' ? ' tone-amber' : '';
    return (
      <div className="wakeup-row agent-wakeup-row">
        <div className="agent-wakeup-bar">
          <button
            type="button"
            className="wakeup-header"
            onClick={handleToggle}
            aria-expanded={isOpen}
          >
            {kind === 'verify' ? (
              <ShieldCheck size={13} className="task-wakeup-icon" aria-hidden="true" />
            ) : kind === 'retry' ? (
              <RefreshCw size={13} className="task-wakeup-icon tone-amber" aria-hidden="true" />
            ) : (
              <ListChecks size={13} className="task-wakeup-icon" aria-hidden="true" />
            )}
            <span className={`task-wakeup-label${toneClass}`}>{label}</span>
            <span className="tool-summary" title={preview}>
              {preview}
            </span>
            {isOpen ? (
              <ChevronDown size={14} aria-hidden="true" />
            ) : (
              <ChevronRight size={14} aria-hidden="true" />
            )}
          </button>
        </div>
        {isOpen && (
          <div className="agent-wakeup-body">
            <MarkdownRenderer
              content={body}
              onOpenFile={onOpenFile}
              onOpenBrowserUrl={onOpenBrowserUrl}
            />
          </div>
        )}
      </div>
    );
  }

  if (wakeupSource.startsWith('agent:')) {
    const { senderHandle, isAutoFinish, body, preview } = extractAgentWakeupParts(
      wakeupSource,
      content,
    );

    return (
      <div className="wakeup-row agent-wakeup-row">
        <div className="agent-wakeup-bar">
          <button
            type="button"
            className="wakeup-header"
            onClick={handleToggle}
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
          <div className="agent-wakeup-body">
            <MarkdownRenderer
              content={body}
              onOpenFile={onOpenFile}
              onOpenBrowserUrl={onOpenBrowserUrl}
            />
          </div>
        )}
      </div>
    );
  }

  const summary = parseWakeupSummary(content);
  return (
    <div className="wakeup-row">
      <button
        type="button"
        className="wakeup-header"
        onClick={handleToggle}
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
          <pre className="tool-pre">{content}</pre>
        </div>
      )}
    </div>
  );
});

function formatRetryShortReason(reason: string): string {
  const trimmed = reason.trim();
  const filterPrefix = 'Upstream content filter blocked response:';
  if (trimmed.startsWith(filterPrefix)) {
    const rest = trimmed.slice(filterPrefix.length).trim();
    if (rest.length > 0) return rest;
  }
  return trimmed || 'Upstream retry';
}

function formatRetryDelayLabel(delayMs: number): string {
  if (delayMs >= 1000) {
    return `${(delayMs / 1000).toFixed(1)}s`;
  }
  return `${delayMs}ms`;
}

interface RetryNoticeBlockProps {
  spoilerId?: string;
  persistedOpen?: boolean;
  onToggleSpoiler?: (spoilerId: string, open: boolean) => void;
  attempt: number;
  maxAttempts?: number | null;
  delayMs: number;
  reason: string;
  detail?: string | null;
}

const RetryNoticeBlock = memo(function RetryNoticeBlock({
  spoilerId,
  persistedOpen,
  onToggleSpoiler,
  attempt,
  maxAttempts,
  delayMs,
  reason,
  detail,
}: RetryNoticeBlockProps) {
  const [localOpen, setLocalOpen] = useState<boolean | null>(null);
  const isOpen = localOpen !== null ? localOpen : (persistedOpen ?? false);

  const handleToggle = () => {
    const nextOpen = !isOpen;
    setLocalOpen(nextOpen);
    if (spoilerId && onToggleSpoiler) {
      onToggleSpoiler(spoilerId, nextOpen);
    }
  };

  const isTerminalBlock = attempt === 0;
  const toneClass = isTerminalBlock ? ' tone-red' : ' tone-amber';
  const label = isTerminalBlock
    ? 'Blocked'
    : typeof maxAttempts === 'number' && maxAttempts > 0
      ? `Retry ${attempt}/${maxAttempts}`
      : `Retry #${attempt}`;
  const shortReason = formatRetryShortReason(reason);
  const detailParts: string[] = [];
  if (reason.trim().length > 0) {
    detailParts.push(reason.trim());
  }
  if (detail && detail.trim().length > 0) {
    detailParts.push(detail.trim());
  } else if (delayMs > 0) {
    detailParts.push(`Retrying in ${formatRetryDelayLabel(delayMs)}.`);
  }
  const fullDetail = detailParts.join('\n\n');

  return (
    <div className="wakeup-row agent-wakeup-row">
      <div className="agent-wakeup-bar">
        <button
          type="button"
          className="wakeup-header"
          onClick={handleToggle}
          aria-expanded={isOpen}
        >
          {isTerminalBlock ? (
            <AlertTriangle size={13} className={`task-wakeup-icon${toneClass}`} aria-hidden="true" />
          ) : (
            <RefreshCw size={13} className={`task-wakeup-icon${toneClass}`} aria-hidden="true" />
          )}
          <span className={`task-wakeup-label${toneClass}`}>{label}</span>
          <span className="tool-summary" title={reason}>
            {shortReason}
          </span>
          {isOpen ? (
            <ChevronDown size={14} aria-hidden="true" />
          ) : (
            <ChevronRight size={14} aria-hidden="true" />
          )}
        </button>
      </div>
      {isOpen && (
        <div className="agent-wakeup-body">
          <pre className="retry-notice-detail">{fullDetail}</pre>
        </div>
      )}
    </div>
  );
});

interface UserMessageRowProps {
  msg: Message;
  disabledRewind: boolean;
  rewindDisabledTitle?: string;
  hideRewind?: boolean;
  onCopy: (text: string) => void;
  onRewind: (seq: number, toolCallId?: string) => void;
  onPreviewImages: (images: LightboxImage[], index: number) => void;
}

const UserMessageRow = memo(function UserMessageRow({
  msg,
  disabledRewind,
  rewindDisabledTitle,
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
            title={disabledRewind ? (rewindDisabledTitle ?? 'Cannot rewind while generating') : 'Rewind to this message'}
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
  spoilerId,
  persistedOpen,
  onToggleSpoiler,
  onOpenFile,
  onOpenBrowserUrl,
}: {
  compaction: Compaction;
  spoilerId?: string;
  persistedOpen?: boolean;
  onToggleSpoiler?: (spoilerId: string, nextOpen: boolean) => void;
  onOpenFile?: (req: OpenFileRequest) => void;
  onOpenBrowserUrl?: (url: string) => void;
}) {
  const [localOpen, setLocalOpen] = useState<boolean | null>(null);
  const isOpen = localOpen !== null ? localOpen : (persistedOpen ?? false);

  const handleToggle = () => {
    const nextOpen = !isOpen;
    setLocalOpen(nextOpen);
    if (spoilerId && onToggleSpoiler) {
      onToggleSpoiler(spoilerId, nextOpen);
    }
  };

  return (
    <div className="compacted-divider" data-compaction-id={compaction.id}>
      <span className="compacted-divider-line" aria-hidden="true" />
      <button
        type="button"
        className="compacted-divider-btn"
        aria-expanded={isOpen}
        onClick={handleToggle}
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
          <MarkdownRenderer
            content={compaction.summary}
            onOpenFile={onOpenFile}
            onOpenBrowserUrl={onOpenBrowserUrl}
          />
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
  onOpenAgentByHandle?: OpenAgentHandler,
  isSpoilerOpen?: (spoilerId: string) => boolean,
  onToggleSpoiler?: (spoilerId: string, nextOpen: boolean) => void,
  onOpenFile?: (req: OpenFileRequest) => void,
  onOpenBrowserUrl?: (url: string) => void,
  msgSeq?: number,
  onRewind?: (seq: number, toolCallId?: string) => void,
  hideRewind?: boolean,
  disabledRewind?: boolean,
  rewindDisabledTitle?: string,
) {
  const hasCompactions = Boolean(midTurnCompactions && midTurnCompactions.length > 0);
  const leadingCompactions = hasCompactions
    ? midTurnCompactions!.filter((c) => (c.after_block_idx ?? 0) <= 0)
    : [];

  return (
    <>
      {leadingCompactions.map((c) => {
        const compactionSpoilerId = `compaction:${c.id}`;
        return (
          <CompactedDivider
            key={c.id}
            compaction={c}
            spoilerId={compactionSpoilerId}
            persistedOpen={isSpoilerOpen ? isSpoilerOpen(compactionSpoilerId) : undefined}
            onToggleSpoiler={onToggleSpoiler}
            onOpenFile={onOpenFile}
            onOpenBrowserUrl={onOpenBrowserUrl}
          />
        );
      })}
      {blocks.map((block, idx) => {
        let blockNode = null;
        if (block.type === 'thinking') {
          if (block.content.trim().length > 0) {
            const thinkingSpoilerId = `thinking:${msgId}:${idx}`;
            blockNode = (
              <ThoughtsBlock
                key={`${msgId}-thinking-${idx}`}
                spoilerId={thinkingSpoilerId}
                persistedOpen={isSpoilerOpen ? isSpoilerOpen(thinkingSpoilerId) : undefined}
                onToggleSpoiler={onToggleSpoiler}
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
                  isHistoricalSettled={true}
                />
              );
            }
          }
          if (!blockNode) {
            const toolSpoilerId = `tool:${msgId}:${block.id || idx}`;
            blockNode = (
              <ToolCallBlock
                key={block.id || `${msgId}-tool-${idx}`}
                chatId={chatId}
                messageId={msgId}
                toolCallId={block.id}
                truncated={block.truncated}
                spoilerId={toolSpoilerId}
                persistedOpen={isSpoilerOpen ? isSpoilerOpen(toolSpoilerId) : undefined}
                onToggleSpoiler={onToggleSpoiler}
                name={block.name}
                summary={block.summary}
                argumentsText={block.arguments}
                result={block.result ?? null}
                isError={block.is_error}
                durationMs={block.duration_ms ?? null}
                image={block.image ?? null}
                images={block.images}
                onRewind={
                  !hideRewind && msgSeq != null && onRewind && block.id
                    ? () => onRewind(msgSeq, block.id)
                    : undefined
                }
                disableRewind={disabledRewind}
                rewindDisabledTitle={rewindDisabledTitle}
                onPreviewImages={onPreviewImages}
                onOpenAgentByHandle={onOpenAgentByHandle}
              />
            );
          }
        } else if (block.type === 'wakeup') {
          const wakeupSpoilerId = `wakeup:${msgId}:${idx}`;
          blockNode = (
            <WakeupNoticeBlock
              key={`${msgId}-wakeup-${idx}`}
              spoilerId={wakeupSpoilerId}
              persistedOpen={isSpoilerOpen ? isSpoilerOpen(wakeupSpoilerId) : undefined}
              onToggleSpoiler={onToggleSpoiler}
              wakeupSource={block.wakeup_source}
              content={block.content}
              onOpenAgentByHandle={onOpenAgentByHandle}
              onOpenFile={onOpenFile}
              onOpenBrowserUrl={onOpenBrowserUrl}
            />
          );
        } else if (block.type === 'retry') {
          const retrySpoilerId = `retry:${msgId}:${idx}`;
          blockNode = (
            <RetryNoticeBlock
              key={`${msgId}-retry-${idx}`}
              spoilerId={retrySpoilerId}
              persistedOpen={isSpoilerOpen ? isSpoilerOpen(retrySpoilerId) : undefined}
              onToggleSpoiler={onToggleSpoiler}
              attempt={block.attempt}
              maxAttempts={block.max_attempts}
              delayMs={block.delay_ms}
              reason={block.reason}
              detail={block.detail}
            />
          );
        } else if (block.content.length > 0) {
          blockNode = (
            <MarkdownRenderer
              key={`${msgId}-content-${idx}`}
              content={block.content}
              onPreviewImages={onPreviewImages}
              onOpenFile={onOpenFile}
              onOpenBrowserUrl={onOpenBrowserUrl}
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
            {afterThisBlockCompactions.map((c) => {
              const compactionSpoilerId = `compaction:${c.id}`;
              return (
                <CompactedDivider
                  key={c.id}
                  compaction={c}
                  spoilerId={compactionSpoilerId}
                  persistedOpen={isSpoilerOpen ? isSpoilerOpen(compactionSpoilerId) : undefined}
                  onToggleSpoiler={onToggleSpoiler}
                  onOpenFile={onOpenFile}
                  onOpenBrowserUrl={onOpenBrowserUrl}
                />
              );
            })}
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
  onOpenAgentByHandle?: OpenAgentHandler,
  onOpenFile?: (req: OpenFileRequest) => void,
  onOpenBrowserUrl?: (url: string) => void,
  pendingApprovals?: PendingApprovalInfo[],
) {
  let lastThinkingIdx = -1;
  let lastContentIdx = -1;
  for (let i = 0; i < blocks.length; i += 1) {
    if (blocks[i].type === 'thinking') lastThinkingIdx = i;
    if (blocks[i].type === 'content') lastContentIdx = i;
  }

  const pendingApprovalMap = new Map<string, PendingApprovalInfo>();
  if (pendingApprovals && pendingApprovals.length > 0) {
    for (const approval of pendingApprovals) {
      pendingApprovalMap.set(approval.tool_call_id, approval);
    }
  }
  const matchedApprovalIds = new Set<string>();

  const hasCompactions = Boolean(liveCompactions && liveCompactions.length > 0);
  const leadingCompactions = hasCompactions
    ? liveCompactions!.filter(
        (c) => typeof c.after_block_idx === 'number' && c.after_block_idx <= 0,
      )
    : [];

  const renderedBlocks = blocks.map((block, idx) => {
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
          if (block.result === null && block.id && pendingApprovalMap.has(block.id)) {
            const pendingApproval = pendingApprovalMap.get(block.id)!;
            matchedApprovalIds.add(block.id);
            blockNode = (
              <TerminalApprovalCard
                key={block.id || `${liveStream.totalStartedAtMs}-approval-${idx}`}
                chatId={chatId}
                approval={pendingApproval}
              />
            );
          }
          if (!blockNode && block.name === 'Ask_Choice') {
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
                images={block.images}
                onPreviewImages={onPreviewImages}
                onOpenAgentByHandle={onOpenAgentByHandle}
              />
            );
          }
        } else if (block.type === 'wakeup') {
          blockNode = (
            <WakeupNoticeBlock
              key={`${liveStream.totalStartedAtMs}-wakeup-${idx}`}
              wakeupSource={block.wakeup_source}
              content={block.content}
              onOpenAgentByHandle={onOpenAgentByHandle}
              onOpenFile={onOpenFile}
              onOpenBrowserUrl={onOpenBrowserUrl}
            />
          );
        } else if (block.type === 'retry') {
          blockNode = (
            <RetryNoticeBlock
              key={`${liveStream.totalStartedAtMs}-retry-${idx}`}
              attempt={block.attempt}
              maxAttempts={block.max_attempts}
              delayMs={block.delay_ms}
              reason={block.reason}
              detail={block.detail}
            />
          );
        } else if (block.displayedContent.length > 0) {
          blockNode = (
            <MarkdownRenderer
              key={`${liveStream.totalStartedAtMs}-content-${idx}`}
              content={block.displayedContent}
              streaming={idx === lastContentIdx}
              onPreviewImages={onPreviewImages}
              onOpenFile={onOpenFile}
              onOpenBrowserUrl={onOpenBrowserUrl}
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
              <CompactedDivider
                key={c.id}
                compaction={c}
                onOpenFile={onOpenFile}
                onOpenBrowserUrl={onOpenBrowserUrl}
              />
            ))}
          </div>
        );
      });

  const unmatchedApprovals =
    pendingApprovals && pendingApprovals.length > 0
      ? pendingApprovals.filter((a) => !matchedApprovalIds.has(a.tool_call_id))
      : [];

  return (
    <>
      {leadingCompactions.map((c) => (
        <CompactedDivider
          key={c.id}
          compaction={c}
          onOpenFile={onOpenFile}
          onOpenBrowserUrl={onOpenBrowserUrl}
        />
      ))}
      {renderedBlocks}
      {unmatchedApprovals.map((approval) => (
        <TerminalApprovalCard
          key={approval.tool_call_id}
          chatId={chatId}
          approval={approval}
        />
      ))}
    </>
  );
}

interface AssistantMessageRowProps {
  chatId?: string | null;
  projectPath?: string | null;
  msg: Message;
  midTurnCompactions?: Compaction[];
  onCopy: (text: string) => void;
  onPreviewImages: (images: LightboxImage[], index: number) => void;
  onOpenAgentByHandle?: OpenAgentHandler;
  onOpenFile?: (req: OpenFileRequest) => void;
  onOpenBrowserUrl?: (url: string) => void;
  isSpoilerOpen?: (spoilerId: string) => boolean;
  onToggleSpoiler?: (spoilerId: string, nextOpen: boolean) => void;
  onRewind?: (seq: number, toolCallId?: string) => void;
  hideRewind?: boolean;
  disabledRewind?: boolean;
  rewindDisabledTitle?: string;
}

const AssistantMessageRow = memo(function AssistantMessageRow({
  chatId,
  projectPath,
  msg,
  midTurnCompactions,
  onCopy,
  onPreviewImages,
  onOpenAgentByHandle,
  onOpenFile,
  onOpenBrowserUrl,
  isSpoilerOpen,
  onToggleSpoiler,
  onRewind,
  hideRewind,
  disabledRewind,
  rewindDisabledTitle,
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
  const fallbackThinkingSpoilerId = `thinking:${msg.id}:fallback`;
  const fileChangesSpoilerId = `file_changes:${msg.id}`;
  const extraImages = useMemo(() => {
    if (!Array.isArray(msg.images) || msg.images.length === 0) return [];
    const textParts: string[] = [msg.content];
    if (Array.isArray(msg.blocks)) {
      for (const block of msg.blocks) {
        if (block.type === 'content' || block.type === 'thinking' || block.type === 'wakeup') {
          textParts.push(block.content);
        } else if (block.type === 'tool_call') {
          if (block.result) textParts.push(block.result);
          if (block.image?.url) textParts.push(block.image.url);
          if (Array.isArray(block.images)) {
            for (const img of block.images) {
              if (img.url) textParts.push(img.url);
            }
          }
        }
      }
    }
    const corpus = textParts.join('\n');
    return msg.images.filter(
      (img) =>
        img.mime_type.toLowerCase().startsWith('image/') &&
        img.url.length > 0 &&
        !corpus.includes(img.url),
    );
  }, [msg.images, msg.content, msg.blocks]);

  const extraLightboxImages = useMemo<LightboxImage[]>(
    () =>
      extraImages.map((img) => ({
        src: img.url,
        alt: img.filename || 'Generated image',
        mimeType: img.mime_type,
      })),
    [extraImages],
  );

  return (
    <div className="message-assistant">
      {hasBlocks ? (
        renderPersistedBlocks(
          chatId,
          msg.id,
          msg.blocks,
          onPreviewImages,
          midTurnCompactions,
          onOpenAgentByHandle,
          isSpoilerOpen,
          onToggleSpoiler,
          onOpenFile,
          onOpenBrowserUrl,
          msg.seq,
          onRewind,
          hideRewind,
          disabledRewind,
          rewindDisabledTitle,
        )
      ) : (
        <>
          {midTurnCompactions
            ?.filter((c) => (c.after_block_idx ?? 0) <= 0)
            .map((c) => {
              const compactionSpoilerId = `compaction:${c.id}`;
              return (
                <CompactedDivider
                  key={c.id}
                  compaction={c}
                  spoilerId={compactionSpoilerId}
                  persistedOpen={isSpoilerOpen ? isSpoilerOpen(compactionSpoilerId) : undefined}
                  onToggleSpoiler={onToggleSpoiler}
                  onOpenFile={onOpenFile}
                  onOpenBrowserUrl={onOpenBrowserUrl}
                />
              );
            })}
          {msg.thinking.trim().length > 0 && (
            <ThoughtsBlock
              spoilerId={fallbackThinkingSpoilerId}
              persistedOpen={
                isSpoilerOpen ? isSpoilerOpen(fallbackThinkingSpoilerId) : undefined
              }
              onToggleSpoiler={onToggleSpoiler}
              thinking={msg.thinking}
              isLiveThinking={false}
              defaultOpen={false}
            />
          )}
          {msg.content.length > 0 && (
            <MarkdownRenderer
              content={msg.content}
              onPreviewImages={onPreviewImages}
              onOpenFile={onOpenFile}
              onOpenBrowserUrl={onOpenBrowserUrl}
            />
          )}
          {midTurnCompactions
            ?.filter((c) => (c.after_block_idx ?? 0) > 0)
            .map((c) => {
              const compactionSpoilerId = `compaction:${c.id}`;
              return (
                <CompactedDivider
                  key={c.id}
                  compaction={c}
                  spoilerId={compactionSpoilerId}
                  persistedOpen={isSpoilerOpen ? isSpoilerOpen(compactionSpoilerId) : undefined}
                  onToggleSpoiler={onToggleSpoiler}
                  onOpenFile={onOpenFile}
                  onOpenBrowserUrl={onOpenBrowserUrl}
                />
              );
            })}
        </>
      )}
      {extraImages.length > 0 && (
        <div className="message-assistant-images">
          {extraImages.map((media, idx) => (
            <MediaAttachmentPreview
              key={media.id || `${media.url}-${idx}`}
              media={media}
              variant="tool"
              onOpenImage={() => onPreviewImages(extraLightboxImages, idx)}
            />
          ))}
        </div>
      )}
      {onOpenFile && msg.file_changes && msg.file_changes.length > 0 && (
        <ChangedFilesCard
          files={msg.file_changes}
          projectPath={projectPath}
          onOpenFile={onOpenFile}
          spoilerId={fileChangesSpoilerId}
          persistedOpen={isSpoilerOpen ? isSpoilerOpen(fileChangesSpoilerId) : undefined}
          onToggleSpoiler={onToggleSpoiler}
        />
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

interface CompactionIndex {
  initial: Compaction[];
  bySeq: Map<number, Compaction[]>;
  trailing: Compaction[];
  liveTurn: Compaction[];
}

function buildCompactionIndex(
  compactions: Compaction[],
  messages: Message[],
  hasLiveStream: boolean,
): CompactionIndex {
  const initial: Compaction[] = [];
  const bySeq = new Map<number, Compaction[]>();
  const trailing: Compaction[] = [];
  const liveTurn: Compaction[] = [];

  if (compactions.length === 0) {
    return { initial, bySeq, trailing, liveTurn };
  }

  const lastPersistedSeq = messages.length > 0 ? messages[messages.length - 1].seq : 0;
  const lastPersistedRole = messages.length > 0 ? messages[messages.length - 1].role : null;

  for (let i = 0; i < compactions.length; i += 1) {
    const c = compactions[i];
    if (c.after_seq <= 0) {
      initial.push(c);
    } else if (c.after_seq > lastPersistedSeq) {
      if (!hasLiveStream) {
        trailing.push(c);
      } else {
        liveTurn.push(c);
      }
    } else {
      let bucket = bySeq.get(c.after_seq);
      if (!bucket) {
        bucket = [];
        bySeq.set(c.after_seq, bucket);
      }
      bucket.push(c);
      if (
        hasLiveStream &&
        c.after_seq === lastPersistedSeq &&
        lastPersistedRole === 'user' &&
        typeof c.after_block_idx === 'number'
      ) {
        liveTurn.push(c);
      }
    }
  }

  return { initial, bySeq, trailing, liveTurn };
}

function splitMessageCompactions(
  seqBucket: Compaction[] | undefined,
  msg: Message,
  isLastMsg: boolean,
  hasLiveStream: boolean,
): { midTurnForMsg: Compaction[]; postMsgCompactions: Compaction[] } {
  const midTurnForMsg: Compaction[] = [];
  const postMsgCompactions: Compaction[] = [];
  if (!seqBucket || seqBucket.length === 0) {
    return { midTurnForMsg, postMsgCompactions };
  }
  const suppressForLiveUser = hasLiveStream && isLastMsg && msg.role === 'user';
  for (let i = 0; i < seqBucket.length; i += 1) {
    const c = seqBucket[i];
    if (typeof c.after_block_idx === 'number' && !suppressForLiveUser) {
      midTurnForMsg.push(c);
    }
    if (
      c.after_block_idx === undefined ||
      c.after_block_idx === null ||
      (msg.role === 'user' && !suppressForLiveUser)
    ) {
      postMsgCompactions.push(c);
    }
  }
  return { midTurnForMsg, postMsgCompactions };
}

interface VirtualMeasuredRowProps {
  rowKey: string;
  gapPx: number;
  registerRowEl: (rowKey: string, el: HTMLDivElement | null) => void;
  children: ReactNode;
}

const VirtualMeasuredRow = memo(function VirtualMeasuredRow({
  rowKey,
  gapPx,
  registerRowEl,
  children,
}: VirtualMeasuredRowProps) {
  const refCallback = useCallback(
    (el: HTMLDivElement | null) => {
      registerRowEl(rowKey, el);
    },
    [registerRowEl, rowKey],
  );

  return (
    <div
      ref={refCallback}
      data-virtual-row-key={rowKey}
      style={{
        display: 'flex',
        flexDirection: 'column',
        gap: `${gapPx}px`,
        width: '100%',
        minWidth: 0,
        flexShrink: 0,
      }}
    >
      {children}
    </div>
  );
});

interface VirtualViewportMetrics {
  chatKey: string;
  scrollTop: number;
  clientHeight: number;
  columnTop: number;
  stickBottom: boolean;
}

const STATIC_VIEWPORT: VirtualViewportMetrics = {
  chatKey: '',
  scrollTop: 0,
  clientHeight: 900,
  columnTop: 0,
  stickBottom: true,
};

interface MessageHistoryProps {
  chatKey: string;
  chatId?: string | null;
  projectPath?: string | null;
  messages: Message[];
  compactionIndex: CompactionIndex;
  hasLiveStream: boolean;
  disabledRewind: boolean;
  rewindDisabledTitle?: string;
  hideRewind?: boolean;
  scrollRef: RefObject<HTMLDivElement | null>;
  columnRef: RefObject<HTMLDivElement | null>;
  stickToBottomRef: RefObject<boolean>;
  viewport: VirtualViewportMetrics;
  onAnchorScrollBy: (delta: number) => void;
  isSpoilerOpen: (spoilerId: string) => boolean;
  onToggleSpoiler: (spoilerId: string, nextOpen: boolean) => void;
  onCopy: (text: string) => void;
  onRewind: (seq: number, toolCallId?: string) => void;
  onPreviewImages: (images: LightboxImage[], index: number) => void;
  onOpenAgentByHandle?: OpenAgentHandler;
  onOpenFile?: (req: OpenFileRequest) => void;
  onOpenBrowserUrl?: (url: string) => void;
}

const MessageHistory = memo(function MessageHistory({
  chatKey,
  chatId,
  projectPath,
  messages,
  compactionIndex,
  hasLiveStream,
  disabledRewind,
  rewindDisabledTitle,
  hideRewind,
  scrollRef,
  columnRef,
  stickToBottomRef,
  viewport,
  onAnchorScrollBy,
  isSpoilerOpen,
  onToggleSpoiler,
  onCopy,
  onRewind,
  onPreviewImages,
  onOpenAgentByHandle,
  onOpenFile,
  onOpenBrowserUrl,
}: MessageHistoryProps) {
  const isVirtualized = messages.length > VIRTUALIZATION_THRESHOLD;
  const [measureVersion, setMeasureVersion] = useState<number>(0);
  const [columnGapPx, setColumnGapPx] = useState<number>(DEFAULT_COLUMN_GAP_PX);
  const [initialHeaderHeight, setInitialHeaderHeight] = useState<number>(0);
  const initialHeaderRef = useRef<HTMLDivElement | null>(null);
  const initialHeaderHeightRef = useRef<number>(0);
  const mountedRowElementsRef = useRef<Map<string, HTMLDivElement>>(new Map());
  const elementToKeyRef = useRef<WeakMap<Element, string>>(new WeakMap());
  const resizeObserverRef = useRef<ResizeObserver | null>(null);
  const rowTopOffsetsRef = useRef<Map<string, number>>(new Map());
  const rowTopMap = isVirtualized ? new Map<string, number>() : null;

  useLayoutEffect(() => {
    if (rowTopMap) {
      rowTopOffsetsRef.current = rowTopMap;
    }
  });

  useLayoutEffect(() => {
    const colEl = columnRef.current;
    if (!colEl) return;
    const syncColumnGap = () => {
      const parsed = parseFloat(getComputedStyle(colEl).rowGap) || 0;
      setColumnGapPx((prev) => (prev === parsed ? prev : parsed));
    };
    syncColumnGap();
    window.addEventListener('resize', syncColumnGap);
    return () => {
      window.removeEventListener('resize', syncColumnGap);
    };
  }, [columnRef, isVirtualized, chatKey]);

  useEffect(() => {
    if (!isVirtualized || typeof ResizeObserver === 'undefined') {
      if (resizeObserverRef.current) {
        resizeObserverRef.current.disconnect();
        resizeObserverRef.current = null;
      }
      return;
    }

    const observer = new ResizeObserver((entries) => {
      const heightMap = getOrCreateChatHeightMap(chatKey);
      const scrollEl = scrollRef.current;
      const colEl = columnRef.current;
      const currentScrollTop = scrollEl ? scrollEl.scrollTop : 0;
      const columnOffsetTop = colEl ? colEl.offsetTop : 0;

      let changed = false;
      let anchorScrollDelta = 0;

      for (let i = 0; i < entries.length; i += 1) {
        const target = entries[i].target as HTMLElement;
        if (target === initialHeaderRef.current) {
          const nextHeaderH = target.offsetHeight;
          const prevHeaderH = initialHeaderHeightRef.current;
          if (nextHeaderH > 0 && Math.abs(nextHeaderH - prevHeaderH) >= 0.5) {
            initialHeaderHeightRef.current = nextHeaderH;
            setInitialHeaderHeight(nextHeaderH);
            changed = true;
            if (
              !stickToBottomRef.current &&
              prevHeaderH > 0 &&
              columnOffsetTop + prevHeaderH <= currentScrollTop + 1
            ) {
              anchorScrollDelta += nextHeaderH - prevHeaderH;
            }
          }
          continue;
        }

        const rowKey = elementToKeyRef.current.get(target);
        if (!rowKey) continue;
        const measuredH = target.offsetHeight;
        if (measuredH <= 0) continue;

        const prevH = heightMap.get(rowKey);
        if (prevH === undefined || Math.abs(measuredH - prevH) >= 0.5) {
          const rowTopInColumn = rowTopOffsetsRef.current.get(rowKey);
          const baselineH = prevH;
          heightMap.set(rowKey, measuredH);
          changed = true;

          if (
            !stickToBottomRef.current &&
            baselineH !== undefined &&
            rowTopInColumn !== undefined &&
            columnOffsetTop + rowTopInColumn + baselineH <= currentScrollTop + 1
          ) {
            anchorScrollDelta += measuredH - baselineH;
          }
        }
      }

      if (anchorScrollDelta !== 0 && scrollEl && !stickToBottomRef.current) {
        onAnchorScrollBy(anchorScrollDelta);
      }

      if (changed) {
        setMeasureVersion((v) => v + 1);
      }
    });

    resizeObserverRef.current = observer;
    if (initialHeaderRef.current) {
      observer.observe(initialHeaderRef.current);
    }
    mountedRowElementsRef.current.forEach((el) => {
      observer.observe(el);
    });

    return () => {
      observer.disconnect();
      if (resizeObserverRef.current === observer) {
        resizeObserverRef.current = null;
      }
    };
  }, [isVirtualized, chatKey, scrollRef, columnRef, stickToBottomRef, onAnchorScrollBy]);

  const registerInitialHeaderEl = useCallback((el: HTMLDivElement | null) => {
    const prev = initialHeaderRef.current;
    if (prev === el) return;
    if (prev && resizeObserverRef.current) {
      resizeObserverRef.current.unobserve(prev);
    }
    initialHeaderRef.current = el;
    if (el) {
      initialHeaderHeightRef.current = el.offsetHeight;
      resizeObserverRef.current?.observe(el);
    } else {
      initialHeaderHeightRef.current = 0;
    }
  }, []);

  const registerRowEl = useCallback(
    (rowKey: string, el: HTMLDivElement | null) => {
      const mounted = mountedRowElementsRef.current;
      const prev = mounted.get(rowKey);
      if (prev === el) return;
      if (prev) {
        resizeObserverRef.current?.unobserve(prev);
        mounted.delete(rowKey);
      }
      if (el) {
        mounted.set(rowKey, el);
        elementToKeyRef.current.set(el, rowKey);
        const measured = el.offsetHeight;
        if (measured > 0) {
          const heightMap = getOrCreateChatHeightMap(chatKey);
          heightMap.set(rowKey, measured);
        }
        resizeObserverRef.current?.observe(el);
      }
    },
    [chatKey],
  );

  const renderMessageRowNodes = (msg: Message, idx: number) => {
    const isLastMsg = idx === messages.length - 1;
    const { midTurnForMsg, postMsgCompactions } = splitMessageCompactions(
      compactionIndex.bySeq.get(msg.seq),
      msg,
      isLastMsg,
      hasLiveStream,
    );

    let rowNode = null;
    if (msg.role === 'user') {
      if (msg.wakeup_source) {
        const wakeupSpoilerId = `wakeup:${msg.id}:user`;
        rowNode = (
          <WakeupNoticeBlock
            key={msg.id}
            spoilerId={wakeupSpoilerId}
            persistedOpen={isSpoilerOpen(wakeupSpoilerId)}
            onToggleSpoiler={onToggleSpoiler}
            wakeupSource={msg.wakeup_source}
            content={msg.content}
            onOpenAgentByHandle={onOpenAgentByHandle}
            onOpenFile={onOpenFile}
            onOpenBrowserUrl={onOpenBrowserUrl}
          />
        );
      } else {
        rowNode = (
          <UserMessageRow
            key={msg.id}
            msg={msg}
            disabledRewind={disabledRewind}
            rewindDisabledTitle={rewindDisabledTitle}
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
          projectPath={projectPath}
          msg={msg}
          midTurnCompactions={midTurnForMsg}
          onCopy={onCopy}
          onPreviewImages={onPreviewImages}
          onOpenAgentByHandle={onOpenAgentByHandle}
          onOpenFile={onOpenFile}
          onOpenBrowserUrl={onOpenBrowserUrl}
          isSpoilerOpen={isSpoilerOpen}
          onToggleSpoiler={onToggleSpoiler}
          onRewind={onRewind}
          hideRewind={hideRewind}
          disabledRewind={disabledRewind}
          rewindDisabledTitle={rewindDisabledTitle}
        />
      );
    }

    return { rowNode, postMsgCompactions };
  };

  if (!isVirtualized) {
    return (
      <>
        {compactionIndex.initial.map((c) => {
          const compactionSpoilerId = `compaction:${c.id}`;
          return (
            <CompactedDivider
              key={c.id}
              compaction={c}
              spoilerId={compactionSpoilerId}
              persistedOpen={isSpoilerOpen(compactionSpoilerId)}
              onToggleSpoiler={onToggleSpoiler}
              onOpenFile={onOpenFile}
              onOpenBrowserUrl={onOpenBrowserUrl}
            />
          );
        })}
        {messages.map((msg, idx) => {
          const { rowNode, postMsgCompactions } = renderMessageRowNodes(msg, idx);
          if (postMsgCompactions.length === 0) {
            return rowNode;
          }
          return (
            <div key={`${msg.id}-with-compactions`} style={{ display: 'contents' }}>
              {rowNode}
              {postMsgCompactions.map((c) => {
                const compactionSpoilerId = `compaction:${c.id}`;
                return (
                  <CompactedDivider
                    key={c.id}
                    compaction={c}
                    spoilerId={compactionSpoilerId}
                    persistedOpen={isSpoilerOpen(compactionSpoilerId)}
                    onToggleSpoiler={onToggleSpoiler}
                    onOpenFile={onOpenFile}
                    onOpenBrowserUrl={onOpenBrowserUrl}
                  />
                );
              })}
            </div>
          );
        })}
        {compactionIndex.trailing.map((c) => {
          const compactionSpoilerId = `compaction:${c.id}`;
          return (
            <CompactedDivider
              key={c.id}
              compaction={c}
              spoilerId={compactionSpoilerId}
              persistedOpen={isSpoilerOpen(compactionSpoilerId)}
              onToggleSpoiler={onToggleSpoiler}
              onOpenFile={onOpenFile}
              onOpenBrowserUrl={onOpenBrowserUrl}
            />
          );
        })}
      </>
    );
  }

  // Touch measureVersion so React recomputes the virtual window on ResizeObserver updates.
  void measureVersion;

  const totalCount = messages.length;
  const gap = columnGapPx;
  const heightMap = getOrCreateChatHeightMap(chatKey);

  const hasInitialCompactions = compactionIndex.initial.length > 0;
  const initialBlockOffset = hasInitialCompactions
    ? (initialHeaderHeight || compactionIndex.initial.length * (32 + gap) - gap) + gap
    : 0;

  const rowHeights = new Array<number>(totalCount);
  const rowOffsets = new Array<number>(totalCount);

  let runningOffset = initialBlockOffset;
  for (let i = 0; i < totalCount; i += 1) {
    const msg = messages[i];
    const cached = heightMap.get(msg.id);
    let h: number;
    if (cached !== undefined) {
      h = cached;
    } else {
      const isLastMsg = i === totalCount - 1;
      const { midTurnForMsg, postMsgCompactions } = splitMessageCompactions(
        compactionIndex.bySeq.get(msg.seq),
        msg,
        isLastMsg,
        hasLiveStream,
      );
      h = estimateVirtualRowHeight(
        msg,
        postMsgCompactions.length,
        midTurnForMsg.length,
        gap,
      );
      heightMap.set(msg.id, h);
    }
    rowHeights[i] = h;
    rowOffsets[i] = runningOffset;
    rowTopMap!.set(msg.id, runningOffset);
    runningOffset += h + gap;
  }

  const stickBottom = viewport.stickBottom;
  const viewportHeight = viewport.clientHeight > 0 ? viewport.clientHeight : 900;

  let startIdx = 0;
  let endIdx = totalCount - 1;

  if (stickBottom) {
    const neededTailHeight = viewportHeight + OVERSCAN_PX;
    let accTail = 0;
    endIdx = totalCount - 1;
    startIdx = endIdx;
    while (startIdx > 0) {
      accTail += rowHeights[startIdx] + gap;
      if (accTail >= neededTailHeight) break;
      startIdx -= 1;
    }
  } else {
    const columnTop = viewport.columnTop;
    const relTop = Math.max(0, viewport.scrollTop - columnTop - OVERSCAN_PX);
    const relBottom =
      viewport.scrollTop - columnTop + viewportHeight + OVERSCAN_PX;

    let lo = 0;
    let hi = totalCount - 1;
    startIdx = 0;
    while (lo <= hi) {
      const mid = (lo + hi) >> 1;
      if (rowOffsets[mid] + rowHeights[mid] < relTop) {
        lo = mid + 1;
        startIdx = Math.min(totalCount - 1, lo);
      } else {
        hi = mid - 1;
      }
    }

    lo = startIdx;
    hi = totalCount - 1;
    endIdx = totalCount - 1;
    while (lo <= hi) {
      const mid = (lo + hi) >> 1;
      if (rowOffsets[mid] <= relBottom) {
        endIdx = mid;
        lo = mid + 1;
      } else {
        hi = mid - 1;
      }
    }

    if (endIdx < startIdx) {
      endIdx = startIdx;
    }
  }

  if (stickBottom) {
    endIdx = totalCount - 1;
  }

  // Exact flex-gap spacer math:
  // Full position of row[s] relative to messages start is sum(h[0..s-1]) + s * gap.
  // Rendering topSpacer as a flex child before row[s] adds 1 flex gap automatically,
  // so topSpacerPx = sum(h[0..s-1]) + Math.max(0, s - 1) * gap (for s > 0).
  let topSum = 0;
  for (let i = 0; i < startIdx; i += 1) {
    topSum += rowHeights[i];
  }
  const topSpacerPx = startIdx > 0 ? topSum + Math.max(0, startIdx - 1) * gap : 0;

  let bottomSum = 0;
  for (let i = endIdx + 1; i < totalCount; i += 1) {
    bottomSum += rowHeights[i];
  }
  const bottomSpacerPx =
    !stickBottom && endIdx < totalCount - 1
      ? bottomSum + Math.max(0, totalCount - 1 - (endIdx + 1)) * gap
      : 0;

  const visibleMessages = messages.slice(startIdx, endIdx + 1);

  return (
    <>
      {hasInitialCompactions && (
        <div
          ref={registerInitialHeaderEl}
          style={{
            display: 'flex',
            flexDirection: 'column',
            gap: `${gap}px`,
            width: '100%',
            minWidth: 0,
            flexShrink: 0,
          }}
        >
          {compactionIndex.initial.map((c) => {
            const compactionSpoilerId = `compaction:${c.id}`;
            return (
              <CompactedDivider
                key={c.id}
                compaction={c}
                spoilerId={compactionSpoilerId}
                persistedOpen={isSpoilerOpen(compactionSpoilerId)}
                onToggleSpoiler={onToggleSpoiler}
                onOpenFile={onOpenFile}
                onOpenBrowserUrl={onOpenBrowserUrl}
              />
            );
          })}
        </div>
      )}

      {startIdx > 0 && (
        <div
          aria-hidden="true"
          style={{ height: `${topSpacerPx}px`, flexShrink: 0 }}
        />
      )}

      {visibleMessages.map((msg, offsetIdx) => {
        const realIdx = startIdx + offsetIdx;
        const { rowNode, postMsgCompactions } = renderMessageRowNodes(msg, realIdx);
        return (
          <VirtualMeasuredRow
            key={msg.id}
            rowKey={msg.id}
            gapPx={gap}
            registerRowEl={registerRowEl}
          >
            {rowNode}
            {postMsgCompactions.map((c) => {
              const compactionSpoilerId = `compaction:${c.id}`;
              return (
                <CompactedDivider
                  key={c.id}
                  compaction={c}
                  spoilerId={compactionSpoilerId}
                  persistedOpen={isSpoilerOpen(compactionSpoilerId)}
                  onToggleSpoiler={onToggleSpoiler}
                  onOpenFile={onOpenFile}
                  onOpenBrowserUrl={onOpenBrowserUrl}
                />
              );
            })}
          </VirtualMeasuredRow>
        );
      })}

      {!stickBottom && endIdx < totalCount - 1 && (
        <div
          aria-hidden="true"
          style={{ height: `${bottomSpacerPx}px`, flexShrink: 0 }}
        />
      )}

      {compactionIndex.trailing.map((c) => {
        const compactionSpoilerId = `compaction:${c.id}`;
        return (
          <CompactedDivider
            key={c.id}
            compaction={c}
            spoilerId={compactionSpoilerId}
            persistedOpen={isSpoilerOpen(compactionSpoilerId)}
            onToggleSpoiler={onToggleSpoiler}
            onOpenFile={onOpenFile}
          />
        );
      })}
    </>
  );
});

export const MessageList = memo(function MessageList({
  chatId,
  projectPath,
  messages,
  compactions = [],
  queuedMessages,
  pendingApprovals,
  liveStream,
  isGenerating,
  disableRewind,
  rewindDisabledTitle,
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
  onOpenFile,
  onOpenBrowserUrl,
  hasProviders,
  onOpenSettings,
}: MessageListProps) {
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const messageColumnRef = useRef<HTMLDivElement | null>(null);
  const selectionPopoverRef = useRef<HTMLDivElement | null>(null);
  const isPointerSelectingRef = useRef<boolean>(false);
  const rafIdRef = useRef<number | null>(null);
  const scrollBottomRafRef = useRef<number | null>(null);
  const virtualScrollRafRef = useRef<number | null>(null);
  const currentChatKey = chatId ?? '';
  const currentChatKeyRef = useRef<string>(currentChatKey);
  const [selectionState, setSelectionState] = useState<{
    chatKey: string;
    popover: SelectionQuotePopoverState;
  } | null>(null);
  const selectionPopover =
    selectionState?.chatKey === currentChatKey ? selectionState.popover : null;
  const [viewportMetrics, setViewportMetrics] = useState<VirtualViewportMetrics>(() => ({
    chatKey: currentChatKey,
    scrollTop: 0,
    clientHeight: 900,
    columnTop: 0,
    stickBottom: true,
  }));

  const stickToBottomRef = useRef<boolean>(true);
  const prevOuterScrollTopRef = useRef<number>(0);
  const prevChatIdRef = useRef<string | null | undefined>(chatId);
  const pendingInitialMessagesSnapRef = useRef<boolean>(messages.length === 0);
  const prevLastMsgIdRef = useRef<string | null>(
    messages.length > 0 ? messages[messages.length - 1].id : null,
  );
  const isTouchingRef = useRef<boolean>(false);
  const touchMinYRef = useRef<number | null>(null);
  const isProgrammaticScrollRef = useRef<boolean>(false);
  const [showScrollBottomBtn, setShowScrollBottomBtn] = useState<boolean>(false);
  const effectiveGenerating = isGenerating ?? liveStream !== null;

  const isSpoilerOpen = useCallback(
    (spoilerId: string): boolean => {
      return getOrCreateChatSpoilerSet(currentChatKey).has(spoilerId);
    },
    [currentChatKey],
  );

  const handleToggleSpoiler = useCallback(
    (spoilerId: string, nextOpen: boolean) => {
      const set = getOrCreateChatSpoilerSet(currentChatKey);
      if (nextOpen) {
        set.add(spoilerId);
      } else {
        set.delete(spoilerId);
      }
    },
    [currentChatKey],
  );

  const syncViewportMetrics = useCallback(() => {
    const el = scrollRef.current;
    if (!el) return;
    const colEl = messageColumnRef.current;
    const colTop = colEl ? colEl.offsetTop : 0;
    const stick = stickToBottomRef.current;
    const key = currentChatKeyRef.current;
    const clientHeight = el.clientHeight;
    const scrollTop = el.scrollTop;

    setViewportMetrics((prev) => {
      if (stick) {
        if (
          prev.chatKey === key &&
          prev.stickBottom === true &&
          prev.clientHeight === clientHeight
        ) {
          return prev;
        }
        return {
          chatKey: key,
          scrollTop,
          clientHeight,
          columnTop: colTop,
          stickBottom: true,
        };
      }
      if (
        prev.chatKey === key &&
        prev.stickBottom === false &&
        prev.scrollTop === scrollTop &&
        prev.clientHeight === clientHeight &&
        prev.columnTop === colTop
      ) {
        return prev;
      }
      return {
        chatKey: key,
        scrollTop,
        clientHeight,
        columnTop: colTop,
        stickBottom: false,
      };
    });
  }, []);

  const syncScrollBottomButton = useCallback((el?: HTMLDivElement | null) => {
    const target = el ?? scrollRef.current;
    if (!target) {
      setShowScrollBottomBtn((prev) => (prev ? false : prev));
      return;
    }
    const distanceFromBottom =
      target.scrollHeight - target.scrollTop - target.clientHeight;
    const nextShow =
      !stickToBottomRef.current && distanceFromBottom > SCROLL_BOTTOM_BTN_THRESHOLD_PX;
    setShowScrollBottomBtn((prev) => (prev === nextShow ? prev : nextShow));
  }, []);

  const applyProgrammaticScrollTop = useCallback(
    (el: HTMLDivElement, nextTop: number) => {
      const prevTop = el.scrollTop;
      isProgrammaticScrollRef.current = true;
      el.scrollTop = nextTop;
      const appliedTop = el.scrollTop;
      prevOuterScrollTopRef.current = appliedTop;
      if (Math.abs(appliedTop - prevTop) < SCROLL_DELTA_EPSILON_PX) {
        isProgrammaticScrollRef.current = false;
      } else {
        requestAnimationFrame(() => {
          isProgrammaticScrollRef.current = false;
        });
      }
      syncScrollBottomButton(el);
    },
    [syncScrollBottomButton],
  );

  const scheduleScrollToBottom = useCallback(() => {
    if (
      !stickToBottomRef.current ||
      isTouchingRef.current ||
      scrollBottomRafRef.current !== null
    ) {
      return;
    }
    scrollBottomRafRef.current = requestAnimationFrame(() => {
      scrollBottomRafRef.current = null;
      const el = scrollRef.current;
      if (!el || !stickToBottomRef.current || isTouchingRef.current) return;
      applyProgrammaticScrollTop(el, el.scrollHeight);
      syncViewportMetrics();
    });
  }, [applyProgrammaticScrollTop, syncViewportMetrics]);

  const handleAnchorScrollBy = useCallback(
    (delta: number) => {
      const el = scrollRef.current;
      if (!el || delta === 0) return;
      applyProgrammaticScrollTop(el, el.scrollTop + delta);
      syncViewportMetrics();
    },
    [applyProgrammaticScrollTop, syncViewportMetrics],
  );

  useEffect(() => {
    const el = scrollRef.current;
    if (!el || typeof ResizeObserver === 'undefined') return;
    const observer = new ResizeObserver(() => {
      syncViewportMetrics();
      syncScrollBottomButton(el);
    });
    observer.observe(el);
    return () => {
      observer.disconnect();
    };
  }, [syncViewportMetrics, syncScrollBottomButton]);

  const hasLiveStream = Boolean(liveStream);
  const compactionIndex = useMemo(
    () => buildCompactionIndex(compactions, messages, hasLiveStream),
    [compactions, messages, hasLiveStream],
  );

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

    if (isProgrammaticScrollRef.current) {
      isProgrammaticScrollRef.current = false;
      prevOuterScrollTopRef.current = el.scrollTop;
      syncScrollBottomButton(el);
      return;
    }

    const distanceFromBottom = el.scrollHeight - el.scrollTop - el.clientHeight;
    const delta = el.scrollTop - prevOuterScrollTopRef.current;

    if (delta < -SCROLL_DELTA_EPSILON_PX && distanceFromBottom > 2) {
      stickToBottomRef.current = false;
      if (scrollBottomRafRef.current !== null) {
        cancelAnimationFrame(scrollBottomRafRef.current);
        scrollBottomRafRef.current = null;
      }
    } else if (
      delta > SCROLL_DELTA_EPSILON_PX &&
      distanceFromBottom <= REATTACH_BOTTOM_THRESHOLD_PX
    ) {
      stickToBottomRef.current = true;
    }

    prevOuterScrollTopRef.current = el.scrollTop;
    syncScrollBottomButton(el);

    if (messages.length > VIRTUALIZATION_THRESHOLD && virtualScrollRafRef.current === null) {
      virtualScrollRafRef.current = requestAnimationFrame(() => {
        virtualScrollRafRef.current = null;
        syncViewportMetrics();
      });
    }

    if (!isPointerSelectingRef.current) {
      const hasActiveSelection = window.getSelection()?.isCollapsed === false;
      if (hasActiveSelection) {
        updateSelectionPopover();
      } else if (selectionPopover !== null) {
        setSelectionState(null);
      }
    }
  };

  const handleTouchStart = (e: ReactTouchEvent<HTMLDivElement>) => {
    isTouchingRef.current = true;
    touchMinYRef.current = e.touches.length > 0 ? e.touches[0].clientY : null;
  };

  const handleTouchMove = (e: ReactTouchEvent<HTMLDivElement>) => {
    if (e.touches.length === 0) return;
    const currentY = e.touches[0].clientY;
    if (touchMinYRef.current === null) {
      touchMinYRef.current = currentY;
      return;
    }
    if (currentY < touchMinYRef.current) {
      touchMinYRef.current = currentY;
    } else if (currentY - touchMinYRef.current >= TOUCH_DETACH_DELTA_PX) {
      stickToBottomRef.current = false;
      if (scrollBottomRafRef.current !== null) {
        cancelAnimationFrame(scrollBottomRafRef.current);
        scrollBottomRafRef.current = null;
      }
      syncScrollBottomButton();
    }
  };

  const handleTouchEnd = (e: ReactTouchEvent<HTMLDivElement>) => {
    if (e.touches.length > 0) return;
    isTouchingRef.current = false;
    touchMinYRef.current = null;
    if (stickToBottomRef.current) {
      scheduleScrollToBottom();
    }
  };

  const handleTouchCancel = () => {
    isTouchingRef.current = false;
    touchMinYRef.current = null;
  };

  const handleWheel = (e: ReactWheelEvent<HTMLDivElement>) => {
    if (e.deltaY < 0) {
      stickToBottomRef.current = false;
      if (scrollBottomRafRef.current !== null) {
        cancelAnimationFrame(scrollBottomRafRef.current);
        scrollBottomRafRef.current = null;
      }
      syncScrollBottomButton();
    }
  };

  const handleScrollToBottomClick = useCallback(() => {
    stickToBottomRef.current = true;
    if (scrollBottomRafRef.current !== null) {
      cancelAnimationFrame(scrollBottomRafRef.current);
      scrollBottomRafRef.current = null;
    }
    const el = scrollRef.current;
    if (el) {
      applyProgrammaticScrollTop(el, el.scrollHeight);
      syncViewportMetrics();
    } else {
      setShowScrollBottomBtn(false);
    }
  }, [applyProgrammaticScrollTop, syncViewportMetrics]);

  // Synchronous scroll to bottom ONLY on chatId switch (and initial load of that chat's messages)
  // so opening a chat never flashes the top of the scroll container.
  useLayoutEffect(() => {
    const chatChanged = chatId !== prevChatIdRef.current;
    if (chatChanged) {
      stickToBottomRef.current = true;
      isTouchingRef.current = false;
      touchMinYRef.current = null;
      pendingInitialMessagesSnapRef.current = messages.length === 0;
      setShowScrollBottomBtn(false);
    }
    const initialSnapReady =
      pendingInitialMessagesSnapRef.current &&
      (messages.length > 0 || Boolean(liveStream) || (queuedMessages?.length ?? 0) > 0);
    if (!chatChanged && !initialSnapReady) return;

    prevChatIdRef.current = chatId;
    prevLastMsgIdRef.current =
      messages.length > 0 ? messages[messages.length - 1].id : null;
    stickToBottomRef.current = true;
    if (messages.length > 0 || Boolean(liveStream) || (queuedMessages?.length ?? 0) > 0) {
      pendingInitialMessagesSnapRef.current = false;
    }

    if (scrollBottomRafRef.current !== null) {
      cancelAnimationFrame(scrollBottomRafRef.current);
      scrollBottomRafRef.current = null;
    }

    const el = scrollRef.current;
    if (el) {
      applyProgrammaticScrollTop(el, el.scrollHeight);
    }
  }, [
    chatId,
    messages,
    queuedMessages?.length,
    liveStream,
    applyProgrammaticScrollTop,
  ]);

  // Coalesce streaming / message-growth auto-scroll via a single requestAnimationFrame
  // to avoid synchronous layout thrashing on every token across multiple open panels.
  useEffect(() => {
    const lastMsg = messages.length > 0 ? messages[messages.length - 1] : null;
    const lastMsgId = lastMsg ? lastMsg.id : null;
    const isNewHumanUserMsg = Boolean(
      lastMsg &&
        lastMsgId !== prevLastMsgIdRef.current &&
        lastMsg.role === 'user' &&
        !lastMsg.wakeup_source,
    );
    prevLastMsgIdRef.current = lastMsgId;

    if (isNewHumanUserMsg && !isTouchingRef.current) {
      stickToBottomRef.current = true;
    }

    if (!stickToBottomRef.current) {
      syncScrollBottomButton();
      return;
    }

    scheduleScrollToBottom();
  }, [
    messages,
    queuedMessages,
    liveStream,
    effectiveGenerating,
    liveStream?.displayedContent,
    liveStream?.displayedThinking,
    liveStream?.activeStage,
    liveStream?.blocks,
    scheduleScrollToBottom,
    syncScrollBottomButton,
  ]);

  useEffect(() => {
    return () => {
      if (scrollBottomRafRef.current !== null) {
        cancelAnimationFrame(scrollBottomRafRef.current);
        scrollBottomRafRef.current = null;
      }
      if (virtualScrollRafRef.current !== null) {
        cancelAnimationFrame(virtualScrollRafRef.current);
        virtualScrollRafRef.current = null;
      }
    };
  }, []);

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
  const liveTurnCompactions = compactionIndex.liveTurn;
  const activeViewport: VirtualViewportMetrics =
    messages.length <= VIRTUALIZATION_THRESHOLD
      ? STATIC_VIEWPORT
      : viewportMetrics.chatKey === currentChatKey
        ? viewportMetrics
        : {
            chatKey: currentChatKey,
            scrollTop: 0,
            clientHeight: viewportMetrics.clientHeight > 0 ? viewportMetrics.clientHeight : 900,
            columnTop: 0,
            stickBottom: true,
          };

  return (
    <div className="message-scroll-wrap">
      <div
        className="message-scroll"
        ref={scrollRef}
        onScroll={handleScroll}
        onTouchStart={handleTouchStart}
        onTouchMove={handleTouchMove}
        onTouchEnd={handleTouchEnd}
        onTouchCancel={handleTouchCancel}
        onWheel={handleWheel}
      >
        <div className="message-column" ref={messageColumnRef}>
          <MessageHistory
            chatKey={currentChatKey}
            chatId={chatId}
            projectPath={projectPath}
            messages={messages}
            compactionIndex={compactionIndex}
            hasLiveStream={hasLiveStream}
            disabledRewind={effectiveGenerating || Boolean(disableRewind)}
            rewindDisabledTitle={
              effectiveGenerating ? 'Cannot rewind while generating' : rewindDisabledTitle
            }
            hideRewind={hideRewind}
            scrollRef={scrollRef}
            columnRef={messageColumnRef}
            stickToBottomRef={stickToBottomRef}
            viewport={activeViewport}
            onAnchorScrollBy={handleAnchorScrollBy}
            isSpoilerOpen={isSpoilerOpen}
            onToggleSpoiler={handleToggleSpoiler}
            onCopy={onCopy}
            onRewind={onRewind}
            onPreviewImages={onPreviewImages}
            onOpenAgentByHandle={onOpenAgentByHandle}
            onOpenFile={onOpenFile}
            onOpenBrowserUrl={onOpenBrowserUrl}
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
                  onOpenAgentByHandle,
                  onOpenFile,
                  onOpenBrowserUrl,
                  pendingApprovals,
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
                    <MarkdownRenderer
                      content={liveStream.displayedContent}
                      streaming
                      onPreviewImages={onPreviewImages}
                      onOpenFile={onOpenFile}
                      onOpenBrowserUrl={onOpenBrowserUrl}
                    />
                  )}
                  {liveTurnCompactions.map((c) => (
                    <CompactedDivider
                      key={c.id}
                      compaction={c}
                      onOpenFile={onOpenFile}
                      onOpenBrowserUrl={onOpenBrowserUrl}
                    />
                  ))}
                  {pendingApprovals &&
                    pendingApprovals.map((approval) => (
                      <TerminalApprovalCard
                        key={approval.tool_call_id}
                        chatId={chatId}
                        approval={approval}
                      />
                    ))}
                </>
              )}
              <StageTimer live={liveStream} />
            </div>
          )}

          {!liveStream && pendingApprovals && pendingApprovals.length > 0 && (
            <div className="message-assistant message-assistant-live">
              {pendingApprovals.map((approval) => (
                <TerminalApprovalCard
                  key={approval.tool_call_id}
                  chatId={chatId}
                  approval={approval}
                />
              ))}
            </div>
          )}

        {queuedMessages &&
          queuedMessages.map((qm) => {
            const queuedMedia: MessageImage[] = qm.images.map((img) => ({
              id: img.id,
              filename: img.filename,
              mime_type: img.mimeType,
              url: img.previewUrl,
            }));
            const queuedImagesOnly = queuedMedia.filter((item) =>
              item.mime_type.startsWith('image/'),
            );
            const queuedLightboxImages: LightboxImage[] = queuedImagesOnly.map((img) => ({
              src: img.url,
              alt: img.filename,
              mimeType: img.mime_type,
            }));
            return (
              <div key={qm.id} className="message-user" style={{ opacity: 0.72 }}>
                <div className="message-user-bubble">
                  {queuedMedia.length > 0 && (
                    <div className="message-user-images">
                      {queuedMedia.map((media) => {
                        const imageIdx = media.mime_type.startsWith('image/')
                          ? queuedImagesOnly.findIndex((item) => item.id === media.id)
                          : -1;
                        return (
                          <MediaAttachmentPreview
                            key={media.id}
                            media={media}
                            variant="user"
                            onOpenImage={
                              imageIdx >= 0
                                ? () => onPreviewImages(queuedLightboxImages, imageIdx)
                                : undefined
                            }
                          />
                        );
                      })}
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
            );
          })}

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
      {showScrollBottomBtn && (
        <button
          type="button"
          className="scroll-to-bottom-btn"
          onClick={handleScrollToBottomClick}
          aria-label="Scroll to bottom"
          title="Scroll to bottom"
        >
          <ArrowDown size={18} aria-hidden="true" />
        </button>
      )}
    </div>
  );
});
