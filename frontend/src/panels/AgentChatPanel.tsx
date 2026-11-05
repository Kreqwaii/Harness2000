// Chat with a single agent: live thinking + content streaming via SSE.

import { useEffect, useRef, useState } from 'react';
import { History } from 'lucide-react';
import * as api from '../api';
import { streamAgentMessage } from '../stream';
import { eventSocket } from '../eventSocket';
import type { Message } from '../types';

interface LiveMessage {
  role: string;
  content: string;
  thinking: string;
}

const AUTO_SCROLL_THRESHOLD_PX = 80;

export function AgentChatPanel({ agentId }: { agentId: string }) {
  const [history, setHistory] = useState<Message[]>([]);
  const [input, setInput] = useState('');
  const [streaming, setStreaming] = useState(false);
  const [live, setLive] = useState<LiveMessage | null>(null);
  const [showThinking, setShowThinking] = useState(true);
  const scrollRef = useRef<HTMLDivElement>(null);
  const stickToBottom = useRef(true);

  useEffect(() => {
    if (agentId === '') {
      return;
    }
    api.getConversation(agentId).then(setHistory).catch(() => setHistory([]));
    return eventSocket.subscribe((event) => {
      if (event.type === 'message_saved' && event.agent_id === agentId) {
        // Re-fetch on persist to stay in sync across panels.
        api.getConversation(agentId).then(setHistory).catch(() => {});
      }
    });
  }, [agentId]);

  useEffect(() => {
    const node = scrollRef.current;
    if (node && stickToBottom.current) {
      node.scrollTop = node.scrollHeight;
    }
  }, [history, live]);

  const onScroll = () => {
    const node = scrollRef.current;
    if (!node) {
      return;
    }
    stickToBottom.current =
      node.scrollHeight - node.scrollTop - node.clientHeight < AUTO_SCROLL_THRESHOLD_PX;
  };

  const onSend = async () => {
    const content = input.trim();
    if (content === '' || streaming || agentId === '') {
      return;
    }
    setInput('');
    setStreaming(true);
    stickToBottom.current = true;
    setLive({ role: 'assistant', content: '', thinking: '' });

    try {
      await streamAgentMessage(agentId, content, (event, data) => {
        if (event === 'thinking' || event === 'content') {
          const chunk = JSON.parse(data);
          setLive((current) =>
            current
              ? { ...current, [event]: current[event] + chunk }
              : current,
          );
        } else if (event === 'error') {
          setLive((current) => (current ? { ...current, content: `${current.content}\n[error] ${data}` } : current));
        }
      });
    } catch (e) {
      setLive((current) => (current ? { ...current, content: `${current.content}\n[error] ${String(e)}` } : current));
    } finally {
      setStreaming(false);
      setLive(null);
      api.getConversation(agentId).then(setHistory).catch(() => {});
    }
  };

  const onRewind = async (messageId: string) => {
    setStreaming(false);
    setLive(null);
    try {
      const { content } = await api.rewindConversation(agentId, messageId);
      // Antigravity-style: rewound user text goes back to the input for editing.
      setInput(content);
      const updated = await api.getConversation(agentId);
      setHistory(updated);
      stickToBottom.current = true;
    } catch {
      // Rewound message already gone (e.g. second click) — just refresh.
      api.getConversation(agentId).then(setHistory).catch(() => {});
    }
  };

  return (
    <div className="fill-column">
      <div className="chat-toolbar">
        <button className="panel-btn" onClick={() => setShowThinking((v) => !v)}>
          {showThinking ? 'Hide thinking' : 'Show thinking'}
        </button>
        {streaming && <span className="streaming-badge">streaming…</span>}
      </div>
      <div className="chat-scroll scroll-fill" ref={scrollRef} onScroll={onScroll}>
        {history.map((message) => (
          <ChatEntry
            key={message.id}
            role={message.role}
            content={message.content}
            thinking={message.thinking}
            showThinking={showThinking}
            // Rewind (Antigravity-style) is only available on user messages.
            onRewind={message.role === 'user' ? () => onRewind(message.id) : undefined}
          />
        ))}
        {live && (
          <ChatEntry role={live.role} content={live.content} thinking={live.thinking === '' ? null : live.thinking} showThinking={showThinking} live />
        )}
        {history.length === 0 && !live && <div className="empty-hint">Say something…</div>}
      </div>
      <div className="chat-input-row">
        <textarea
          rows={2}
          value={input}
          placeholder={agentId === '' ? 'No agent selected' : 'Message… (Enter to send, Shift+Enter for newline)'}
          disabled={agentId === ''}
          onChange={(e) => setInput(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter' && !e.shiftKey) {
              e.preventDefault();
              onSend();
            }
          }}
        />
        <button onClick={onSend} disabled={streaming || input.trim() === ''}>
          Send
        </button>
      </div>
    </div>
  );
}

function ChatEntry({
  role,
  content,
  thinking,
  showThinking,
  live,
  onRewind,
}: {
  role: string;
  content: string;
  thinking: string | null;
  showThinking: boolean;
  live?: boolean;
  onRewind?: () => void;
}) {
  return (
    <div className={`chat-entry chat-${role}`}>
      {showThinking && thinking !== null && thinking !== '' && (
        <details className="thinking-block" open={live}>
          <summary>thinking</summary>
          <div className="thinking-text">{thinking}</div>
        </details>
      )}
      <div className="chat-text">
        {content}
        {live && <span className="caret" />}
      </div>
      {onRewind && !live && (
        <button className="rewind-btn" title="Rewind context to this message" onClick={onRewind}>
          <History size={13} strokeWidth={2.2} />
        </button>
      )}
    </div>
  );
}
