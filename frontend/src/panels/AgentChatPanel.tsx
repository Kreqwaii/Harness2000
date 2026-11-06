// Chat with a single agent: live thinking + content streaming via SSE.

import { useEffect, useRef, useState } from 'react';
import { Check, Copy, History } from 'lucide-react';
import * as api from '../api';
import { streamAgentMessage } from '../stream';
import { eventSocket } from '../eventSocket';
import { updateAgentInStore, useAgents } from '../agentsStore';
import type { Message, Project, Reasoning, ToolsMode } from '../types';
import { ChatMarkdown } from '../ChatMarkdown';

interface LiveMessage {
  role: string;
  content: string;
  thinking: string;
  tool_calls: ToolActivity[];
}

export interface ToolActivity {
  call_id: string;
  tool: string;
  arguments: string;
  result?: { is_error: boolean; summary: string };
}

function parseToolCalls(raw?: string | null): ToolActivity[] {
  if (!raw) return [];
  try {
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed) ? parsed : [];
  } catch {
    return [];
  }
}

// User messages taller than this many lines render collapsed with a "show more" toggle.
const USER_COLLAPSE_LINES = 10;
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
  const [error, setError] = useState<string | null>(null);
  const [showThinking, setShowThinking] = useState(true);
  const scrollRef = useRef<HTMLDivElement>(null);
  const abortRef = useRef<AbortController | null>(null);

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
      if (event.type === 'projects_changed') {
        api.listProjects().then(setProjects).catch(() => {});
      }
      if (event.type === 'tool_call' && event.agent_id === agentId) {
        setLive((current) =>
          current
            ? {
                ...current,
                tool_calls: [
                  ...current.tool_calls.filter((t) => t.call_id !== event.call_id),
                  { call_id: event.call_id, tool: event.tool, arguments: event.arguments },
                ],
              }
            : current,
        );
      }
      if (event.type === 'tool_result' && event.agent_id === agentId) {
        setLive((current) =>
          current
            ? {
                ...current,
                tool_calls: current.tool_calls.map((t) =>
                  t.call_id === event.call_id
                    ? { ...t, result: { is_error: event.is_error, summary: event.result_summary } }
                    : t,
                ),
              }
            : current,
        );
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
    setLive({ role: 'assistant', content: '', thinking: '', tool_calls: [] });

    const abort = new AbortController();
    abortRef.current = abort;
    try {
      await streamAgentMessage(agentId, content, (event, data) => {
        if (event === 'thinking' || event === 'content') {
          const chunk = JSON.parse(data);
          setLive((current) =>
            current
              ? { ...current, [event]: current[event] + chunk }
              : current,
          );
        } else if (event === 'tool_call') {
          const call = JSON.parse(data);
          setLive((current) =>
            current
              ? {
                  ...current,
                  tool_calls: [
                    ...current.tool_calls.filter((t) => t.call_id !== call.call_id),
                    { call_id: call.call_id, tool: call.tool, arguments: call.arguments },
                  ],
                }
              : current,
          );
        } else if (event === 'tool_result') {
          const res = JSON.parse(data);
          setLive((current) =>
            current
              ? {
                  ...current,
                  tool_calls: current.tool_calls.map((t) =>
                    t.call_id === res.call_id
                      ? { ...t, result: { is_error: res.is_error, summary: res.result_summary } }
                      : t,
                  ),
                }
              : current,
          );
        } else if (event === 'error') {
          setError(data);
        }
      }, abort.signal);
    } catch (e) {
      // Aborted stop is not an error.
      if (!abort.signal.aborted) {
        setError(String(e));
      }
    } finally {
      abortRef.current = null;
      setStreaming(false);
      api.getConversation(agentId)
        .then((updated) => {
          setHistory(updated);
          setLive(null);
        })
        .catch(() => {
          setLive(null);
        });
    }
  };

  // Instant stop: abort the SSE fetch client-side and tell the backend to
  // kill the upstream stream and tool loop immediately.
  const onStop = () => {
    abortRef.current?.abort();
    abortRef.current = null;
    api.stopAgent(agentId).catch(() => {});
    setStreaming(false);
    api.getConversation(agentId)
      .then((updated) => {
        setHistory(updated);
        setLive(null);
      })
      .catch(() => {});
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
      <div className="chat-scroll scroll-fill" ref={scrollRef}>
        {history.map((message) => (
          <ChatEntry
            key={message.id}
            role={message.role}
            content={message.content}
            thinking={message.thinking}
            toolCalls={parseToolCalls(message.tool_calls)}
            showThinking={showThinking}
            // Rewind (Antigravity-style) is only available on user messages.
            onRewind={message.role === 'user' ? () => onRewind(message.id) : undefined}
          />
        ))}
        {/* Status sits above the live reply (above its thoughts block). */}
        {streaming && live?.content === '' && (!live.tool_calls || live.tool_calls.length === 0) && <ThinkingStatus />}
        {live && (
          <ChatEntry
            role={live.role}
            content={live.content}
            thinking={live.thinking === '' ? null : live.thinking}
            toolCalls={live.tool_calls}
            showThinking={showThinking}
            live
          />
        )}
        {history.length === 0 && !live && <div className="empty-hint">Say something…</div>}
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

function ChatEntry({
  role,
  content,
  thinking,
  toolCalls,
  showThinking,
  live,
  onRewind,
}: {
  role: string;
  content: string;
  thinking: string | null;
  toolCalls?: ToolActivity[];
  showThinking: boolean;
  live?: boolean;
  onRewind?: () => void;
}) {
  const [expanded, setExpanded] = useState(false);
  const [copied, setCopied] = useState(false);
  const smoothContent = useSmoothText(content);
  const smoothThinking = useSmoothText(thinking ?? '');
  const collapsible = role === 'user' && content.split('\n').length > USER_COLLAPSE_LINES && !live;
  const lines = content.split('\n');
  const visible = collapsible && !expanded ? lines.slice(-USER_COLLAPSE_LINES).join('\n') : content;
  const shownContent = live ? smoothContent : content;
  const shownThinking = live ? smoothThinking : thinking;
  const hasToolCalls = toolCalls && toolCalls.length > 0;
  return (
    <div className={`chat-message${live ? ' chat-live' : ''}`}>
      <div className={`chat-entry chat-${role}`}>
        {showThinking && shownThinking !== null && shownThinking !== '' && (
          <details className="thinking-block" open={live && content === '' && !hasToolCalls}>
            <summary>thoughts</summary>
            <div className="thinking-text">{shownThinking}</div>
          </details>
        )}
        {hasToolCalls && (
          <div className="tool-activity">
            {toolCalls.map((t) => (
              <ToolCallBlock key={t.call_id} tool={t} />
            ))}
          </div>
        )}
        {(shownContent !== '' || (!hasToolCalls && !shownThinking)) && (
          <div className="chat-text">
            {/* Assistant text renders as markdown live, while the buffer still chases. */}
            {role === 'assistant' ? (
              <ChatMarkdown text={live ? shownContent : visible} />
            ) : live ? (
              shownContent
            ) : (
              visible
            )}
            {collapsible && !expanded && (
              <button className="expand-btn" onClick={() => setExpanded(true)}>
                … show more
              </button>
            )}
            {live && shownContent.length < content.length && <span className="stream-fade" aria-hidden />}
          </div>
        )}
      </div>
      {/* Action row sits outside the message border, under its bottom edge. */}
      {!live && (
        <div className="chat-actions">
          <button
            className={`chat-action-btn${copied ? ' copied' : ''}`}
            title="Copy message"
            onClick={() => {
              navigator.clipboard.writeText(content);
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
