import {
  memo,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type TouchEvent as ReactTouchEvent,
  type WheelEvent as ReactWheelEvent,
} from 'react';
import {
  AlertTriangle,
  ArrowUp,
  BrainCircuit,
  Check,
  ChevronDown,
  ChevronRight,
  Cpu,
  Link2,
  Loader2,
  Paperclip,
  Pencil,
  RotateCcw,
  Sparkles,
  X,
} from 'lucide-react';
import type {
  PrompterMessage,
  PrompterModelConfig,
  PrompterSessionState,
  Provider,
} from '../types';
import {
  getLatestFinalPrompt,
  parsePrompterAssistantContent,
  PROMPTER_REASONING_OPTIONS,
  resolveEffectivePrompterConfig,
  type PrompterFallbackConfig,
} from '../utils/prompter';
import { MarkdownRenderer } from './MarkdownRenderer';

const EMPTY_PROMPTER_MESSAGES: PrompterMessage[] = [];
const EMPTY_MODELS: string[] = [];
const AUTO_SCROLL_THRESHOLD_PX = 36;
const MAX_EDIT_TEXTAREA_HEIGHT_PX = 220;
const MODEL_SEARCH_THRESHOLD = 5;
const THOUGHTS_SCROLL_EPSILON_PX = 2;
const THOUGHTS_REATTACH_BOTTOM_PX = 24;
const THOUGHTS_TOUCH_DETACH_PX = 12;

export interface PrompterPanelProps {
  session: PrompterSessionState | undefined;
  providers: Provider[];
  prompterConfig: PrompterModelConfig | null;
  fallbackConfig: PrompterFallbackConfig;
  onChangeConfig: (config: PrompterModelConfig | null) => void;
  onOpenSettings?: () => void;
  onSendToChat: (finalPrompt: string) => void;
  onClear: () => void;
  onClose: () => void;
  onStartEdit: (text: string) => void;
  onChangeEdit: (text: string) => void;
  onCancelEdit: () => void;
  onDismissError: () => void;
  sendDisabled?: boolean;
}

interface PrompterThoughtsBlockProps {
  thinking: string;
  isLiveThinking: boolean;
}

const PrompterThoughtsBlock = memo(function PrompterThoughtsBlock({
  thinking,
  isLiveThinking,
}: PrompterThoughtsBlockProps) {
  const [manualOpen, setManualOpen] = useState<boolean | null>(null);
  const bodyRef = useRef<HTMLDivElement | null>(null);
  const stickToBottomRef = useRef<boolean>(true);
  const prevScrollTopRef = useRef<number>(0);
  const autoScrollRafRef = useRef<number | null>(null);
  const isTouchingRef = useRef<boolean>(false);
  const touchMinYRef = useRef<number | null>(null);
  const isProgrammaticScrollRef = useRef<boolean>(false);

  const isOpen = manualOpen !== null ? manualOpen : isLiveThinking;

  const applyProgrammaticBodyScroll = useCallback((el: HTMLDivElement, nextTop: number) => {
    const prevTop = el.scrollTop;
    isProgrammaticScrollRef.current = true;
    el.scrollTop = nextTop;
    const appliedTop = el.scrollTop;
    prevScrollTopRef.current = appliedTop;
    if (Math.abs(appliedTop - prevTop) < THOUGHTS_SCROLL_EPSILON_PX) {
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
    if (delta < -THOUGHTS_SCROLL_EPSILON_PX && distanceFromBottom > 2) {
      stickToBottomRef.current = false;
      if (autoScrollRafRef.current !== null) {
        cancelAnimationFrame(autoScrollRafRef.current);
        autoScrollRafRef.current = null;
      }
    } else if (
      delta > THOUGHTS_SCROLL_EPSILON_PX &&
      distanceFromBottom <= THOUGHTS_REATTACH_BOTTOM_PX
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
    } else if (currentY - touchMinYRef.current >= THOUGHTS_TOUCH_DETACH_PX) {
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
    if (stickToBottomRef.current && isLiveThinking && isOpen) {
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
    if (!isLiveThinking || !isOpen) {
      if (autoScrollRafRef.current !== null) {
        cancelAnimationFrame(autoScrollRafRef.current);
        autoScrollRafRef.current = null;
      }
      return;
    }
    scheduleBodyScrollToBottom();
  }, [thinking, isOpen, isLiveThinking, scheduleBodyScrollToBottom]);

  useEffect(() => {
    return () => {
      if (autoScrollRafRef.current !== null) {
        cancelAnimationFrame(autoScrollRafRef.current);
        autoScrollRafRef.current = null;
      }
    };
  }, []);

  return (
    <div className="thoughts-box prompter-thoughts-box">
      <button
        type="button"
        className={`thoughts-header${isLiveThinking ? ' active' : ''}`}
        onClick={() => {
          const nextOpen = !isOpen;
          if (nextOpen && isLiveThinking) {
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
        <div
          className="thoughts-body prompter-thoughts-body"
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
  providers,
  prompterConfig,
  fallbackConfig,
  onChangeConfig,
  onOpenSettings,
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
  const [openMenu, setOpenMenu] = useState<'model' | 'reasoning' | null>(null);
  const [browsingProviderId, setBrowsingProviderId] = useState<string | null>(null);
  const [modelSearch, setModelSearch] = useState('');

  const bodyRef = useRef<HTMLDivElement | null>(null);
  const selectorsRef = useRef<HTMLDivElement | null>(null);
  const modelSearchInputRef = useRef<HTMLInputElement | null>(null);
  const shouldAutoScrollRef = useRef(true);
  const prevMsgCountRef = useRef(messages.length);

  const effective = useMemo(
    () => resolveEffectivePrompterConfig(providers, prompterConfig, fallbackConfig),
    [providers, prompterConfig, fallbackConfig],
  );

  const activeBrowsingProvider = useMemo(() => {
    if (browsingProviderId) {
      const found = providers.find((p) => p.id === browsingProviderId);
      if (found) return found;
    }
    return effective.provider ?? providers[0] ?? null;
  }, [browsingProviderId, effective.provider, providers]);

  const availableModels = activeBrowsingProvider?.selected_models ?? EMPTY_MODELS;
  const showModelSearch = availableModels.length > MODEL_SEARCH_THRESHOLD;
  const filteredModels = useMemo(() => {
    const query = modelSearch.trim().toLowerCase();
    if (!query) return availableModels;
    return availableModels.filter((m) => m.toLowerCase().includes(query));
  }, [availableModels, modelSearch]);

  const reasoningLabel =
    PROMPTER_REASONING_OPTIONS.find((opt) => opt.value === effective.reasoning)?.label ??
    'Off';

  useEffect(() => {
    if (openMenu === 'model' && showModelSearch) {
      modelSearchInputRef.current?.focus();
    }
  }, [openMenu, showModelSearch]);

  useEffect(() => {
    if (openMenu === null) return;
    const handleMouseDown = (event: MouseEvent) => {
      if (selectorsRef.current && !selectorsRef.current.contains(event.target as Node)) {
        setOpenMenu(null);
      }
    };
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        setOpenMenu(null);
      }
    };
    document.addEventListener('mousedown', handleMouseDown);
    document.addEventListener('keydown', handleKeyDown);
    return () => {
      document.removeEventListener('mousedown', handleMouseDown);
      document.removeEventListener('keydown', handleKeyDown);
    };
  }, [openMenu]);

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

  const modelButtonLabel = effective.model.trim() || 'Select model';
  const modelButtonTitle = effective.isUsingCustomConfig
    ? `Prompter model: ${effective.provider?.name ? `${effective.provider.name} / ` : ''}${modelButtonLabel}`
    : `Matching chat model (${modelButtonLabel})`;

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

        <div className="prompter-header-right">
          <div className="prompter-model-controls" ref={selectorsRef}>
            <div className="dropdown prompter-dropdown-model">
              <button
                type="button"
                className={`prompter-pill-trigger${openMenu === 'model' ? ' open' : ''}${
                  effective.isUsingCustomConfig ? ' custom' : ''
                }${!effective.hasValidModel ? ' warning' : ''}`}
                onMouseDown={(e) => e.preventDefault()}
                onClick={() => {
                  setOpenMenu((prev) => {
                    const next = prev === 'model' ? null : 'model';
                    if (next === 'model') {
                      setBrowsingProviderId(effective.provider?.id ?? providers[0]?.id ?? null);
                      setModelSearch('');
                    }
                    return next;
                  });
                }}
                aria-expanded={openMenu === 'model'}
                aria-haspopup="listbox"
                title={modelButtonTitle}
              >
                {!effective.hasValidModel ? (
                  <AlertTriangle size={11} aria-hidden="true" />
                ) : (
                  <Cpu size={11} aria-hidden="true" />
                )}
                <span className="prompter-pill-label">{modelButtonLabel}</span>
                {!effective.isUsingCustomConfig && effective.hasValidModel && (
                  <span className="prompter-pill-tag">Chat</span>
                )}
                <ChevronDown size={11} aria-hidden="true" />
              </button>

              {openMenu === 'model' && (
                <div
                  className="dropdown-menu prompter-dropdown-menu"
                  role="listbox"
                  aria-label="Prompter model"
                >
                  <div className="prompter-menu-top">
                    <button
                      type="button"
                      className={`dropdown-item prompter-follow-item${
                        !effective.isUsingCustomConfig ? ' selected' : ''
                      }`}
                      onClick={() => {
                        onChangeConfig(null);
                        setOpenMenu(null);
                      }}
                    >
                      <span className="prompter-follow-label">
                        <Link2 size={12} aria-hidden="true" />
                        <span>Follow chat model</span>
                      </span>
                      {!effective.isUsingCustomConfig && (
                        <Check size={13} aria-hidden="true" />
                      )}
                    </button>

                    {providers.length > 1 && (
                      <div className="prompter-provider-tabs" role="tablist" aria-label="Providers">
                        {providers.map((prov) => {
                          const isTabActive = activeBrowsingProvider?.id === prov.id;
                          return (
                            <button
                              key={prov.id}
                              type="button"
                              role="tab"
                              aria-selected={isTabActive}
                              className={`prompter-provider-tab${isTabActive ? ' active' : ''}`}
                              onClick={() => {
                                setBrowsingProviderId(prov.id);
                                setModelSearch('');
                              }}
                            >
                              {prov.name}
                            </button>
                          );
                        })}
                      </div>
                    )}
                  </div>

                  {providers.length === 0 ? (
                    <div className="dropdown-items">
                      <div className="dropdown-empty">No providers configured yet.</div>
                      {onOpenSettings && (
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
                      )}
                    </div>
                  ) : !activeBrowsingProvider || availableModels.length === 0 ? (
                    <div className="dropdown-items">
                      <div className="dropdown-empty">
                        No models selected for {activeBrowsingProvider?.name ?? 'provider'}.
                      </div>
                      {onOpenSettings && (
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
                      )}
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
                          aria-label="Search prompter models"
                        />
                      )}
                      <div className="dropdown-items">
                        {filteredModels.length === 0 ? (
                          <div className="dropdown-empty">No matching models</div>
                        ) : (
                          filteredModels.map((modelId) => {
                            const isSelected =
                              effective.isUsingCustomConfig &&
                              effective.providerId === activeBrowsingProvider.id &&
                              effective.model === modelId;
                            return (
                              <button
                                key={modelId}
                                type="button"
                                role="option"
                                aria-selected={isSelected}
                                className={`dropdown-item${isSelected ? ' selected' : ''}`}
                                onClick={() => {
                                  onChangeConfig({
                                    providerId: activeBrowsingProvider.id,
                                    model: modelId,
                                    reasoning: effective.reasoning,
                                  });
                                  setOpenMenu(null);
                                }}
                              >
                                <span className="dropdown-label" title={modelId}>
                                  {modelId}
                                </span>
                                {isSelected && <Check size={13} aria-hidden="true" />}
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

            <div className="dropdown prompter-dropdown-reasoning">
              <button
                type="button"
                className={`prompter-pill-trigger${openMenu === 'reasoning' ? ' open' : ''}${
                  effective.isUsingCustomConfig ? ' custom' : ''
                }`}
                onMouseDown={(e) => e.preventDefault()}
                onClick={() =>
                  setOpenMenu((prev) => (prev === 'reasoning' ? null : 'reasoning'))
                }
                disabled={!effective.hasValidModel}
                aria-expanded={openMenu === 'reasoning'}
                aria-haspopup="listbox"
                title={`Prompter reasoning: ${reasoningLabel}`}
              >
                <BrainCircuit size={11} aria-hidden="true" />
                <span className="prompter-pill-label">{reasoningLabel}</span>
                <ChevronDown size={11} aria-hidden="true" />
              </button>

              {openMenu === 'reasoning' && (
                <div
                  className="dropdown-menu prompter-dropdown-menu prompter-dropdown-menu-right"
                  role="listbox"
                  aria-label="Prompter reasoning level"
                >
                  <div className="dropdown-items">
                    {PROMPTER_REASONING_OPTIONS.map((option) => {
                      const isSelected = option.value === effective.reasoning;
                      return (
                        <button
                          key={option.value}
                          type="button"
                          role="option"
                          aria-selected={isSelected}
                          className={`dropdown-item${isSelected ? ' selected' : ''}`}
                          onClick={() => {
                            if (effective.providerId) {
                              onChangeConfig({
                                providerId: effective.providerId,
                                model: effective.model,
                                reasoning: option.value,
                              });
                            }
                            setOpenMenu(null);
                          }}
                        >
                          <span>{option.label}</span>
                          {isSelected && <Check size={13} aria-hidden="true" />}
                        </button>
                      );
                    })}
                  </div>
                </div>
              )}
            </div>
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
              const attached = msg.images ?? [];
              return (
                <div key={msg.id} className="prompter-msg-user">
                  {msg.content && (
                    <div className="prompter-msg-user-text">{msg.content}</div>
                  )}
                  {attached.length > 0 && (
                    <div className="prompter-msg-attachments">
                      {attached.map((img, idx) => (
                        <span
                          key={`${img.filename}-${idx}`}
                          className="prompter-msg-attachment-chip"
                          title={img.filename}
                        >
                          <Paperclip size={10} aria-hidden="true" />
                          <span>{img.filename || 'attachment'}</span>
                        </span>
                      ))}
                    </div>
                  )}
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

            const isLiveThinking =
              Boolean(msg.isStreaming) && !hasLead && !hasFinal && !hasTrailing;
            const isEditingCard =
              hasFinal && editingPrompt !== null && activeEditingMsgId === msg.id;
            const editingText = isEditingCard ? editingPrompt : '';
            const finalPromptText = parsed.finalPrompt ?? '';

            return (
              <div key={msg.id} className="prompter-msg-assistant">
                {hasThinking && (
                  <PrompterThoughtsBlock
                    thinking={msg.thinking ?? ''}
                    isLiveThinking={isLiveThinking}
                  />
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

                    <div className="prompter-final-footer">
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
