import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { PanelLeft, Settings, X } from 'lucide-react';
import { Composer } from './components/Composer';
import { MessageList } from './components/MessageList';
import { SettingsModal } from './components/SettingsModal';
import { Sidebar } from './components/Sidebar';
import { harnessActions, useHarnessStore } from './state/store';
import type { ReasoningLevel } from './types';

interface PendingDraftConfig {
  providerId: string | null;
  model: string;
  reasoning: ReasoningLevel;
}

export function App() {
  const state = useHarnessStore();
  const [sidebarCollapsed, setSidebarCollapsed] = useState(false);
  const [editingTitleChatId, setEditingTitleChatId] = useState<string | null>(null);
  const [titleInput, setTitleInput] = useState('');
  const [focusTrigger, setFocusTrigger] = useState(0);
  const [pendingConfig, setPendingConfig] = useState<PendingDraftConfig>({
    providerId: null,
    model: '',
    reasoning: 'off',
  });

  const titleInputRef = useRef<HTMLInputElement | null>(null);
  const landingSendInFlightRef = useRef(false);

  useEffect(() => {
    void harnessActions.init();
  }, []);

  const activeChat = useMemo(
    () => state.chats.find((c) => c.id === state.activeChatId) ?? null,
    [state.chats, state.activeChatId],
  );

  const editingTitle = activeChat !== null && editingTitleChatId === activeChat.id;

  useEffect(() => {
    if (editingTitle) {
      titleInputRef.current?.focus();
      titleInputRef.current?.select();
    }
  }, [editingTitle]);

  const effectivePendingProvider = useMemo(() => {
    if (state.providers.length === 0) return null;
    if (pendingConfig.providerId) {
      const matched = state.providers.find((p) => p.id === pendingConfig.providerId);
      if (matched) return matched;
    }
    return state.providers[0];
  }, [state.providers, pendingConfig.providerId]);

  const effectivePendingModel = useMemo(() => {
    if (!effectivePendingProvider) return '';
    if (
      pendingConfig.model &&
      effectivePendingProvider.selected_models.includes(pendingConfig.model)
    ) {
      return pendingConfig.model;
    }
    return effectivePendingProvider.selected_models[0] ?? '';
  }, [effectivePendingProvider, pendingConfig.model]);

  const selectedProviderId = activeChat
    ? activeChat.provider_id
    : (effectivePendingProvider?.id ?? null);

  const selectedProvider = useMemo(
    () => state.providers.find((p) => p.id === selectedProviderId) ?? null,
    [state.providers, selectedProviderId],
  );

  const selectedModel = activeChat ? activeChat.model : effectivePendingModel;
  const selectedReasoning: ReasoningLevel = activeChat
    ? activeChat.reasoning
    : pendingConfig.reasoning;

  const messages = state.activeChatId ? (state.messagesByChat[state.activeChatId] ?? []) : [];
  const liveStream = state.activeChatId
    ? (state.liveStreamsByChat[state.activeChatId] ?? null)
    : null;
  const isGenerating = Boolean(liveStream) || activeChat?.status === 'generating';

  const liveChatIds = useMemo(() => {
    const ids = new Set<string>(Object.keys(state.liveStreamsByChat));
    for (const chat of state.chats) {
      if (chat.status === 'generating') {
        ids.add(chat.id);
      }
    }
    return ids;
  }, [state.liveStreamsByChat, state.chats]);

  const draftKey = state.activeChatId ?? '';
  const draft = state.composerDraftByChat[draftKey] ?? '';

  const handleCopy = useCallback((text: string) => {
    if (!navigator.clipboard) return;
    void navigator.clipboard.writeText(text).catch(() => {
      // Ignore clipboard write permission errors in non-secure contexts
    });
  }, []);

  const handleNewChat = useCallback(() => {
    void harnessActions
      .createNewChat({
        provider_id: selectedProviderId,
        model: selectedModel,
        reasoning: selectedReasoning,
      })
      .then((created) => {
        if (created) {
          setFocusTrigger((n) => n + 1);
        }
      });
  }, [selectedProviderId, selectedModel, selectedReasoning]);

  const handleRewind = useCallback(
    (seq: number) => {
      if (!state.activeChatId) return;
      void harnessActions.rewindToMessage(state.activeChatId, seq).then((ok) => {
        if (ok) {
          setFocusTrigger((n) => n + 1);
        }
      });
    },
    [state.activeChatId],
  );

  const handleSelectProvider = useCallback(
    (providerId: string) => {
      const targetProvider = state.providers.find((p) => p.id === providerId) ?? null;
      const nextModel = targetProvider?.selected_models[0] ?? '';

      if (activeChat) {
        const keepCurrentModel =
          targetProvider?.selected_models.includes(activeChat.model) ?? false;
        void harnessActions.updateChatConfig(activeChat.id, {
          provider_id: providerId,
          model: keepCurrentModel ? activeChat.model : nextModel,
        });
      } else {
        setPendingConfig((prev) => ({
          ...prev,
          providerId,
          model: nextModel,
        }));
      }
    },
    [activeChat, state.providers],
  );

  const handleSelectModel = useCallback(
    (model: string) => {
      if (activeChat) {
        void harnessActions.updateChatConfig(activeChat.id, { model });
      } else {
        setPendingConfig((prev) => ({ ...prev, model }));
      }
    },
    [activeChat],
  );

  const handleSelectReasoning = useCallback(
    (reasoning: ReasoningLevel) => {
      if (activeChat) {
        void harnessActions.updateChatConfig(activeChat.id, { reasoning });
      } else {
        setPendingConfig((prev) => ({ ...prev, reasoning }));
      }
    },
    [activeChat],
  );

  const handleSend = useCallback(() => {
    const content = draft;
    if (!content.trim()) return;

    if (state.activeChatId) {
      void harnessActions.sendMessage(state.activeChatId, content);
      return;
    }

    if (landingSendInFlightRef.current) return;
    landingSendInFlightRef.current = true;
    harnessActions.setComposerDraft('', '');

    void (async () => {
      try {
        const created = await harnessActions.createNewChat({
          provider_id: selectedProviderId,
          model: selectedModel,
          reasoning: selectedReasoning,
        });
        if (!created) {
          harnessActions.setComposerDraft('', content);
          return;
        }
        await harnessActions.sendMessage(created.id, content);
      } finally {
        landingSendInFlightRef.current = false;
      }
    })();
  }, [draft, state.activeChatId, selectedProviderId, selectedModel, selectedReasoning]);

  const handleStop = useCallback(() => {
    if (!state.activeChatId) return;
    void harnessActions.stopGeneration(state.activeChatId);
  }, [state.activeChatId]);

  const startTitleRename = () => {
    if (!activeChat) return;
    setTitleInput(activeChat.title.trim() || 'New Chat');
    setEditingTitleChatId(activeChat.id);
  };

  const commitTitleRename = () => {
    if (!activeChat) {
      setEditingTitleChatId(null);
      return;
    }
    const nextTitle = titleInput.trim();
    setEditingTitleChatId(null);
    if (nextTitle && nextTitle !== activeChat.title) {
      void harnessActions.updateChatConfig(activeChat.id, { title: nextTitle });
    }
  };

  const displayTitle = activeChat ? activeChat.title.trim() || 'New Chat' : 'New Chat';
  const modelPillText =
    selectedProvider && selectedModel
      ? `${selectedProvider.name} · ${selectedModel}`
      : selectedProvider
        ? `${selectedProvider.name} · No model`
        : 'No provider';

  return (
    <div className="app-shell">
      <Sidebar
        chats={state.chats}
        activeChatId={state.activeChatId}
        liveChatIds={liveChatIds}
        collapsed={sidebarCollapsed}
        onNewChat={handleNewChat}
        onSelectChat={(id) => {
          void harnessActions.selectChat(id);
        }}
        onDeleteChat={(id) => {
          void harnessActions.deleteChat(id);
        }}
        onOpenSettings={() => harnessActions.setSettingsOpen(true)}
      />

      <main className="main-area">
        <header className="topbar">
          <div className="topbar-left">
            <button
              type="button"
              className="icon-btn"
              onClick={() => setSidebarCollapsed((c) => !c)}
              title={sidebarCollapsed ? 'Show sidebar' : 'Hide sidebar'}
              aria-label={sidebarCollapsed ? 'Show sidebar' : 'Hide sidebar'}
            >
              <PanelLeft size={17} aria-hidden="true" />
            </button>

            <span className="topbar-brand">HARNESS2000</span>
            <span
              className={
                isGenerating
                  ? 'topbar-status topbar-status-live'
                  : 'topbar-status topbar-status-idle'
              }
            >
              {isGenerating ? 'LIVE' : 'IDLE'}
            </span>

            {editingTitle && activeChat ? (
              <input
                ref={titleInputRef}
                type="text"
                className="topbar-title-input"
                value={titleInput}
                onChange={(e) => setTitleInput(e.target.value)}
                onBlur={commitTitleRename}
                onKeyDown={(e) => {
                  if (e.key === 'Enter') {
                    e.preventDefault();
                    commitTitleRename();
                  } else if (e.key === 'Escape') {
                    setEditingTitleChatId(null);
                  }
                }}
                aria-label="Chat title"
              />
            ) : (
              <span
                className="topbar-title"
                onClick={activeChat ? startTitleRename : undefined}
                onDoubleClick={activeChat ? startTitleRename : undefined}
                title={activeChat ? 'Click to rename chat' : displayTitle}
              >
                {displayTitle}
              </span>
            )}
          </div>

          <div className="topbar-right">
            <span className="topbar-model-pill" title={modelPillText}>
              {modelPillText}
            </span>
            <button
              type="button"
              className="icon-btn"
              onClick={() => harnessActions.setSettingsOpen(true)}
              title="Settings"
              aria-label="Open settings"
            >
              <Settings size={16} aria-hidden="true" />
            </button>
          </div>
        </header>

        {state.error !== null && (
          <div className="error-banner" role="alert">
            <span className="error-banner-text">{state.error}</span>
            <button
              type="button"
              className="error-banner-close"
              onClick={() => harnessActions.clearError()}
              aria-label="Dismiss error"
              title="Dismiss"
            >
              <X size={15} aria-hidden="true" />
            </button>
          </div>
        )}

        <MessageList
          chatId={state.activeChatId}
          messages={messages}
          liveStream={liveStream}
          isGenerating={isGenerating}
          loading={state.loadingMessages}
          onCopy={handleCopy}
          onRewind={handleRewind}
          hasProviders={state.providers.length > 0}
          onOpenSettings={() => harnessActions.setSettingsOpen(true)}
        />

        <Composer
          draft={draft}
          onDraftChange={(text) => harnessActions.setComposerDraft(draftKey, text)}
          onSend={handleSend}
          onStop={handleStop}
          isGenerating={isGenerating}
          providers={state.providers}
          selectedProviderId={selectedProviderId}
          selectedModel={selectedModel}
          selectedReasoning={selectedReasoning}
          onSelectProvider={handleSelectProvider}
          onSelectModel={handleSelectModel}
          onSelectReasoning={handleSelectReasoning}
          onOpenSettings={() => harnessActions.setSettingsOpen(true)}
          focusTrigger={focusTrigger}
        />
      </main>

      {state.settingsOpen && (
        <SettingsModal
          providers={state.providers}
          onClose={() => harnessActions.setSettingsOpen(false)}
          onProvidersChanged={() => harnessActions.refreshProviders()}
        />
      )}
    </div>
  );
}

export default App;
