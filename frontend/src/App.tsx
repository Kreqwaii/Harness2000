import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { GitFork, ImagePlus, Loader2, PanelLeft, PanelRight, X } from 'lucide-react';
import { Composer, type ComposerHandle } from './components/Composer';
import { ImageLightbox } from './components/ImageLightbox';
import { MessageList } from './components/MessageList';
import { RightPanel } from './components/RightPanel';
import { SettingsModal } from './components/SettingsModal';
import { Sidebar } from './components/Sidebar';
import { TerminalBar } from './components/TerminalBar';
import { harnessActions, useHarnessStore } from './state/store';
import type {
  AgentMessage,
  ChatSummary,
  Compaction,
  ComposerImage,
  ComposerSegment,
  LightboxImage,
  Message,
  QueuedSteerMessage,
  ReasoningLevel,
  RightPanelTab,
} from './types';
import {
  dataTransferHasFiles,
  extractImageFilesFromDataTransfer,
  readImageFilesToComposerImages,
} from './utils/images';
import {
  createQuoteId,
  extractBtwCommandSegments,
  extractCompactCommandSegments,
  hasSendableDraftContent,
} from './utils/segments';

const EMPTY_MESSAGES: Message[] = [];
const EMPTY_COMPACTIONS: Compaction[] = [];
const EMPTY_QUEUED_STEERS: QueuedSteerMessage[] = [];
const EMPTY_SUBAGENTS: ChatSummary[] = [];
const EMPTY_TABS: RightPanelTab[] = [];
const EMPTY_AGENT_MESSAGES: AgentMessage[] = [];
const EMPTY_COMPOSER_IMAGES: ComposerImage[] = [];
const EMPTY_COMPOSER_SEGMENTS: ComposerSegment[] = [];

interface LightboxState {
  images: LightboxImage[];
  index: number;
}

interface PendingDraftConfig {
  providerId: string | null;
  model: string;
  reasoning: ReasoningLevel;
}

export function App() {
  const state = useHarnessStore();
  const [sidebarCollapsed, setSidebarCollapsed] = useState(false);
  const [focusTrigger, setFocusTrigger] = useState(0);
  const [isDraggingFiles, setIsDraggingFiles] = useState(false);
  const [lightbox, setLightbox] = useState<LightboxState | null>(null);
  const [pendingConfig, setPendingConfig] = useState<PendingDraftConfig>({
    providerId: null,
    model: '',
    reasoning: 'off',
  });

  const landingSendInFlightRef = useRef(false);
  const dragDepthRef = useRef(0);

  useEffect(() => {
    void harnessActions.init();
  }, []);

  const activeChat = useMemo(
    () => state.chats.find((c) => c.id === state.activeChatId) ?? null,
    [state.chats, state.activeChatId],
  );

  const activeSubagents = state.activeChatId
    ? (state.subagentsByRoot[state.activeChatId] ?? EMPTY_SUBAGENTS)
    : EMPTY_SUBAGENTS;

  const activeSideChats = state.activeChatId
    ? (state.sideChatsByRoot[state.activeChatId] ?? EMPTY_SUBAGENTS)
    : EMPTY_SUBAGENTS;

  const activeRightTabs = state.activeChatId
    ? (state.rightPanelTabsByRoot[state.activeChatId] ?? EMPTY_TABS)
    : EMPTY_TABS;

  const activeRightTabId = state.activeChatId
    ? (state.activeRightTabIdByRoot[state.activeChatId] ?? null)
    : null;

  const activeAgentMessages = state.activeChatId
    ? (state.agentMessagesByRoot[state.activeChatId] ?? EMPTY_AGENT_MESSAGES)
    : EMPTY_AGENT_MESSAGES;

  const activeRightChatId =
    activeRightTabId && activeRightTabId !== 'graph' ? activeRightTabId : null;

  const subagentMessages = activeRightChatId
    ? (state.messagesByChat[activeRightChatId] ?? EMPTY_MESSAGES)
    : EMPTY_MESSAGES;

  const subagentCompactions = activeRightChatId
    ? (state.compactionsByChat[activeRightChatId] ?? EMPTY_COMPACTIONS)
    : EMPTY_COMPACTIONS;

  const subagentContextTokens = activeRightChatId
    ? (state.contextTokensByChat[activeRightChatId] ?? 0)
    : 0;

  const subagentQueuedMessages = activeRightChatId
    ? (state.queuedSteersByChat[activeRightChatId] ?? EMPTY_QUEUED_STEERS)
    : EMPTY_QUEUED_STEERS;

  const subagentLiveStream = activeRightChatId
    ? (state.liveStreamsByChat[activeRightChatId] ?? null)
    : null;

  const subagentDraft = activeRightChatId
    ? (state.composerDraftByChat[activeRightChatId] ?? EMPTY_COMPOSER_SEGMENTS)
    : EMPTY_COMPOSER_SEGMENTS;

  const subagentDraftImages = activeRightChatId
    ? (state.composerImagesByChat[activeRightChatId] ?? EMPTY_COMPOSER_IMAGES)
    : EMPTY_COMPOSER_IMAGES;

  const runningSubagentsCount = useMemo(
    () =>
      activeSubagents.filter(
        (s) => Boolean(state.liveStreamsByChat[s.id]) || s.status === 'generating',
      ).length,
    [activeSubagents, state.liveStreamsByChat],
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
  const compactions = state.activeChatId
    ? (state.compactionsByChat[state.activeChatId] ?? EMPTY_COMPACTIONS)
    : EMPTY_COMPACTIONS;
  const activeContextTokens = state.activeChatId
    ? (state.contextTokensByChat[state.activeChatId] ?? activeChat?.context_tokens ?? 0)
    : 0;
  const queuedMessages = state.activeChatId
    ? (state.queuedSteersByChat[state.activeChatId] ?? EMPTY_QUEUED_STEERS)
    : EMPTY_QUEUED_STEERS;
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
    for (const [rootId, subs] of Object.entries(state.subagentsByRoot)) {
      if (subs.some((s) => Boolean(state.liveStreamsByChat[s.id]) || s.status === 'generating')) {
        ids.add(rootId);
      }
    }
    for (const [rootId, sides] of Object.entries(state.sideChatsByRoot)) {
      if (sides.some((s) => Boolean(state.liveStreamsByChat[s.id]) || s.status === 'generating')) {
        ids.add(rootId);
      }
    }
    return Array.from(ids).sort().join('\0');
  }, [state.liveStreamsByChat, state.chats, state.subagentsByRoot, state.sideChatsByRoot]);

  const liveChatIds = useMemo(
    () => (liveChatIdsKey ? new Set(liveChatIdsKey.split('\0')) : new Set<string>()),
    [liveChatIdsKey],
  );

  const activeTerminals = useMemo(() => {
    if (!state.activeChatId) return state.terminals;
    const validIds = new Set<string>([state.activeChatId]);
    for (const s of activeSubagents) {
      validIds.add(s.id);
    }
    for (const sc of activeSideChats) {
      validIds.add(sc.id);
    }
    return state.terminals.filter((t) => validIds.has(t.chat_id));
  }, [state.terminals, state.activeChatId, activeSubagents, activeSideChats]);

  const draftKey = state.activeChatId ?? '';
  const draft = state.composerDraftByChat[draftKey] ?? EMPTY_COMPOSER_SEGMENTS;
  const draftImages = state.composerImagesByChat[draftKey] ?? EMPTY_COMPOSER_IMAGES;
  const draftKeyRef = useRef(draftKey);
  const composerRef = useRef<ComposerHandle | null>(null);
  useEffect(() => {
    draftKeyRef.current = draftKey;
  }, [draftKey]);

  const handleQuoteText = useCallback((text: string) => {
    composerRef.current?.insertQuote(text);
  }, []);

  const handleAskBtwSelection = useCallback(
    (text: string) => {
      const initialDraft: ComposerSegment[] = [
        { type: 'quote', id: createQuoteId(), text },
        { type: 'text', text: ' ' },
      ];
      void harnessActions.createAndOpenSideChat({
        sourceChatId: state.activeChatId,
        initialDraft,
        config: {
          provider_id: selectedProviderId,
          model: selectedModel,
          reasoning: selectedReasoning,
          project_id: state.activeProjectId,
        },
      });
    },
    [
      state.activeChatId,
      state.activeProjectId,
      selectedProviderId,
      selectedModel,
      selectedReasoning,
    ],
  );

  const handleOpenMainAgentByHandle = useCallback(
    (handle: string) => {
      const clean = handle.replace(/^@/, '').trim().toLowerCase();
      const matchedSide = activeSideChats.find(
        (s) => (s.agent_name?.trim().toLowerCase() ?? '') === clean,
      );
      if (matchedSide) {
        void harnessActions.openRightPanelChatTab(matchedSide.id, 'side_chat');
        return;
      }
      const matched = activeSubagents.find(
        (s) =>
          (s.agent_name?.trim().toLowerCase() ?? s.title.replace(/^@/, '').trim().toLowerCase()) ===
          clean,
      );
      if (matched) {
        void harnessActions.openSubagentSideChat(matched.id);
      }
    },
    [activeSideChats, activeSubagents],
  );

  const handleAddFiles = useCallback((files: File[], totalDroppedCount?: number) => {
    if (files.length === 0) {
      if ((totalDroppedCount ?? 0) > 0) {
        harnessActions.setError('Only image files can be attached');
      }
      return;
    }

    const targetDraftKey = draftKeyRef.current;
    void readImageFilesToComposerImages(files)
      .then((converted) => {
        harnessActions.addComposerImages(targetDraftKey, converted);
      })
      .catch((err: unknown) => {
        harnessActions.setError(
          err instanceof Error ? err.message : 'Failed to read attached image',
        );
      });
  }, []);

  useEffect(() => {
    const handleWindowPaste = (event: ClipboardEvent) => {
      if (event.defaultPrevented || state.settingsOpen || lightbox !== null) {
        return;
      }
      const target = event.target;
      if (
        target instanceof HTMLElement &&
        (target.tagName === 'TEXTAREA' ||
          target.tagName === 'INPUT' ||
          target.isContentEditable)
      ) {
        return;
      }

      const { imageFiles } = extractImageFilesFromDataTransfer(event.clipboardData);
      if (imageFiles.length === 0) return;

      event.preventDefault();
      handleAddFiles(imageFiles);
      setFocusTrigger((n) => n + 1);
    };

    window.addEventListener('paste', handleWindowPaste);
    return () => window.removeEventListener('paste', handleWindowPaste);
  }, [state.settingsOpen, lightbox, handleAddFiles]);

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

  const handleSend = useCallback(
    (overrideSegments?: ComposerSegment[]) => {
      const contentSegments = Array.isArray(overrideSegments) ? overrideSegments : draft;
      const imagesToSend = draftImages;
    if (!hasSendableDraftContent(contentSegments) && imagesToSend.length === 0) return;

    const btw = extractBtwCommandSegments(contentSegments);
    if (btw.matched) {
      harnessActions.setComposerDraft(draftKey, EMPTY_COMPOSER_SEGMENTS);
      harnessActions.setComposerImages(draftKey, []);
      void harnessActions
        .createAndOpenSideChat({
          sourceChatId: state.activeChatId,
          sendSegments: btw.remaining,
          sendImages: imagesToSend,
          config: {
            provider_id: selectedProviderId,
            model: selectedModel,
            reasoning: selectedReasoning,
            project_id: state.activeProjectId,
          },
        })
        .then((created) => {
          if (!created) {
            harnessActions.restoreComposerDraftIfEmpty(
              draftKey,
              contentSegments,
              imagesToSend,
            );
          }
        });
      return;
    }

    if (extractCompactCommandSegments(contentSegments).matched) {
      if (!state.activeChatId) {
        harnessActions.setError('Cannot compact an empty chat. Start a conversation first.');
        return;
      }
      void harnessActions.sendMessage(state.activeChatId, contentSegments, imagesToSend);
      return;
    }

    if (state.activeChatId) {
      void harnessActions.sendMessage(state.activeChatId, contentSegments, imagesToSend);
      return;
    }

    if (landingSendInFlightRef.current) return;
    landingSendInFlightRef.current = true;
    harnessActions.setComposerDraft('', EMPTY_COMPOSER_SEGMENTS);
    harnessActions.setComposerImages('', []);

    void (async () => {
      try {
        const created = await harnessActions.createNewChat({
          provider_id: selectedProviderId,
          model: selectedModel,
          reasoning: selectedReasoning,
          project_id: state.activeProjectId,
        });
        if (!created) {
          harnessActions.restoreComposerDraftIfEmpty('', contentSegments, imagesToSend);
          return;
        }
        await harnessActions.sendMessage(created.id, contentSegments, imagesToSend);
      } finally {
        landingSendInFlightRef.current = false;
      }
    })();
  }, [
    draft,
    draftImages,
    draftKey,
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
    (segments: ComposerSegment[]) => {
      harnessActions.setComposerDraft(draftKey, segments);
    },
    [draftKey],
  );

  const handleRemoveImage = useCallback(
    (imageId: string) => {
      harnessActions.removeComposerImage(draftKey, imageId);
    },
    [draftKey],
  );

  const handlePreviewComposerImage = useCallback(
    (index: number) => {
      if (draftImages.length === 0) return;
      setLightbox({
        images: draftImages.map((img) => ({
          src: img.previewUrl,
          alt: img.filename,
        })),
        index,
      });
    },
    [draftImages],
  );

  const handlePreviewHistoryImages = useCallback(
    (images: LightboxImage[], index: number) => {
      if (images.length === 0) return;
      setLightbox({ images, index });
    },
    [],
  );

  const handleCloseLightbox = useCallback(() => {
    setLightbox(null);
  }, []);

  const handleMainDragEnter = useCallback((event: React.DragEvent<HTMLElement>) => {
    if (!dataTransferHasFiles(event.dataTransfer)) return;
    event.preventDefault();
    dragDepthRef.current += 1;
    setIsDraggingFiles(true);
  }, []);

  const handleMainDragOver = useCallback(
    (event: React.DragEvent<HTMLElement>) => {
      if (!dataTransferHasFiles(event.dataTransfer)) return;
      event.preventDefault();
      event.dataTransfer.dropEffect = 'copy';
      if (!isDraggingFiles) {
        setIsDraggingFiles(true);
      }
    },
    [isDraggingFiles],
  );

  const handleMainDragLeave = useCallback((event: React.DragEvent<HTMLElement>) => {
    if (!dataTransferHasFiles(event.dataTransfer)) return;
    event.preventDefault();
    dragDepthRef.current = Math.max(0, dragDepthRef.current - 1);
    if (dragDepthRef.current === 0) {
      setIsDraggingFiles(false);
    }
  }, []);

  const handleMainDrop = useCallback(
    (event: React.DragEvent<HTMLElement>) => {
      if (!dataTransferHasFiles(event.dataTransfer)) return;
      event.preventDefault();
      dragDepthRef.current = 0;
      setIsDraggingFiles(false);
      const { imageFiles, totalFileCount } = extractImageFilesFromDataTransfer(
        event.dataTransfer,
      );
      handleAddFiles(imageFiles, totalFileCount);
      setFocusTrigger((n) => n + 1);
    },
    [handleAddFiles],
  );

  return (
    <div
      className="app-shell"
      onDragOver={(event) => {
        if (dataTransferHasFiles(event.dataTransfer)) {
          event.preventDefault();
        }
      }}
      onDrop={(event) => {
        if (dataTransferHasFiles(event.dataTransfer)) {
          event.preventDefault();
          dragDepthRef.current = 0;
          setIsDraggingFiles(false);
        }
      }}
    >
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
        onPickProjectFolder={handlePickProjectFolder}
        onDeleteProject={handleDeleteProject}
        onRenameChat={handleRenameChat}
        onDeleteChat={handleDeleteChat}
        onOpenSettings={handleOpenSettings}
      />

      <main
        className="main-area"
        onDragEnter={handleMainDragEnter}
        onDragOver={handleMainDragOver}
        onDragLeave={handleMainDragLeave}
        onDrop={handleMainDrop}
      >
        {isDraggingFiles && (
          <div className="drop-overlay" aria-hidden="true">
            <div className="drop-overlay-card">
              <ImagePlus size={24} aria-hidden="true" />
              <span>Drop images to attach</span>
            </div>
          </div>
        )}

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

        {!state.rightPanelOpen && (
          <div className="floating-right-controls">
            {activeSubagents.length > 0 && (
              <button
                type="button"
                className={`floating-subagents-pill${runningSubagentsCount > 0 ? ' busy' : ''}`}
                onClick={() => harnessActions.openSubagentsGraph()}
                title="Open Subagent Graph"
              >
                {runningSubagentsCount > 0 ? (
                  <Loader2 size={13} className="spin" />
                ) : (
                  <GitFork size={13} />
                )}
                <span className="tabular-nums">
                  {runningSubagentsCount > 0
                    ? `${runningSubagentsCount}/${activeSubagents.length}`
                    : activeSubagents.length}
                </span>
              </button>
            )}
            <button
              type="button"
              className="floating-right-toggle"
              onClick={() => harnessActions.toggleRightPanel()}
              title="Open side panel"
              aria-label="Open side panel"
            >
              <PanelRight size={16} aria-hidden="true" />
            </button>
          </div>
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
          compactions={compactions}
          queuedMessages={queuedMessages}
          liveStream={liveStream}
          isGenerating={Boolean(liveStream) || activeChat?.status === 'generating'}
          disableRewind={runningSubagentsCount > 0}
          loading={state.loadingMessages}
          onCopy={handleCopy}
          onRewind={handleRewind}
          onQuoteText={handleQuoteText}
          onAskBtw={handleAskBtwSelection}
          onPreviewImages={handlePreviewHistoryImages}
          onOpenAgentByHandle={handleOpenMainAgentByHandle}
          hasProviders={state.providers.length > 0}
          onOpenSettings={handleOpenSettings}
        />

        <TerminalBar
          terminals={activeTerminals}
          onKillOrDismiss={handleKillTerminal}
          onSendStdin={handleSendStdin}
        />

        <Composer
          ref={composerRef}
          draftKey={draftKey}
          draft={draft}
          images={draftImages}
          isDraggingFiles={isDraggingFiles}
          onDraftChange={handleDraftChange}
          onAddImages={handleAddFiles}
          onRemoveImage={handleRemoveImage}
          onPreviewImage={handlePreviewComposerImage}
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
          contextTokens={activeContextTokens}
        />
      </main>

      <RightPanel
        open={state.rightPanelOpen}
        expanded={state.rightPanelExpanded}
        rootChat={activeChat}
        sideChats={activeSideChats}
        subagents={activeSubagents}
        agentMessages={activeAgentMessages}
        tabs={activeRightTabs}
        activeTabId={activeRightTabId}
        focusSeq={state.sideChatFocusSeq}
        activeTabMessages={subagentMessages}
        activeTabCompactions={subagentCompactions}
        activeTabContextTokens={subagentContextTokens}
        activeTabQueuedMessages={subagentQueuedMessages}
        activeTabLiveStream={subagentLiveStream}
        loadingSubagentMessages={state.loadingSubagentMessages}
        liveStreamsByChat={state.liveStreamsByChat}
        providers={state.providers}
        draft={subagentDraft}
        draftImages={subagentDraftImages}
        onClosePanel={() => harnessActions.setRightPanelOpen(false)}
        onToggleExpand={() => harnessActions.toggleRightPanelExpanded()}
        onOpenLauncher={() => harnessActions.openRightPanelLauncher()}
        onSelectTab={(tabId) => harnessActions.selectRightPanelTab(tabId)}
        onCloseTab={(tabId) => harnessActions.closeRightPanelTab(tabId)}
        onCreateSideChat={async (sendSegs, sendImgs) => {
          const created = await harnessActions.createAndOpenSideChat({
            sourceChatId: state.activeChatId,
            sendSegments: sendSegs,
            sendImages: sendImgs,
            config: {
              provider_id: selectedProviderId,
              model: selectedModel,
              reasoning: selectedReasoning,
              project_id: state.activeProjectId,
            },
          });
          return created !== null;
        }}
        onOpenSideChat={(sideId) =>
          void harnessActions.openRightPanelChatTab(sideId, 'side_chat')
        }
        onOpenSubagentGraph={() => harnessActions.openSubagentsGraph()}
        onOpenSubagent={(subId) => void harnessActions.openSubagentSideChat(subId)}
        onAskBtw={handleAskBtwSelection}
        onFocusMainChat={() => setFocusTrigger((n) => n + 1)}
        onDraftChange={(cid, segs) => harnessActions.setComposerDraft(cid, segs)}
        onAddDraftImages={(cid, imgs) => harnessActions.addComposerImages(cid, imgs)}
        onRemoveDraftImage={(cid, imgId) => harnessActions.removeComposerImage(cid, imgId)}
        onRestoreDraftIfEmpty={(cid, segs, imgs) =>
          harnessActions.restoreComposerDraftIfEmpty(cid, segs, imgs)
        }
        onSendMessage={(cid, segs, imgs) => void harnessActions.sendMessage(cid, segs, imgs)}
        onStopChat={(cid) => void harnessActions.stopGeneration(cid)}
        onRewindChat={(cid, seq) => harnessActions.rewindToMessage(cid, seq)}
        onDeleteItem={(cid) => void harnessActions.deleteChat(cid)}
        onUpdateChatConfig={(cid, patch) =>
          void harnessActions.updateChatConfig(cid, patch)
        }
        onCopy={handleCopy}
        onPreviewImages={handlePreviewHistoryImages}
        onOpenSettings={handleOpenSettings}
        onError={(msg) => harnessActions.setError(msg)}
      />

      {state.settingsOpen && (
        <SettingsModal
          providers={state.providers}
          onClose={handleCloseSettings}
          onProvidersChanged={handleProvidersChanged}
        />
      )}

      {lightbox && (
        <ImageLightbox
          key={`${lightbox.index}:${lightbox.images.length}`}
          images={lightbox.images}
          initialIndex={lightbox.index}
          onClose={handleCloseLightbox}
        />
      )}
    </div>
  );
}

export default App;
