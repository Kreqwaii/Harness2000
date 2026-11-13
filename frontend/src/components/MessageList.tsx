import { memo, useEffect, useRef, useState } from 'react';
import {
  Check,
  ChevronDown,
  ChevronRight,
  Copy,
  Loader2,
  RotateCcw,
  Settings,
} from 'lucide-react';
import type { LiveStreamState, Message } from '../types';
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
  hasProviders: boolean;
  onOpenSettings: () => void;
}

const COPY_FEEDBACK_MS = 1800;
const AUTO_SCROLL_THRESHOLD_PX = 48;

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
  defaultOpen: boolean;
}

const ThoughtsBlock = memo(function ThoughtsBlock({
  thinking,
  isLiveThinking,
  defaultOpen,
}: ThoughtsBlockProps) {
  const [manualOpen, setManualOpen] = useState<boolean | null>(null);

  const isOpen = manualOpen !== null ? manualOpen : defaultOpen;

  return (
    <div className="thoughts-box">
      <button
        type="button"
        className={`thoughts-header${isLiveThinking ? ' active' : ''}`}
        onClick={() => setManualOpen(!isOpen)}
        aria-expanded={isOpen}
      >
        <span>{isLiveThinking ? 'Thinking...' : 'Thoughts'}</span>
        {isOpen ? (
          <ChevronDown size={14} aria-hidden="true" />
        ) : (
          <ChevronRight size={14} aria-hidden="true" />
        )}
      </button>
      {isOpen && <div className="thoughts-body">{thinking}</div>}
    </div>
  );
});

interface UserMessageRowProps {
  msg: Message;
  disabledRewind: boolean;
  onCopy: (text: string) => void;
  onRewind: (seq: number) => void;
}

const UserMessageRow = memo(function UserMessageRow({
  msg,
  disabledRewind,
  onCopy,
  onRewind,
}: UserMessageRowProps) {
  return (
    <div className="message-user">
      <div className="message-user-bubble">{msg.content}</div>
      <div className="message-user-actions">
        <CopyActionButton text={msg.content} onCopy={onCopy} />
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

interface AssistantMessageRowProps {
  msg: Message;
  onCopy: (text: string) => void;
}

const AssistantMessageRow = memo(function AssistantMessageRow({
  msg,
  onCopy,
}: AssistantMessageRowProps) {
  return (
    <div className="message-assistant">
      {msg.thinking.trim().length > 0 && (
        <ThoughtsBlock
          thinking={msg.thinking}
          isLiveThinking={false}
          defaultOpen={false}
        />
      )}
      {msg.content.length > 0 && <MarkdownRenderer content={msg.content} />}
      {msg.stopped && <span className="stopped-badge">Stopped</span>}
      <StageTimer timings={msg.timings} />
      <div className="message-assistant-footer">
        <CopyActionButton text={msg.content} onCopy={onCopy} />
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
}

const MessageHistory = memo(function MessageHistory({
  messages,
  disabledRewind,
  onCopy,
  onRewind,
}: MessageHistoryProps) {
  return (
    <>
      {messages.map((msg) =>
        msg.role === 'user' ? (
          <UserMessageRow
            key={msg.id}
            msg={msg}
            disabledRewind={disabledRewind}
            onCopy={onCopy}
            onRewind={onRewind}
          />
        ) : (
          <AssistantMessageRow key={msg.id} msg={msg} onCopy={onCopy} />
        ),
      )}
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
  hasProviders,
  onOpenSettings,
}: MessageListProps) {
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const stickToBottomRef = useRef<boolean>(true);
  const prevChatIdRef = useRef<string | null | undefined>(chatId);
  const prevMessageCountRef = useRef<number>(messages.length);
  const prevHasLiveRef = useRef<boolean>(Boolean(liveStream));
  const effectiveGenerating = isGenerating ?? liveStream !== null;

  const handleScroll = () => {
    const el = scrollRef.current;
    if (!el) return;
    const distanceFromBottom = el.scrollHeight - el.scrollTop - el.clientHeight;
    stickToBottomRef.current = distanceFromBottom <= AUTO_SCROLL_THRESHOLD_PX;
  };

  useEffect(() => {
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
    }
  }, [
    chatId,
    messages,
    liveStream,
    liveStream?.displayedContent,
    liveStream?.displayedThinking,
    liveStream?.activeStage,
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

  return (
    <div className="message-scroll" ref={scrollRef} onScroll={handleScroll}>
      <div className="message-column">
        <MessageHistory
          messages={messages}
          disabledRewind={effectiveGenerating}
          onCopy={onCopy}
          onRewind={onRewind}
        />

        {liveStream && (
          <div className="message-assistant message-assistant-live">
            {liveStream.displayedThinking.length > 0 && (
              <ThoughtsBlock
                key={liveStream.totalStartedAtMs}
                thinking={liveStream.displayedThinking}
                isLiveThinking={liveStream.activeStage === 'thinking'}
                defaultOpen={
                  liveStream.activeStage === 'thinking' ||
                  liveStream.displayedContent.length === 0
                }
              />
            )}
            {liveStream.displayedContent.length > 0 && (
              <MarkdownRenderer content={liveStream.displayedContent} streaming />
            )}
            <StageTimer live={liveStream} />
          </div>
        )}
      </div>
    </div>
  );
}
