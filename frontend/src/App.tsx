import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { PanelLeft, X } from 'lucide-react';
import { Composer } from './components/Composer';
import { MessageList } from './components/MessageList';
import { SettingsModal } from './components/SettingsModal';
import { Sidebar } from './components/Sidebar';
import { TerminalBar } from './components/TerminalBar';
import { harnessActions, useHarnessStore } from './state/store';
import type { Message, ReasoningLevel } from './types';

const EMPTY_MESSAGES: Message[] = [];

interface PendingDraftConfig {
  providerId: string | null;
  model: string;
  reasoning: ReasoningLevel;
}

export function App() {
  const state = useHarnessStore();
  const [sidebarCollapsed, setSidebarCollapsed] = useState(false);
  const [focusTrigger, setFocusTrigger] = useState(0);
  const [pendingConfig, setPendingConfig] = useState<PendingDraftConfig>({
    providerId: null,
    model: '',
    reasoning: 'off',
  });

  const landingSendInFlightRef = useRef(false);

  useEffect(() => {
    void harnessActions.init();
  }, []);

  const activeChat = useMemo(
    () => state.chats.find((c) => c.id === state.activeChatId) ?? null,
    [state.chats, state.activeChatId],
  );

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

  const selectedModel = activeChat ? activeChat.model : effectivePendingModel;
  const selectedReasoning: ReasoningLevel = activeChat
    ? activeChat.reasoning
    : pendingConfig.reasoning;

  const messages = state.activeChatId
    ? (state.messagesByChat[state.activeChatId] ?? EMPTY_MESSAGES)
    : EMPTY_MESSAGES;
  const liveStream = state.activeChatId
    ? (state.liveStreamsByChat[state.activeChatId] ?? null)
    : null;
  const isGenerating = Boolean(liveStream) || activeChat?.status === 'generating';

  const liveChatIdsKey = useMemo(() => {
    const ids = new Set<string>(Object.keys(state.liveStreamsByChat));
    for (const chat of state.chats) {
      if (chat.status === 'generating') {
        ids.add(chat.id);
      }
    }
    return Array.from(ids).sort().join('\0');
  }, [state.liveStreamsByChat, state.chats]);

  const liveChatIds = useMemo(
    () => (liveChatIdsKey ? new Set(liveChatIdsKey.split('\0')) : new Set<string>()),
    [liveChatIdsKey],
  );

  const draftKey = state.activeChatId ?? '';
  const draft = state.composerDraftByChat[draftKey] ?? '';

  const handleCopy = useCallback((text: string) => {
    if (!navigator.clipboard) return;
    void navigator.clipboard.writeText(text).catch(() => {
      // Ignore clipboard write permission errors in non-secure contexts
    });
  }, []);

  const handleNewChat = useCallback(
    (projectId?: string | null) => {
      const targetProjectId =
        projectId !== undefined ? projectId : state.activeProjectId;
      void harnessActions
        .createNewChat({
          provider_id: selectedProviderId,
          model: selectedModel,
          reasoning: selectedReasoning,
          project_id: targetProjectId,
        })
        .then((created) => {
          if (created) {
            setFocusTrigger((n) => n + 1);
          }
        });
    },
    [selectedProviderId, selectedModel, selectedReasoning, state.activeProjectId],
  );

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
          project_id: state.activeProjectId,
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
  }, [
    draft,
    state.activeChatId,
    state.activeProjectId,
    selectedProviderId,
    selectedModel,
    selectedReasoning,
  ]);

  const handleStop = useCallback(() => {
    if (!state.activeChatId) return;
    void harnessActions.stopGeneration(state.activeChatId);
  }, [state.activeChatId]);

  const handleToggleSidebar = useCallback(() => {
    setSidebarCollapsed((c) => !c);
  }, []);

  const handleShowSidebar = useCallback(() => {
    setSidebarCollapsed(false);
  }, []);

  const handleSelectChat = useCallback((id: string) => {
    void harnessActions.selectChat(id);
  }, []);

  const handleRenameChat = useCallback((id: string, title: string) => {
    void harnessActions.updateChatConfig(id, { title });
  }, []);

  const handleDeleteChat = useCallback((id: string) => {
    void harnessActions.deleteChat(id);
  }, []);

  const handleSelectProject = useCallback((id: string | null) => {
    harnessActions.selectProject(id);
  }, []);

  const handleCreateProject = useCallback(async (path: string) => {
    await harnessActions.createProject(path);
  }, []);

  const handlePickProjectFolder = useCallback(async () => {
    await harnessActions.pickAndCreateProject();
  }, []);

  const handleDeleteProject = useCallback((id: string) => {
    void harnessActions.deleteProject(id);
  }, []);

  const handleKillTerminal = useCallback((id: string) => {
    void harnessActions.killOrDismissTerminal(id);
  }, []);

  const handleSendStdin = useCallback((id: string, input: string) => {
    void harnessActions.sendTerminalStdin(id, input);
  }, []);

  const handleOpenSettings = useCallback(() => {
    harnessActions.setSettingsOpen(true);
  }, []);

  const handleCloseSettings = useCallback(() => {
    harnessActions.setSettingsOpen(false);
  }, []);

  const handleProvidersChanged = useCallback(() => {
    void harnessActions.refreshProviders();
  }, []);

  const handleDismissError = useCallback(() => {
    harnessActions.clearError();
  }, []);

  const handleDraftChange = useCallback(
    (text: string) => {
      harnessActions.setComposerDraft(draftKey, text);
    },
    [draftKey],
  );

  return (
    <div className="app-shell">
      <Sidebar
        projects={state.projects}
        activeProjectId={state.activeProjectId}
        chats={state.chats}
        activeChatId={state.activeChatId}
        liveChatIds={liveChatIds}
        collapsed={sidebarCollapsed}
        onToggleCollapse={handleToggleSidebar}
        onNewChat={handleNewChat}
        onSelectChat={handleSelectChat}
        onSelectProject={handleSelectProject}
        onCreateProject={handleCreateProject}
        onPickProjectFolder={handlePickProjectFolder}
        onDeleteProject={handleDeleteProject}
        onRenameChat={handleRenameChat}
        onDeleteChat={handleDeleteChat}
        onOpenSettings={handleOpenSettings}
      />

      <main className="main-area">
        {sidebarCollapsed && (
          <button
            type="button"
            className="floating-sidebar-toggle"
            onClick={handleShowSidebar}
            title="Show sidebar"
            aria-label="Show sidebar"
          >
            <PanelLeft size={16} aria-hidden="true" />
          </button>
        )}

        {state.error !== null && (
          <div className="error-banner" role="alert">
            <span className="error-banner-text">{state.error}</span>
            <button
              type="button"
              className="error-banner-close"
              onClick={handleDismissError}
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
          onOpenSettings={handleOpenSettings}
        />

        <TerminalBar
          terminals={state.terminals}
          onKillOrDismiss={handleKillTerminal}
          onSendStdin={handleSendStdin}
        />

        <Composer
          draft={draft}
          onDraftChange={handleDraftChange}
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
          onOpenSettings={handleOpenSettings}
          focusTrigger={focusTrigger}
        />
      </main>

      {state.settingsOpen && (
        <SettingsModal
          providers={state.providers}
          onClose={handleCloseSettings}
          onProvidersChanged={handleProvidersChanged}
        />
      )}
    </div>
  );
}

export default App;
