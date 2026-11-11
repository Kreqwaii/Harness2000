// Chat with a single agent: live thinking + content streaming via SSE.

import { useEffect, useRef, useState } from 'react';
import { Check, Copy, History } from 'lucide-react';
import * as api from '../api';
import { streamAgentMessage } from '../stream';
import { eventSocket } from '../eventSocket';
import { updateAgentInStore, useAgents } from '../agentsStore';
import type { Message, Project, Reasoning, ToolsMode } from '../types';
import { ChatMarkdown } from '../ChatMarkdown';

export type ChatBlock =
  | { type: 'thinking'; text: string }
  | { type: 'text'; text: string }
  | { type: 'tool'; tool: ToolActivity };

interface LiveMessage {
  role: string;
  blocks: ChatBlock[];
}

export interface ToolActivity {
  call_id: string;
  tool: string;
  arguments: string;
  result?: { is_error: boolean; summary: string };
}

function parseBlocks(message: Message): ChatBlock[] {
  if (message.tool_calls) {
    try {
      const parsed = JSON.parse(message.tool_calls);
      if (Array.isArray(parsed) && parsed.length > 0) {
        const hasBlocks = parsed.some((item: any) => typeof item.type === 'string');
        if (hasBlocks) {
          const blocks: ChatBlock[] = parsed.map((item: any) => {
            if (item.type === 'tool') {
              return {
                type: 'tool' as const,
                tool: {
                  call_id: item.call_id,
                  tool: item.tool,
                  arguments: item.arguments,
                  result: item.result,
                },
              };
            }
            return {
              type: item.type as 'thinking' | 'text',
              text: item.text ?? '',
            };
          });
          const hasText = blocks.some((b) => b.type === 'text');
          if (!hasText && message.content && message.content.trim()) {
            blocks.push({ type: 'text', text: message.content });
          }
          return blocks;
        }
        // Legacy rows (flat tool list) keep the old shape: thinking, content, then tools.
        const legacy: ChatBlock[] = [];
        if (message.thinking) {
          legacy.push({ type: 'thinking', text: message.thinking });
        }
        if (message.content) {
          legacy.push({ type: 'text', text: message.content });
        }
        parsed.forEach((t: any) => {
          legacy.push({ type: 'tool', tool: t });
        });
        return legacy;
      }
    } catch {}
  }
  const blocks: ChatBlock[] = [];
  if (message.thinking) {
    blocks.push({ type: 'thinking', text: message.thinking });
  }
  if (message.content) {
    blocks.push({ type: 'text', text: message.content });
  }
  return blocks;
}

// User messages taller than this many lines render collapsed with a "show more" toggle.
const USER_COLLAPSE_LINES = 10;
// Distance from the bottom (px) that still counts as "user is reading the tail".
const SCROLL_STICK_PX = 40;
// Id for the locally rendered copy of the message being sent (never persisted under this id).
const PENDING_MESSAGE_ID = 'pending-user-message';
const COPY_FEEDBACK_MS = 1000;
// Thinking status: rare one-word English verbs rotating while no content streams yet.
const THINKING_WORDS = [
  'Musing',
  'Ruminating',
  'Pondering',
  'Cogitating',
  'Contemplating',
  'Ideating',
  'Brewing',
  'Deliberating',
  'Percolating',
  'Scheming',
] as const;
const THINKING_WORD_INTERVAL_MS = 1800;
// Smooth catch-up render: shown text chases the buffer at these rates.
const SMOOTH_MIN_CHARS_PER_SEC = 60;
const SMOOTH_MAX_CHARS_PER_SEC = 900;

// Smooth catch-up text: the rendered portion chases the full text via rAF,
// so uneven SSE chunks flow as one continuous stream.
function useSmoothText(text: string): string {
  const [shownLength, setShownLength] = useState(0);
  const shownRef = useRef(0);
  const targetRef = useRef(0);
  const lastFrameRef = useRef(0);

  useEffect(() => {
    targetRef.current = text.length;
    // Reset when a new message stream starts.
    if (targetRef.current < shownRef.current) {
      shownRef.current = 0;
      setShownLength(0);
    }
  }, [text]);

  useEffect(() => {
    let raf: number;
    const tick = (now: number) => {
      const dt = Math.min((now - lastFrameRef.current) / 1000, 0.1);
      lastFrameRef.current = now;
      const gap = targetRef.current - shownRef.current;
      if (gap > 0) {
        // Adaptive speed: slow tail for small gaps, fast catch-up for big ones.
        const speed = Math.min(
          SMOOTH_MAX_CHARS_PER_SEC,
          Math.max(SMOOTH_MIN_CHARS_PER_SEC, gap * 4),
        );
        shownRef.current = Math.min(targetRef.current, shownRef.current + speed * dt);
        setShownLength(shownRef.current);
      }
      raf = requestAnimationFrame(tick);
    };
    raf = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(raf);
  }, []);

  return text.slice(0, shownLength);
}

// Claude-style status: spinning glyph + rotating one-word verb, fade between words.
function ThinkingStatus() {
  const [index, setIndex] = useState(0);
  useEffect(() => {
    const timer = setInterval(
      () => setIndex((i) => (i + 1) % THINKING_WORDS.length),
      THINKING_WORD_INTERVAL_MS,
    );
    return () => clearInterval(timer);
  }, []);
  return (
    <div className="thinking-status">
      <span className="thinking-status-spinner">✦</span>
      <span key={index} className="thinking-status-word">{THINKING_WORDS[index]}</span>
    </div>
  );
}

// Thinking stays open only while it is the tail of the reply.
function isLastBlock(blocks: ChatBlock[], index: number): boolean {
  return index === blocks.length - 1;
}

// Thoughts stream through the same catch-up render as the answer, so they never jump.
function ThinkingBlock({ text, live }: { text: string; live: boolean }) {
  const smoothText = useSmoothText(text);
  const shownText = live ? smoothText : text;
  return (
    <details className="thinking-block" open={live}>
      <summary>thoughts</summary>
      <div className="thinking-text">{shownText}</div>
    </details>
  );
}

function ToolCallBlock({ tool }: { tool: ToolActivity }) {
  return (
    <details className="tool-block">
      <summary>
        <span className="tool-name">{tool.tool}</span>
      </summary>
      <div className="tool-details">
        {tool.arguments && (
          <div className="tool-detail-section">
            <div className="tool-detail-label">Arguments:</div>
            <pre className="tool-args">{tool.arguments}</pre>
          </div>
        )}
        {tool.result && (
          <div className="tool-detail-section">
            <div className="tool-detail-label">Result:</div>
            <pre className={`tool-result${tool.result.is_error ? ' is-error' : ''}`}>
              {tool.result.summary}
            </pre>
          </div>
        )}
        {!tool.result && (
          <div className="tool-detail-section">
            <div className="tool-detail-label">Status:</div>
            <span className="tool-args">running…</span>
          </div>
        )}
      </div>
    </details>
  );
}

export function AgentChatPanel({ agentId }: { agentId: string }) {
  const { agents } = useAgents();
  const agent = agents.find((a) => a.id === agentId);
  const [history, setHistory] = useState<Message[]>([]);
  const [input, setInput] = useState('');
  const [streaming, setStreaming] = useState(false);
  const [live, setLive] = useState<LiveMessage | null>(null);
  // The user's own line is appended locally on send so it stays visible while the reply streams;
  // the first message_saved event for the conversation replaces it with the persisted rows.
  const [pending, setPending] = useState<Message | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [showThinking, setShowThinking] = useState(true);
  const scrollRef = useRef<HTMLDivElement>(null);
  const abortRef = useRef<AbortController | null>(null);

  useEffect(() => {
    if (agentId === '') {
      return;
    }
    api.getConversation(agentId).then((rows) => { setHistory(rows); setPending(null); }).catch(() => setHistory([]));
    return eventSocket.subscribe((event) => {
      // Only the persisted assistant reply replaces the live stream. The backend also emits
      // message_saved for the user message right at the start of /send, which used to kill
      // the live block before the first token arrived.
      if (event.type === 'message_saved' && event.agent_id === agentId && event.role === 'assistant') {
        // Re-fetch on persist to stay in sync across panels.
        api.getConversation(agentId).then((updated) => {
          setHistory(updated);
          setPending(null);
          setLive(null);
        }).catch(() => {});
      }
      if (event.type === 'projects_changed') {
        api.listProjects().then(setProjects).catch(() => {});
      }
    });
  }, [agentId]);

  const onSend = async () => {
    const content = input.trim();
    if (content === '' || streaming || agentId === '') {
      return;
    }
    if (agent && agent.model.trim() === '') {
      return;
    }
    setInput('');
    setStreaming(true);
    setError(null);
    setPending({
      id: PENDING_MESSAGE_ID,
      agent_id: agentId,
      role: 'user',
      content,
      thinking: null,
      tool_calls: null,
      timestamp: new Date().toISOString(),
    });
    setLive({ role: 'assistant', blocks: [] });

    const abort = new AbortController();
    abortRef.current = abort;
    try {
      await streamAgentMessage(agentId, content, (event, data) => {
        if (event === 'thinking') {
          const chunk = JSON.parse(data);
          setLive((current) => {
            if (!current) return current;
            const blocks = [...current.blocks];
            const last = blocks[blocks.length - 1];
            if (last && last.type === 'thinking') {
              blocks[blocks.length - 1] = { ...last, text: (last.text ?? '') + chunk };
            } else {
              blocks.push({ type: 'thinking', text: chunk });
            }
            return { ...current, blocks };
          });
        } else if (event === 'content') {
          const chunk = JSON.parse(data);
          setLive((current) => {
            if (!current) return current;
            const blocks = [...current.blocks];
            const last = blocks[blocks.length - 1];
            if (last && last.type === 'text') {
              blocks[blocks.length - 1] = { ...last, text: (last.text ?? '') + chunk };
            } else {
              blocks.push({ type: 'text', text: chunk });
            }
            return { ...current, blocks };
          });
        } else if (event === 'tool_call') {
          const call = JSON.parse(data);
          setLive((current) => {
            if (!current) return current;
            const exists = current.blocks.some(
              (b) => b.type === 'tool' && b.tool?.call_id === call.call_id,
            );
            if (exists) return current;
            return {
              ...current,
              blocks: [
                ...current.blocks,
                {
                  type: 'tool',
                  tool: { call_id: call.call_id, tool: call.tool, arguments: call.arguments },
                },
              ],
            };
          });
        } else if (event === 'tool_result') {
          const res = JSON.parse(data);
          setLive((current) => {
            if (!current) return current;
            return {
              ...current,
              blocks: current.blocks.map((b) =>
                b.type === 'tool' && b.tool?.call_id === res.call_id
                  ? {
                      ...b,
                      tool: {
                        ...b.tool,
                        result: { is_error: res.is_error, summary: res.result_summary },
                      },
                    }
                  : b,
              ),
            };
          });
        } else if (event === 'error') {
          setError(data);
        }
      }, abort.signal);
    } catch (e) {
      if (!abort.signal.aborted) {
        setError(String(e));
      }
    } finally {
      abortRef.current = null;
      setStreaming(false);
      setTimeout(() => {
        api.getConversation(agentId)
          .then((updated) => {
            if (updated.length > 0) {
              setHistory(updated);
              setPending(null);
              setLive(null);
            }
          })
          .catch(() => {});
      }, 200);
    }
  };

  // Stop button: simply tells the backend to stop.
  // NEVER clears or deletes anything from the chat.
  const onStop = () => {
    api.stopAgent(agentId).catch(() => {});
    setStreaming(false);
    abortRef.current?.abort();
    abortRef.current = null;
  };

  const [projects, setProjects] = useState<Project[]>([]);
  useEffect(() => {
    api.listProjects().then(setProjects).catch(() => setProjects([]));
  }, []);

  const onAgentSettingChange = async (patch: {
    model?: string;
    reasoning?: Reasoning;
    project_id?: string | null;
    tools_mode?: ToolsMode;
  }) => {
    if (agentId === '') {
      return;
    }
    updateAgentInStore(agentId, patch);
    try {
      await api.updateAgent(agentId, patch);
    } catch {
      // Roll back only the fields this change touched, not a stale snapshot.
      const rollback: { model?: string; reasoning?: Reasoning; project_id?: string | null; tools_mode?: ToolsMode } = {};
      if (patch.model !== undefined) rollback.model = agent?.model;
      if (patch.reasoning !== undefined) rollback.reasoning = agent?.reasoning;
      if (patch.project_id !== undefined) rollback.project_id = agent?.project_id;
      if (patch.tools_mode !== undefined) rollback.tools_mode = agent?.tools_mode;
      updateAgentInStore(agentId, rollback);
    }
  };

  const onRewind = async (messageId: string) => {
    abortRef.current?.abort();
    abortRef.current = null;
    setStreaming(false);
    setLive(null);
    setError(null);
    try {
      const { content } = await api.rewindConversation(agentId, messageId);
      // Antigravity-style: rewound user text goes back to the input for editing.
      setInput(content);
      const updated = await api.getConversation(agentId);
      setHistory(updated);
    } catch {
      // Rewound message already gone (e.g. second click) — just refresh.
      api.getConversation(agentId).then(setHistory).catch(() => {});
    }
  };

  // Follow the stream: keep the newest block in view while the reply grows.
  // Depends on every piece of the list, not just live/history, so the first tick after the
  // panel mounts also reaches the bottom instead of leaving the view at scrollTop 0.
  // Runs before the browser paints, so that tick must not look like "user scrolled away".
  const scrollPinnedRef = useRef(true);
  useEffect(() => {
    const scroll = scrollRef.current;
    if (!scroll) {
      return;
    }
    if (scrollPinnedRef.current) {
      scroll.scrollTop = scroll.scrollHeight;
    }
  }, [history, pending, live, streaming, error]);

  // User moved the wheel/touchpad: follow the tail only while they stay at the bottom.
  const onScroll = () => {
    const scroll = scrollRef.current;
    if (!scroll) {
      return;
    }
    scrollPinnedRef.current = scroll.scrollHeight - scroll.scrollTop - scroll.clientHeight < SCROLL_STICK_PX;
  };

  const noModel = !agent || agent.model.trim() === '';
  const sendDisabled = streaming || input.trim() === '' || noModel;
  return (
    <div className="fill-column">
      <div className="chat-toolbar">
        {agent && (
          <>
            <select
              value={agent.model}
              onChange={(e) => onAgentSettingChange({ model: e.target.value })}
            >
              {agent.model === '' && <option value=""></option>}
              <ChatModelOptions agent={agent} />
            </select>
            <select
              value={agent.reasoning}
              onChange={(e) => onAgentSettingChange({ reasoning: e.target.value as Reasoning })}
            >
              <option value="low">Low</option>
              <option value="medium">Medium</option>
              <option value="high">High</option>
            </select>
            <select
              value={agent.tools_mode ?? 'standard'}
              title="Tools access mode: Standard = workspace folder only, Omni = full disk"
              onChange={(e) => onAgentSettingChange({ tools_mode: e.target.value as ToolsMode })}
            >
              <option value="standard">Standard</option>
              <option value="omni">Omni</option>
            </select>
            {/* Project locks after the first message: still visible, but disabled. */}
            <select
              value={agent.project_id ?? ''}
              disabled={history.length > 0}
              title={history.length > 0 ? 'Project is locked after the first message' : undefined}
              onChange={(e) =>
                onAgentSettingChange({ project_id: e.target.value === '' ? null : e.target.value })
              }
            >
              <option value="">No project</option>
              {projects.map((project) => (
                <option key={project.id} value={project.id}>{project.name}</option>
              ))}
            </select>
          </>
        )}
        <button className="panel-btn" onClick={() => setShowThinking((v) => !v)}>
          {showThinking ? 'Hide thoughts' : 'Show thoughts'}
        </button>
      </div>
      <div className="chat-scroll scroll-fill" ref={scrollRef} onScroll={onScroll}>
        {history.map((message) => (
          <ChatEntry
            key={message.id}
            role={message.role}
            blocks={parseBlocks(message)}
            showThinking={showThinking}
            // Rewind (Antigravity-style) is only available on user messages.
            onRewind={message.role === 'user' ? () => onRewind(message.id) : undefined}
          />
        ))}
        {pending && (
          <ChatEntry role={pending.role} blocks={parseBlocks(pending)} showThinking={showThinking} />
        )}
        {/* Status sits above the live reply (above its thoughts block). */}
        {streaming && (!live || live.blocks.length === 0) && <ThinkingStatus />}
        {live && (
          <ChatEntry
            role={live.role}
            blocks={live.blocks}
            showThinking={showThinking}
            live
          />
        )}
        {history.length === 0 && !pending && !live && <div className="empty-hint">Say something…</div>}
        {error && <div className="chat-error">[error] {error}</div>}
      </div>
      <div className="chat-input-row">
        <textarea
          rows={2}
          value={input}
          placeholder={
            agentId === ''
              ? 'No agent selected'
              : noModel
                ? 'Select a model to chat…'
                : 'Message… (Enter to send, Shift+Enter for newline)'
          }
          disabled={agentId === '' || noModel}
          onChange={(e) => setInput(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter' && !e.shiftKey) {
              e.preventDefault();
              onSend();
            }
          }}
        />
        {streaming ? (
          <button className="chat-stop-btn" onClick={onStop}>Stop</button>
        ) : (
          <button onClick={onSend} disabled={sendDisabled}>Send</button>
        )}
      </div>
    </div>
  );
}

function ChatModelOptions({ agent }: { agent: { id: string; provider_id: string; model: string } }) {
  const [models, setModels] = useState<string[]>([]);
  useEffect(() => {
    const load = () => {
      api.getSelectedModels(agent.provider_id)
        .then((res) => setModels(res))
        .catch(() => setModels([]));
    };
    load();
    // Provider model set changed — re-fetch and clear a stale model using the fresh list.
    return eventSocket.subscribe((event) => {
      if (event.type === 'provider_changed' && event.provider_id === agent.provider_id) {
        api.getSelectedModels(agent.provider_id)
          .then((res) => {
            setModels(res);
            if (agent.model !== '' && !res.includes(agent.model)) {
              updateAgentInStore(agent.id, { model: '' });
              api.updateAgent(agent.id, { model: '' }).catch(() => {});
            }
          })
          .catch(() => setModels([]));
      }
    });
  }, [agent.provider_id, agent.id]);
  return (
    <>
      {models.map((modelId) => (
        <option key={modelId} value={modelId}>{modelId}</option>
      ))}
      {agent.model !== '' && !models.includes(agent.model) && (
        <option value={agent.model}>{agent.model}</option>
      )}
    </>
  );
}

// Never render a selectable empty option: an unset model stays on "model…" placeholder.

// Assistant log entries: markdown rendering blocks, spaced as separate reply segments.
// The rendered portion chases the buffer while live, so bursts of chunks never jump.
function ChatTextBlock({ text, live }: { text: string; live?: boolean }) {
  const smoothText = useSmoothText(text);
  const shownText = live ? smoothText : text;
  return (
    <div className="chat-text-block">
      <ChatMarkdown text={shownText} />
    </div>
  );
}

function ChatEntry({
  role,
  blocks,
  showThinking,
  live,
  onRewind,
}: {
  role: string;
  blocks: ChatBlock[];
  showThinking: boolean;
  live?: boolean;
  onRewind?: () => void;
}) {
  const [expanded, setExpanded] = useState(false);
  const [copied, setCopied] = useState(false);

  // Full text for copying and rewind:
  const textBlocks = blocks.filter((b) => b.type === 'text');
  const fullText = textBlocks.map((b) => b.text ?? '').join('\n\n');
  const collapsible = role === 'user' && fullText.split('\n').length > USER_COLLAPSE_LINES && !live;
  const lines = fullText.split('\n');
  const visibleText = collapsible && !expanded ? lines.slice(-USER_COLLAPSE_LINES).join('\n') : fullText;

  return (
    <div className={`chat-message${live ? ' chat-live' : ''}`}>
      <div className={`chat-entry chat-${role}`}>
        {role === 'user' ? (
          <div className="chat-text">
            {visibleText}
            {collapsible && !expanded && (
              <button className="expand-btn" onClick={() => setExpanded(true)}>
                … show more
              </button>
            )}
          </div>
        ) : (
          blocks.map((block, idx) => {
            if (block.type === 'thinking') {
              if (!showThinking || !block.text) return null;
              return (
                <ThinkingBlock key={idx} text={block.text} live={live === true && isLastBlock(blocks, idx)} />
              );
            }
            if (block.type === 'tool' && block.tool) {
              return <ToolCallBlock key={block.tool.call_id || idx} tool={block.tool} />;
            }
            if (block.type === 'text' && block.text) {
              return (
                <ChatTextBlock key={idx} text={block.text} live={live} />
              );
            }
            return null;
          })
        )}
      </div>
      {!live && fullText !== '' && (
        <div className="chat-actions">
          <button
            className={`chat-action-btn${copied ? ' copied' : ''}`}
            title="Copy message"
            onClick={() => {
              navigator.clipboard.writeText(fullText);
              setCopied(true);
              setTimeout(() => setCopied(false), COPY_FEEDBACK_MS);
            }}
          >
            {copied ? <Check size={11} strokeWidth={2} /> : <Copy size={11} strokeWidth={2} />}
          </button>
          {onRewind && (
            <button className="chat-action-btn" title="Rewind context to this message" onClick={onRewind}>
              <History size={11} strokeWidth={2} />
            </button>
          )}
        </div>
      )}
    </div>
  );
}
