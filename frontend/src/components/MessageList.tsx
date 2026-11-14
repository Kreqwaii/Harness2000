import { memo, useEffect, useLayoutEffect, useRef, useState, type UIEvent } from 'react';
import {
  Check,
  ChevronDown,
  ChevronRight,
  Copy,
  FilePen,
  FileText,
  Image as ImageIcon,
  Loader2,
  RotateCcw,
  Settings,
  Terminal,
  Wrench,
} from 'lucide-react';
import type {
  LightboxImage,
  LiveStreamState,
  LiveTurnBlock,
  Message,
  MessageImage,
  TurnBlock,
} from '../types';
import { MarkdownRenderer } from './MarkdownRenderer';
import { StageTimer } from './StageTimer';

export interface MessageListProps {
  chatId?: string | null;
  messages: Message[];
  liveStream: LiveStreamState | null;
  isGenerating?: boolean;
  loading: boolean;
  onCopy: (text: string) => void;
  onRewind: (seq: number) => void;
  onPreviewImages: (images: LightboxImage[], index: number) => void;
  hasProviders: boolean;
  onOpenSettings: () => void;
}

const COPY_FEEDBACK_MS = 1800;
const AUTO_SCROLL_THRESHOLD_PX = 48;
const DETACH_SCROLL_UP_PX = 4;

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
  switch (name) {
    case 'Read_File':
      return <FileText size={13} aria-hidden="true" />;
    case 'Write_File':
    case 'Edit_File':
      return <FilePen size={13} aria-hidden="true" />;
    case 'View_Image':
      return <ImageIcon size={13} aria-hidden="true" />;
    case 'Powershell':
    case 'Background_Terminal':
    case 'Manage_Terminal':
      return <Terminal size={13} aria-hidden="true" />;
    default:
      return <Wrench size={13} aria-hidden="true" />;
  }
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

  return (
    <div className="tool-box">
      <button
        type="button"
        className={`tool-header${running ? ' active' : ''}`}
        onClick={() => setIsOpen((prev) => !prev)}
        aria-expanded={isOpen}
      >
        {renderToolIcon(name, running)}
        <span className="tool-name">{name}</span>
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
              <button
                type="button"
                className="tool-image-thumb-btn"
                onClick={() => onPreviewImages([{ src: image.url, alt: image.filename }], 0)}
                title={image.filename}
                aria-label={`Preview ${image.filename}`}
              >
                <img src={image.url} alt={image.filename} loading="lazy" />
              </button>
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

interface UserMessageRowProps {
  msg: Message;
  disabledRewind: boolean;
  onCopy: (text: string) => void;
  onRewind: (seq: number) => void;
  onPreviewImages: (images: LightboxImage[], index: number) => void;
}

const UserMessageRow = memo(function UserMessageRow({
  msg,
  disabledRewind,
  onCopy,
  onRewind,
  onPreviewImages,
}: UserMessageRowProps) {
  const images = msg.images ?? [];
  const lightboxImages: LightboxImage[] = images.map((img) => ({
    src: img.url,
    alt: img.filename,
  }));

  return (
    <div className="message-user">
      <div className="message-user-bubble">
        {images.length > 0 && (
          <div className="message-user-images">
            {images.map((img, idx) => (
              <button
                key={img.id}
                type="button"
                className="message-user-img-btn"
                onClick={() => onPreviewImages(lightboxImages, idx)}
                title={img.filename}
                aria-label={`Preview ${img.filename}`}
              >
                <img src={img.url} alt={img.filename} loading="lazy" />
              </button>
            ))}
          </div>
        )}
        {msg.content.length > 0 && (
          <div className="message-user-text">{msg.content}</div>
        )}
      </div>
      <div className="message-user-actions">
        {msg.content.length > 0 && <CopyActionButton text={msg.content} onCopy={onCopy} />}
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
      </div>
    </div>
  );
});

function renderPersistedBlocks(
  msgId: string,
  blocks: TurnBlock[],
  onPreviewImages: (images: LightboxImage[], index: number) => void,
) {
  return blocks.map((block, idx) => {
    if (block.type === 'thinking') {
      if (block.content.trim().length === 0) return null;
      return (
        <ThoughtsBlock
          key={`${msgId}-thinking-${idx}`}
          thinking={block.content}
          isLiveThinking={false}
          defaultOpen={false}
        />
      );
    }
    if (block.type === 'tool_call') {
      return (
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
    if (block.content.length === 0) return null;
    return (
      <MarkdownRenderer
        key={`${msgId}-content-${idx}`}
        content={block.content}
      />
    );
  });
}

function renderLiveBlocks(
  liveStream: LiveStreamState,
  blocks: LiveTurnBlock[],
  onPreviewImages: (images: LightboxImage[], index: number) => void,
) {
  let lastThinkingIdx = -1;
  let lastContentIdx = -1;
  for (let i = 0; i < blocks.length; i += 1) {
    if (blocks[i].type === 'thinking') lastThinkingIdx = i;
    if (blocks[i].type === 'content') lastContentIdx = i;
  }

  return blocks.map((block, idx) => {
    if (block.type === 'thinking') {
      if (block.displayedContent.length === 0) return null;
      const isLiveThinking =
        liveStream.activeStage === 'thinking' && idx === lastThinkingIdx;
      const isAnimatingThinking =
        isLiveThinking || block.displayedContent.length < block.targetContent.length;
      return (
        <ThoughtsBlock
          key={`${liveStream.totalStartedAtMs}-thinking-${idx}`}
          thinking={block.displayedContent}
          isLiveThinking={isLiveThinking}
          autoScroll={isAnimatingThinking}
          defaultOpen={isLiveThinking}
        />
      );
    }
    if (block.type === 'tool_call') {
      return (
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
    if (block.displayedContent.length === 0) return null;
    return (
      <MarkdownRenderer
        key={`${liveStream.totalStartedAtMs}-content-${idx}`}
        content={block.displayedContent}
        streaming={idx === lastContentIdx}
      />
    );
  });
}

interface AssistantMessageRowProps {
  msg: Message;
  onCopy: (text: string) => void;
  onPreviewImages: (images: LightboxImage[], index: number) => void;
}

const AssistantMessageRow = memo(function AssistantMessageRow({
  msg,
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
        renderPersistedBlocks(msg.id, msg.blocks, onPreviewImages)
      ) : (
        <>
          {msg.thinking.trim().length > 0 && (
            <ThoughtsBlock
              thinking={msg.thinking}
              isLiveThinking={false}
              defaultOpen={false}
            />
          )}
          {msg.content.length > 0 && <MarkdownRenderer content={msg.content} />}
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
  messages: Message[];
  disabledRewind: boolean;
  onCopy: (text: string) => void;
  onRewind: (seq: number) => void;
  onPreviewImages: (images: LightboxImage[], index: number) => void;
}

const MessageHistory = memo(function MessageHistory({
  messages,
  disabledRewind,
  onCopy,
  onRewind,
  onPreviewImages,
}: MessageHistoryProps) {
  return (
    <>
      {messages.map((msg) => {
        if (msg.role === 'user') {
          return msg.wakeup_source ? (
            <TerminalWakeupRow key={msg.id} msg={msg} />
          ) : (
            <UserMessageRow
              key={msg.id}
              msg={msg}
              disabledRewind={disabledRewind}
              onCopy={onCopy}
              onRewind={onRewind}
              onPreviewImages={onPreviewImages}
            />
          );
        }
        return (
          <AssistantMessageRow
            key={msg.id}
            msg={msg}
            onCopy={onCopy}
            onPreviewImages={onPreviewImages}
          />
        );
      })}
    </>
  );
});

export function MessageList({
  chatId,
  messages,
  liveStream,
  isGenerating,
  loading,
  onCopy,
  onRewind,
  onPreviewImages,
  hasProviders,
  onOpenSettings,
}: MessageListProps) {
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const stickToBottomRef = useRef<boolean>(true);
  const prevOuterScrollTopRef = useRef<number>(0);
  const prevChatIdRef = useRef<string | null | undefined>(chatId);
  const prevMessageCountRef = useRef<number>(messages.length);
  const prevHasLiveRef = useRef<boolean>(Boolean(liveStream));
  const effectiveGenerating = isGenerating ?? liveStream !== null;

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
  };

  useLayoutEffect(() => {
    const hasLive = Boolean(liveStream);
    const chatChanged = chatId !== prevChatIdRef.current;
    const grewMessages = messages.length > prevMessageCountRef.current;
    const startedLive = hasLive && !prevHasLiveRef.current;

    if (chatChanged || grewMessages || startedLive) {
      stickToBottomRef.current = true;
    }

    prevChatIdRef.current = chatId;
    prevMessageCountRef.current = messages.length;
    prevHasLiveRef.current = hasLive;

    const el = scrollRef.current;
    if (el && stickToBottomRef.current) {
      el.scrollTop = el.scrollHeight;
      prevOuterScrollTopRef.current = el.scrollTop;
    }
  }, [
    chatId,
    messages,
    liveStream,
    liveStream?.displayedContent,
    liveStream?.displayedThinking,
    liveStream?.activeStage,
    liveStream?.blocks,
  ]);

  if (loading && messages.length === 0 && !liveStream) {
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

  if (messages.length === 0 && !liveStream) {
    return (
      <div className="message-scroll" ref={scrollRef} onScroll={handleScroll}>
        <div className="empty-state">
          <h1 className="empty-state-title">HARNESS2000</h1>
          <p className="empty-state-subtitle">
            Select a model below or configure a provider to start chatting.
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

  return (
    <div className="message-scroll" ref={scrollRef} onScroll={handleScroll}>
      <div className="message-column">
        <MessageHistory
          messages={messages}
          disabledRewind={effectiveGenerating}
          onCopy={onCopy}
          onRewind={onRewind}
          onPreviewImages={onPreviewImages}
        />

        {liveStream && (
          <div className="message-assistant message-assistant-live">
            {hasLiveBlocks ? (
              renderLiveBlocks(liveStream, liveStream.blocks, onPreviewImages)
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
              </>
            )}
            <StageTimer live={liveStream} />
          </div>
        )}
      </div>
    </div>
  );
}
