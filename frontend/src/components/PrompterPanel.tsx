import { memo, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
  AlertTriangle,
  ArrowUp,
  Loader2,
  Pencil,
  RotateCcw,
  Sparkles,
  X,
} from 'lucide-react';
import type { PrompterMessage, PrompterSessionState } from '../types';
import { getLatestFinalPrompt, parsePrompterAssistantContent } from '../utils/prompter';
import { MarkdownRenderer } from './MarkdownRenderer';

const EMPTY_PROMPTER_MESSAGES: PrompterMessage[] = [];

export interface PrompterPanelProps {
  session: PrompterSessionState | undefined;
  onSendToChat: (finalPrompt: string) => void;
  onClear: () => void;
  onClose: () => void;
  onStartEdit: (text: string) => void;
  onChangeEdit: (text: string) => void;
  onCancelEdit: () => void;
  onDismissError: () => void;
  sendDisabled?: boolean;
}

const AUTO_SCROLL_THRESHOLD_PX = 36;
const MAX_EDIT_TEXTAREA_HEIGHT_PX = 220;

interface PrompterEditTextareaProps {
  value: string;
  onChange: (value: string) => void;
  onSubmit: () => void;
  onCancel: () => void;
}

function PrompterEditTextarea({
  value,
  onChange,
  onSubmit,
  onCancel,
}: PrompterEditTextareaProps) {
  const textareaRef = useRef<HTMLTextAreaElement | null>(null);

  useEffect(() => {
    const el = textareaRef.current;
    if (!el) return;
    el.focus();
    const len = el.value.length;
    el.setSelectionRange(len, len);
  }, []);

  useLayoutEffect(() => {
    const el = textareaRef.current;
    if (!el) return;
    el.style.height = 'auto';
    el.style.height = `${Math.min(el.scrollHeight, MAX_EDIT_TEXTAREA_HEIGHT_PX)}px`;
  }, [value]);

  return (
    <textarea
      ref={textareaRef}
      className="prompter-final-textarea"
      value={value}
      onChange={(e) => onChange(e.target.value)}
      onKeyDown={(e) => {
        if (e.key === 'Escape') {
          e.preventDefault();
          onCancel();
          return;
        }
        if ((e.ctrlKey || e.metaKey) && e.key === 'Enter') {
          e.preventDefault();
          onSubmit();
        }
      }}
      rows={3}
      aria-label="Edit refined prompt"
    />
  );
}

export const PrompterPanel = memo(function PrompterPanel({
  session,
  onSendToChat,
  onClear,
  onClose,
  onStartEdit,
  onChangeEdit,
  onCancelEdit,
  onDismissError,
  sendDisabled = false,
}: PrompterPanelProps) {
  const messages = session?.messages ?? EMPTY_PROMPTER_MESSAGES;
  const isGenerating = Boolean(session?.isGenerating);
  const error = session?.error ?? null;
  const editingPrompt = session?.editingPrompt ?? null;

  const [editingMsgId, setEditingMsgId] = useState<string | null>(null);
  const bodyRef = useRef<HTMLDivElement | null>(null);
  const shouldAutoScrollRef = useRef(true);
  const prevMsgCountRef = useRef(messages.length);

  const parsedEntries = useMemo(
    () =>
      messages.map((msg) => ({
        msg,
        parsed:
          msg.role === 'assistant'
            ? parsePrompterAssistantContent(msg.content, Boolean(msg.isStreaming))
            : null,
      })),
    [messages],
  );

  const lastFinalPromptMsgId = useMemo(() => {
    for (let i = parsedEntries.length - 1; i >= 0; i -= 1) {
      const entry = parsedEntries[i];
      if (entry.msg.role === 'assistant' && entry.parsed?.finalPrompt !== null) {
        return entry.msg.id;
      }
    }
    return null;
  }, [parsedEntries]);

  const latestFinalPrompt = useMemo(() => getLatestFinalPrompt(messages), [messages]);

  const activeEditingMsgId =
    editingPrompt === null
      ? null
      : editingMsgId !== null && messages.some((m) => m.id === editingMsgId)
        ? editingMsgId
        : lastFinalPromptMsgId;

  const lastMessage = messages.length > 0 ? messages[messages.length - 1] : null;
  const lastContentLen = lastMessage?.content.length ?? 0;
  const lastThinkingLen = lastMessage?.thinking?.length ?? 0;

  useLayoutEffect(() => {
    const body = bodyRef.current;
    const prevCount = prevMsgCountRef.current;
    prevMsgCountRef.current = messages.length;

    if (!body) return;

    if (messages.length > prevCount) {
      shouldAutoScrollRef.current = true;
    }

    if (shouldAutoScrollRef.current) {
      body.scrollTop = body.scrollHeight;
    }
  }, [messages.length, lastContentLen, lastThinkingLen]);

  useEffect(() => {
    const body = bodyRef.current;
    if (!body || typeof ResizeObserver === 'undefined') return;
    const ro = new ResizeObserver(() => {
      if (shouldAutoScrollRef.current) {
        body.scrollTop = body.scrollHeight;
      }
    });
    ro.observe(body);
    return () => ro.disconnect();
  }, [messages.length]);

  const handleBodyScroll = () => {
    const body = bodyRef.current;
    if (!body) return;
    const distanceFromBottom = body.scrollHeight - body.scrollTop - body.clientHeight;
    shouldAutoScrollRef.current = distanceFromBottom <= AUTO_SCROLL_THRESHOLD_PX;
  };

  const isThinkingPhase =
    isGenerating &&
    lastMessage?.role === 'assistant' &&
    Boolean(lastMessage.thinking) &&
    lastMessage.content.length === 0;

  return (
    <section className="prompter-panel" aria-label="Prompter Mode">
      <div className="prompter-header">
        <div className="prompter-header-left">
          <Sparkles size={13} className="prompter-header-icon" aria-hidden="true" />
          <span className="prompter-title">Prompter</span>
          {isGenerating ? (
            <span className="prompter-status active">
              <Loader2 size={11} className="spin" aria-hidden="true" />
              <span>{isThinkingPhase ? 'Thinking...' : 'Drafting...'}</span>
            </span>
          ) : latestFinalPrompt ? (
            <span className="prompter-status ready">Ready</span>
          ) : null}
        </div>

        <div className="prompter-header-actions">
          {messages.length > 0 && (
            <button
              type="button"
              className="prompter-header-btn"
              onMouseDown={(e) => e.preventDefault()}
              onClick={onClear}
              title="Clear prompter conversation"
              aria-label="Clear prompter conversation"
            >
              <RotateCcw size={12} aria-hidden="true" />
              <span>Clear</span>
            </button>
          )}
          <button
            type="button"
            className="prompter-close-btn"
            onMouseDown={(e) => e.preventDefault()}
            onClick={onClose}
            title="Disable Prompter Mode"
            aria-label="Disable Prompter Mode"
          >
            <X size={13} aria-hidden="true" />
          </button>
        </div>
      </div>

      {messages.length === 0 && !error && (
        <div className="prompter-empty">
          Describe your task to clarify details and build a precise prompt.
        </div>
      )}

      {messages.length > 0 && (
        <div ref={bodyRef} className="prompter-body" onScroll={handleBodyScroll}>
          {parsedEntries.map(({ msg, parsed }) => {
            if (msg.role === 'user') {
              return (
                <div key={msg.id} className="prompter-msg-user">
                  {msg.content}
                </div>
              );
            }

            if (!parsed) return null;

            const hasThinking = Boolean(msg.thinking && msg.thinking.trim().length > 0);
            const hasLead = parsed.leadText.length > 0;
            const hasFinal = parsed.finalPrompt !== null;
            const hasTrailing = parsed.trailingText.length > 0;

            if (!hasThinking && !hasLead && !hasFinal && !hasTrailing) {
              return null;
            }

            const isEditingCard =
              hasFinal && editingPrompt !== null && activeEditingMsgId === msg.id;
            const editingText = isEditingCard ? editingPrompt : '';
            const finalPromptText = parsed.finalPrompt ?? '';

            return (
              <div key={msg.id} className="prompter-msg-assistant">
                {hasThinking && (
                  <details className="prompter-thoughts">
                    <summary>Thoughts</summary>
                    <div className="prompter-thoughts-body">{msg.thinking}</div>
                  </details>
                )}

                {hasLead && (
                  <div className="prompter-markdown">
                    <MarkdownRenderer
                      content={parsed.leadText}
                      streaming={Boolean(msg.isStreaming && !hasFinal)}
                    />
                  </div>
                )}

                {hasFinal && (
                  <div className="prompter-final-card">
                    <div className="prompter-final-header">
                      <div className="prompter-final-title">
                        <span>Refined prompt</span>
                        {parsed.isPromptStreaming && (
                          <Loader2 size={11} className="spin" aria-hidden="true" />
                        )}
                      </div>

                      <div className="prompter-final-actions">
                        {isEditingCard ? (
                          <>
                            <button
                              type="button"
                              className="prompter-btn-secondary"
                              onClick={() => {
                                setEditingMsgId(null);
                                onCancelEdit();
                              }}
                            >
                              Cancel
                            </button>
                            <button
                              type="button"
                              className="prompter-btn-primary"
                              disabled={sendDisabled || !editingText.trim()}
                              onClick={() => {
                                setEditingMsgId(null);
                                onSendToChat(editingText);
                              }}
                            >
                              <ArrowUp size={12} aria-hidden="true" />
                              <span>Send to chat</span>
                            </button>
                          </>
                        ) : (
                          <>
                            <button
                              type="button"
                              className="prompter-btn-secondary"
                              disabled={parsed.isPromptStreaming || sendDisabled}
                              onClick={() => {
                                setEditingMsgId(msg.id);
                                onStartEdit(finalPromptText);
                              }}
                            >
                              <Pencil size={11} aria-hidden="true" />
                              <span>Edit</span>
                            </button>
                            <button
                              type="button"
                              className="prompter-btn-primary"
                              disabled={
                                parsed.isPromptStreaming ||
                                sendDisabled ||
                                !finalPromptText.trim()
                              }
                              onClick={() => onSendToChat(finalPromptText)}
                            >
                              <ArrowUp size={12} aria-hidden="true" />
                              <span>Send to chat</span>
                            </button>
                          </>
                        )}
                      </div>
                    </div>

                    {isEditingCard ? (
                      <PrompterEditTextarea
                        value={editingText}
                        onChange={onChangeEdit}
                        onSubmit={() => {
                          if (!sendDisabled && editingText.trim()) {
                            setEditingMsgId(null);
                            onSendToChat(editingText);
                          }
                        }}
                        onCancel={() => {
                          setEditingMsgId(null);
                          onCancelEdit();
                        }}
                      />
                    ) : (
                      <div className="prompter-final-body">{finalPromptText}</div>
                    )}
                  </div>
                )}

                {hasTrailing && (
                  <div className="prompter-markdown">
                    <MarkdownRenderer
                      content={parsed.trailingText}
                      streaming={Boolean(msg.isStreaming)}
                    />
                  </div>
                )}
              </div>
            );
          })}
        </div>
      )}

      {error && (
        <div className="prompter-error" role="alert">
          <AlertTriangle size={12} className="prompter-error-icon" aria-hidden="true" />
          <span className="prompter-error-text">{error}</span>
          <button
            type="button"
            className="prompter-error-close"
            onClick={onDismissError}
            title="Dismiss error"
            aria-label="Dismiss error"
          >
            <X size={12} aria-hidden="true" />
          </button>
        </div>
      )}
    </section>
  );
});
