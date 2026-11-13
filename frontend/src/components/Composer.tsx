import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
  AlertTriangle,
  ArrowUp,
  BrainCircuit,
  Check,
  ChevronUp,
  Cpu,
  Server,
  Square,
} from 'lucide-react';
import type { Provider, ReasoningLevel } from '../types';

export interface ComposerProps {
  draft: string;
  onDraftChange: (text: string) => void;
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

type OpenMenu = 'provider' | 'model' | 'reasoning' | null;

const MAX_TEXTAREA_HEIGHT_PX = 220;
const MODEL_SEARCH_THRESHOLD = 6;

const REASONING_OPTIONS: ReadonlyArray<{ value: ReasoningLevel; label: string }> = [
  { value: 'off', label: 'Off' },
  { value: 'low', label: 'Low' },
  { value: 'medium', label: 'Medium' },
  { value: 'high', label: 'High' },
];

export function Composer({
  draft,
  onDraftChange,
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
}: ComposerProps) {
  const [openMenu, setOpenMenu] = useState<OpenMenu>(null);
  const [modelSearch, setModelSearch] = useState('');

  const textareaRef = useRef<HTMLTextAreaElement | null>(null);
  const selectorsRef = useRef<HTMLDivElement | null>(null);
  const modelSearchInputRef = useRef<HTMLInputElement | null>(null);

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

  useLayoutEffect(() => {
    const el = textareaRef.current;
    if (!el) return;
    el.style.height = 'auto';
    el.style.height = `${Math.min(el.scrollHeight, MAX_TEXTAREA_HEIGHT_PX)}px`;
  }, [draft]);

  useEffect(() => {
    if (focusTrigger === 0) return;
    const el = textareaRef.current;
    if (!el) return;
    el.focus();
    const len = el.value.length;
    el.setSelectionRange(len, len);
  }, [focusTrigger]);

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

  const canSend =
    !isGenerating &&
    draft.trim().length > 0 &&
    selectedProvider !== null &&
    selectedModel.trim().length > 0;

  const handleTextareaKeyDown = (event: React.KeyboardEvent<HTMLTextAreaElement>) => {
    if (event.key !== 'Enter' || event.shiftKey || event.nativeEvent.isComposing) {
      return;
    }
    event.preventDefault();
    if (canSend) {
      onSend();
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

  return (
    <div className="composer-wrap">
      <div className="composer-box">
        <textarea
          ref={textareaRef}
          className="composer-textarea"
          rows={1}
          value={draft}
          onChange={(e) => onDraftChange(e.target.value)}
          onKeyDown={handleTextareaKeyDown}
          placeholder={
            !hasProviders
              ? 'Configure a provider in Settings to start chatting...'
              : 'Ask anything... (Enter to send, Shift+Enter for newline)'
          }
          aria-label="Message input"
        />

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

          {isGenerating ? (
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
}
