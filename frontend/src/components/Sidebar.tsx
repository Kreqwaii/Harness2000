import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  ChevronDown,
  ChevronRight,
  CornerDownRight,
  Folder,
  FolderOpen,
  FolderPlus,
  Loader2,
  PanelLeftClose,
  Pin,
  PinOff,
  Plus,
  Search,
  Settings,
  Trash2,
} from 'lucide-react';
import type { ChatSummary, Project } from '../types';
import { api } from '../api/client';
import { useStoreSelector } from '../state/store';
import { ConfirmModal } from './ConfirmModal';

export interface SidebarProps {
  projects: Project[];
  activeProjectId: string | null;
  chats: ChatSummary[];
  sideChatsByRoot: Record<string, ChatSummary[]>;
  activeChatId: string | null;
  activeSideChatId: string | null;
  liveChatIds: Set<string>;
  unreadCompletedChatIds: Record<string, true>;
  collapsed: boolean;
  onToggleCollapse: () => void;
  onOpenSearch: () => void;
  onNewChat: (projectId?: string | null) => void;
  onSelectChat: (id: string) => void;
  onSelectSideChat: (rootChatId: string, sideChatId: string) => void;
  onSelectProject: (id: string | null) => void;
  onPickProjectFolder: () => Promise<void> | void;
  onDeleteProject: (id: string) => void;
  onRenameChat: (id: string, title: string) => void;
  onTogglePinChat: (id: string, pinned: boolean) => void;
  onDeleteChat: (id: string) => void;
  onOpenSettings: () => void;
  isRemote?: boolean;
  onSelectChatAfterMobile?: () => void;
}

const AGE_REFRESH_INTERVAL_MS = 30_000;
const VISIBLE_CHAT_LIMIT = 7;
const VISIBLE_SIDE_CHAT_LIMIT = 3;
const STANDALONE_CHAT_GROUP_KEY = '__standalone__';
const EXPANDED_PROJECTS_STORAGE_KEY = 'harness2000.expandedProjects';
const COLLAPSED_SIDE_CHATS_STORAGE_KEY = 'harness2000.collapsedSideChatBranches';

function readPersistedBooleanMap(storageKey: string): Record<string, boolean> {
  const result: Record<string, boolean> = {};
  try {
    if (typeof window === 'undefined') return result;
    const raw = window.localStorage.getItem(storageKey);
    if (!raw) return result;
    const parsed: unknown = JSON.parse(raw);
    if (typeof parsed !== 'object' || parsed === null || Array.isArray(parsed)) {
      return result;
    }
    for (const [id, value] of Object.entries(parsed)) {
      if (id && typeof value === 'boolean') {
        result[id] = value;
      }
    }
  } catch {
    // Ignore malformed or unavailable storage
  }
  return result;
}

function persistBooleanMap(storageKey: string, map: Record<string, boolean>): void {
  try {
    if (typeof window === 'undefined') return;
    window.localStorage.setItem(storageKey, JSON.stringify(map));
  } catch {
    // Ignore storage errors
  }
}

function readPersistedExpandedProjects(): Record<string, boolean> {
  return readPersistedBooleanMap(EXPANDED_PROJECTS_STORAGE_KEY);
}

function persistExpandedProjects(expanded: Record<string, boolean>): void {
  persistBooleanMap(EXPANDED_PROJECTS_STORAGE_KEY, expanded);
}

function readPersistedCollapsedSideBranches(): Record<string, boolean> {
  return readPersistedBooleanMap(COLLAPSED_SIDE_CHATS_STORAGE_KEY);
}

function persistCollapsedSideBranches(collapsedMap: Record<string, boolean>): void {
  persistBooleanMap(COLLAPSED_SIDE_CHATS_STORAGE_KEY, collapsedMap);
}

function getChatDisplayTitle(chat: ChatSummary): string {
  return chat.title.trim() || (chat.is_side_chat ? 'Side Chat' : 'New Chat');
}

function formatRelativeAge(isoTimestamp: string, nowMs: number): string {
  const parsedMs = Date.parse(isoTimestamp);
  if (Number.isNaN(parsedMs)) {
    return '';
  }

  const diffSeconds = Math.max(0, Math.floor((nowMs - parsedMs) / 1000));
  if (diffSeconds < 60) {
    return 'now';
  }

  const diffMinutes = Math.floor(diffSeconds / 60);
  if (diffMinutes < 60) {
    return `${diffMinutes}m`;
  }

  const diffHours = Math.floor(diffMinutes / 60);
  if (diffHours < 24) {
    return `${diffHours}h`;
  }

  const diffDays = Math.floor(diffHours / 24);
  return `${diffDays}d`;
}

function compareIsoDesc(a: string, b: string): number {
  const aMs = Date.parse(a);
  const bMs = Date.parse(b);
  if (!Number.isNaN(aMs) && !Number.isNaN(bMs) && aMs !== bMs) {
    return bMs - aMs;
  }
  if (b === a) return 0;
  return b > a ? 1 : -1;
}

function sortChatsByPinAndRecency(list: ChatSummary[]): ChatSummary[] {
  if (list.length <= 1) return list;
  return [...list].sort((a, b) => {
    const aPinned = Boolean(a.pinned_at);
    const bPinned = Boolean(b.pinned_at);
    if (aPinned !== bPinned) {
      return aPinned ? -1 : 1;
    }
    if (aPinned && bPinned) {
      const pinDiff = compareIsoDesc(a.pinned_at!, b.pinned_at!);
      if (pinDiff !== 0) return pinDiff;
    }
    const updatedDiff = compareIsoDesc(
      a.updated_at || a.created_at,
      b.updated_at || b.created_at,
    );
    if (updatedDiff !== 0) return updatedDiff;
    return compareIsoDesc(a.created_at, b.created_at);
  });
}

interface ChatItemRowProps {
  chat: ChatSummary;
  isSideChat?: boolean;
  inBranchContainer?: boolean;
  sideChatCount?: number;
  isSideBranchExpanded?: boolean;
  hasHiddenSideUnread?: boolean;
  hasHiddenSideGenerating?: boolean;
  isActive: boolean;
  isGenerating: boolean;
  isQueued: boolean;
  isUnread: boolean;
  isEditing: boolean;
  collapsed: boolean;
  nowMs: number;
  editingTitle: string;
  editInputRef: React.RefObject<HTMLInputElement | null>;
  onSelectChat: (chat: ChatSummary) => void;
  onToggleSideBranch?: (rootChatId: string) => void;
  onStartRename: (chat: ChatSummary) => void;
  onEditingTitleChange: (title: string) => void;
  onCommitRename: (chat: ChatSummary) => void;
  onCancelRename: () => void;
  onPrepareDeleteDuringEdit: () => void;
  onTogglePinChat: (id: string, pinned: boolean) => void;
  onDeleteChat: (chat: ChatSummary) => void;
}

const ChatItemRow = memo(function ChatItemRow({
  chat,
  isSideChat = false,
  inBranchContainer = false,
  sideChatCount = 0,
  isSideBranchExpanded = true,
  hasHiddenSideUnread = false,
  hasHiddenSideGenerating = false,
  isActive,
  isGenerating,
  isQueued,
  isUnread,
  isEditing,
  collapsed,
  nowMs,
  editingTitle,
  editInputRef,
  onSelectChat,
  onToggleSideBranch,
  onStartRename,
  onEditingTitleChange,
  onCommitRename,
  onCancelRename,
  onPrepareDeleteDuringEdit,
  onTogglePinChat,
  onDeleteChat,
}: ChatItemRowProps) {
  const displayTitle = getChatDisplayTitle(chat);
  const relativeAge = formatRelativeAge(chat.updated_at || chat.created_at, nowMs);
  const isPinned = Boolean(chat.pinned_at);
  const hasSideToggle = !isSideChat && sideChatCount > 0 && Boolean(onToggleSideBranch);

  return (
    <div
      role={inBranchContainer ? 'button' : 'listitem'}
      className={`chat-item${isSideChat ? ' chat-item-side' : ''}${hasSideToggle ? ' has-side-toggle' : ''}${isActive ? ' active' : ''}`}
      tabIndex={collapsed ? -1 : 0}
      aria-current={isActive ? 'page' : undefined}
      onClick={() => {
        if (!isEditing) {
          onSelectChat(chat);
        }
      }}
      onDoubleClick={(e) => {
        e.stopPropagation();
        onStartRename(chat);
      }}
      onKeyDown={(e) => {
        if (isEditing) return;
        if (e.key === 'Enter' || e.key === ' ') {
          e.preventDefault();
          onSelectChat(chat);
        }
      }}
    >
      {hasSideToggle && (
        <button
          type="button"
          className={`chat-branch-toggle${!isSideBranchExpanded && hasHiddenSideUnread ? ' has-unread' : ''}${!isSideBranchExpanded && hasHiddenSideGenerating ? ' has-generating' : ''}`}
          title={
            isSideBranchExpanded
              ? 'Collapse /btw chats'
              : `Expand /btw chats (${sideChatCount})`
          }
          aria-label={
            isSideBranchExpanded
              ? `Collapse /btw chats for ${displayTitle}`
              : `Expand ${sideChatCount} /btw chats for ${displayTitle}`
          }
          aria-expanded={isSideBranchExpanded}
          tabIndex={collapsed ? -1 : undefined}
          onClick={(e) => {
            e.stopPropagation();
            if (e.detail > 0) {
              e.currentTarget.blur();
            }
            onToggleSideBranch?.(chat.id);
          }}
          onDoubleClick={(e) => e.stopPropagation()}
        >
          {isSideBranchExpanded ? (
            <ChevronDown size={13} strokeWidth={2.5} aria-hidden="true" />
          ) : (
            <ChevronRight size={13} strokeWidth={2.5} aria-hidden="true" />
          )}
        </button>
      )}

      {isSideChat && (
        <CornerDownRight
          size={11}
          strokeWidth={2.35}
          className="chat-side-icon"
          aria-hidden="true"
        />
      )}

      {isEditing ? (
        <input
          ref={editInputRef}
          type="text"
          className="chat-item-rename-input"
          value={editingTitle}
          aria-label={isSideChat ? 'Rename /btw chat' : 'Rename chat'}
          onChange={(e) => onEditingTitleChange(e.target.value)}
          onClick={(e) => e.stopPropagation()}
          onDoubleClick={(e) => e.stopPropagation()}
          onBlur={() => onCommitRename(chat)}
          onKeyDown={(e) => {
            e.stopPropagation();
            if (e.key === 'Enter') {
              e.preventDefault();
              onCommitRename(chat);
            } else if (e.key === 'Escape') {
              e.preventDefault();
              onCancelRename();
            }
          }}
        />
      ) : (
        <span className="chat-item-title" title={displayTitle}>
          {displayTitle}
        </span>
      )}

      <div className="chat-item-meta">
        {isGenerating ? (
          <>
            {isQueued && (
              <span className="activity-tag queued" title="Queued for execution">
                Queued
              </span>
            )}
            <Loader2
              size={isSideChat ? 13 : 14}
              className="chat-item-spinner animate-spin"
              aria-label="Generating"
            />
          </>
        ) : isUnread ? (
          <span
            className="chat-item-unread-dot"
            aria-label="Completed unread"
            title="Completed"
          />
        ) : (
          <span className="chat-item-age">{relativeAge}</span>
        )}

        <div className="chat-item-actions">
          <button
            type="button"
            className={`chat-pin-btn${isPinned ? ' pinned' : ''}`}
            title={
              isPinned
                ? isSideChat
                  ? 'Unpin /btw chat'
                  : 'Unpin chat'
                : isSideChat
                  ? 'Pin /btw chat'
                  : 'Pin chat'
            }
            aria-label={isPinned ? `Unpin ${displayTitle}` : `Pin ${displayTitle}`}
            aria-pressed={isPinned}
            tabIndex={collapsed ? -1 : undefined}
            onDoubleClick={(e) => e.stopPropagation()}
            onClick={(e) => {
              e.stopPropagation();
              if (e.detail > 0) {
                e.currentTarget.blur();
              }
              onTogglePinChat(chat.id, !isPinned);
            }}
          >
            {isPinned ? (
              <PinOff size={13} aria-hidden="true" />
            ) : (
              <Pin size={13} aria-hidden="true" />
            )}
          </button>

          <button
            type="button"
            className="chat-delete-btn"
            title={isSideChat ? 'Delete /btw chat' : 'Delete chat'}
            aria-label={`Delete ${displayTitle}`}
            tabIndex={collapsed ? -1 : undefined}
            onMouseDown={() => {
              if (isEditing) {
                onPrepareDeleteDuringEdit();
              }
            }}
            onDoubleClick={(e) => e.stopPropagation()}
            onClick={(e) => {
              e.stopPropagation();
              onDeleteChat(chat);
            }}
          >
            <Trash2 size={14} aria-hidden="true" />
          </button>
        </div>
      </div>
    </div>
  );
});

export const Sidebar = memo(function Sidebar({
  projects,
  activeProjectId,
  chats,
  sideChatsByRoot,
  activeChatId,
  activeSideChatId,
  liveChatIds,
  unreadCompletedChatIds,
  collapsed,
  onToggleCollapse,
  onOpenSearch,
  onNewChat,
  onSelectChat,
  onSelectSideChat,
  onSelectProject,
  onPickProjectFolder,
  onDeleteProject,
  onRenameChat,
  onTogglePinChat,
  onDeleteChat,
  onOpenSettings,
  isRemote = false,
  onSelectChatAfterMobile,
}: SidebarProps) {
  const [nowMs, setNowMs] = useState(() => Date.now());
  const [editingChatId, setEditingChatId] = useState<string | null>(null);
  const [editingTitle, setEditingTitle] = useState('');
  const [expandedProjects, setExpandedProjects] = useState<Record<string, boolean>>(
    readPersistedExpandedProjects,
  );
  const [expandedChatLists, setExpandedChatLists] = useState<Record<string, boolean>>({});
  const [collapsedSideBranches, setCollapsedSideBranches] = useState<Record<string, boolean>>(
    readPersistedCollapsedSideBranches,
  );
  const [expandedSideChatLists, setExpandedSideChatLists] = useState<Record<string, boolean>>({});
  const [pickingProject, setPickingProject] = useState(false);
  const [pendingDelete, setPendingDelete] = useState<{
    kind: 'project' | 'chat' | 'side_chat';
    id: string;
    name: string;
  } | null>(null);

  const editInputRef = useRef<HTMLInputElement | null>(null);
  const cancelEditRef = useRef(false);
  const knownProjectIdsRef = useRef<Set<string> | null>(null);

  useEffect(() => {
    const timer = window.setInterval(() => {
      setNowMs(Date.now());
    }, AGE_REFRESH_INTERVAL_MS);

    return () => {
      window.clearInterval(timer);
    };
  }, []);

  useEffect(() => {
    if (!editingChatId || collapsed) return;
    editInputRef.current?.focus();
    editInputRef.current?.select();
  }, [editingChatId, collapsed]);

  useEffect(() => {
    if (knownProjectIdsRef.current === null) {
      if (projects.length === 0) {
        return;
      }
      knownProjectIdsRef.current = new Set(projects.map((p) => p.id));
      return;
    }

    const addedIds: string[] = [];
    for (const p of projects) {
      if (!knownProjectIdsRef.current.has(p.id)) {
        addedIds.push(p.id);
      }
      knownProjectIdsRef.current.add(p.id);
    }

    if (addedIds.length > 0) {
      setExpandedProjects((prev) => {
        let changed = false;
        const next = { ...prev };
        for (const id of addedIds) {
          if (!(id in next)) {
            next[id] = true;
            changed = true;
          }
        }
        if (!changed) return prev;
        persistExpandedProjects(next);
        return next;
      });
    }
  }, [projects]);

  const { chatsByProject, standaloneChats } = useMemo(() => {
    const grouped = new Map<string, ChatSummary[]>();
    const standalone: ChatSummary[] = [];

    for (const chat of chats) {
      if (chat.project_id) {
        const bucket = grouped.get(chat.project_id);
        if (bucket) {
          bucket.push(chat);
        } else {
          grouped.set(chat.project_id, [chat]);
        }
      } else {
        standalone.push(chat);
      }
    }

    for (const [projectId, bucket] of grouped) {
      grouped.set(projectId, sortChatsByPinAndRecency(bucket));
    }

    return {
      chatsByProject: grouped,
      standaloneChats: sortChatsByPinAndRecency(standalone),
    };
  }, [chats]);

  const sortedSideChatsByRoot = useMemo(() => {
    const map = new Map<string, ChatSummary[]>();
    for (const [rootId, list] of Object.entries(sideChatsByRoot)) {
      if (list.length > 0) {
        map.set(rootId, sortChatsByPinAndRecency(list));
      }
    }
    return map;
  }, [sideChatsByRoot]);

  const startRename = useCallback((chat: ChatSummary) => {
    cancelEditRef.current = false;
    setEditingChatId(chat.id);
    setEditingTitle(getChatDisplayTitle(chat));
  }, []);

  const commitRename = useCallback(
    (chat: ChatSummary) => {
      if (cancelEditRef.current) {
        cancelEditRef.current = false;
        setEditingChatId(null);
        return;
      }

      const nextTitle = editingTitle.trim();
      const currentTitle = getChatDisplayTitle(chat);
      setEditingChatId(null);

      if (nextTitle && nextTitle !== currentTitle) {
        onRenameChat(chat.id, nextTitle);
      }
    },
    [editingTitle, onRenameChat],
  );

  const cancelRename = useCallback(() => {
    cancelEditRef.current = true;
    setEditingChatId(null);
  }, []);

  const handlePrepareDeleteDuringEdit = useCallback(() => {
    cancelEditRef.current = true;
  }, []);

  const handleDeleteChatRow = useCallback((target: ChatSummary) => {
    setEditingChatId(null);
    const name = getChatDisplayTitle(target);
    setPendingDelete({
      kind: target.is_side_chat ? 'side_chat' : 'chat',
      id: target.id,
      name,
    });
  }, []);

  const handleAddProjectClick = () => {
    if (pickingProject) return;
    setPickingProject(true);
    void Promise.resolve(onPickProjectFolder())
      .catch(() => {
        // Error state is handled by the caller
      })
      .finally(() => {
        setPickingProject(false);
      });
  };

  const handleToggleProject = (project: Project, hasChats: boolean) => {
    const currentExpanded =
      expandedProjects[project.id] ?? (project.id === activeProjectId || hasChats);
    const nextExpanded = !currentExpanded;
    setExpandedProjects((prev) => {
      const prevExpanded = prev[project.id] ?? (project.id === activeProjectId || hasChats);
      const next = { ...prev, [project.id]: !prevExpanded };
      persistExpandedProjects(next);
      return next;
    });
    if (!nextExpanded) {
      setExpandedChatLists((prev) => {
        if (!prev[project.id]) return prev;
        const next = { ...prev };
        delete next[project.id];
        return next;
      });
    }
    onSelectProject(project.id);
  };

  const handleToggleShowAllChats = useCallback((groupKey: string) => {
    setExpandedChatLists((prev) => ({
      ...prev,
      [groupKey]: !prev[groupKey],
    }));
  }, []);

  const handleToggleSideBranch = useCallback((rootChatId: string) => {
    setCollapsedSideBranches((prev) => {
      const nextCollapsed = !prev[rootChatId];
      const next = { ...prev };
      if (nextCollapsed) {
        next[rootChatId] = true;
      } else {
        delete next[rootChatId];
      }
      persistCollapsedSideBranches(next);
      return next;
    });
    setExpandedSideChatLists((prev) => {
      if (!prev[rootChatId]) return prev;
      const next = { ...prev };
      delete next[rootChatId];
      return next;
    });
  }, []);

  const handleToggleShowAllSideChats = useCallback((rootChatId: string) => {
    setExpandedSideChatLists((prev) => ({
      ...prev,
      [rootChatId]: !prev[rootChatId],
    }));
  }, []);

  const handleSelectChatRow = useCallback(
    (target: ChatSummary) => {
      if (target.is_side_chat && target.root_chat_id) {
        onSelectSideChat(target.root_chat_id, target.id);
      } else {
        onSelectChat(target.id);
      }
      onSelectChatAfterMobile?.();
    },
    [onSelectChat, onSelectSideChat, onSelectChatAfterMobile],
  );

  const handleNewChat = useCallback(
    (projectId?: string | null) => {
      onNewChat(projectId);
      onSelectChatAfterMobile?.();
    },
    [onNewChat, onSelectChatAfterMobile],
  );

  const agentActivityByChat = useStoreSelector((s) => s.agentActivityByChat);

  const renderChatGroupItems = (groupChats: ChatSummary[], groupKey: string) => {
    const hiddenCount = groupChats.length - VISIBLE_CHAT_LIMIT;
    const hasHidden = hiddenCount > 0;
    const isShowingAll = hasHidden && Boolean(expandedChatLists[groupKey]);
    const visibleChats =
      hasHidden && !isShowingAll ? groupChats.slice(0, VISIBLE_CHAT_LIMIT) : groupChats;

    return (
      <>
        {visibleChats.map(renderChatRow)}
        {hasHidden && (
          <button
            type="button"
            className="chat-list-toggle-btn"
            onClick={() => handleToggleShowAllChats(groupKey)}
            aria-expanded={isShowingAll}
            tabIndex={collapsed ? -1 : undefined}
          >
            {isShowingAll ? 'Show less' : `See all (${hiddenCount})`}
          </button>
        )}
      </>
    );
  };

  const renderSideChatRow = (sideChat: ChatSummary) => {
    const isGenerating = liveChatIds.has(sideChat.id) || sideChat.status === 'generating';
    const isQueued = isGenerating && Boolean(agentActivityByChat[sideChat.id]?.queued);
    const isUnread =
      !isGenerating &&
      sideChat.id !== activeSideChatId &&
      Boolean(unreadCompletedChatIds[sideChat.id]);

    return (
      <ChatItemRow
        key={sideChat.id}
        chat={sideChat}
        isSideChat
        isActive={sideChat.id === activeSideChatId}
        isGenerating={isGenerating}
        isQueued={isQueued}
        isUnread={isUnread}
        isEditing={!collapsed && editingChatId === sideChat.id}
        collapsed={collapsed}
        nowMs={nowMs}
        editingTitle={editingTitle}
        editInputRef={editInputRef}
        onSelectChat={handleSelectChatRow}
        onStartRename={startRename}
        onEditingTitleChange={setEditingTitle}
        onCommitRename={commitRename}
        onCancelRename={cancelRename}
        onPrepareDeleteDuringEdit={handlePrepareDeleteDuringEdit}
        onTogglePinChat={onTogglePinChat}
        onDeleteChat={handleDeleteChatRow}
      />
    );
  };

  const renderChatRow = (chat: ChatSummary) => {
    const isGenerating = liveChatIds.has(chat.id) || chat.status === 'generating';
    const isQueued = isGenerating && Boolean(agentActivityByChat[chat.id]?.queued);
    const isUnread =
      !isGenerating && chat.id !== activeChatId && Boolean(unreadCompletedChatIds[chat.id]);
    const sideChats = sortedSideChatsByRoot.get(chat.id);
    const hasSideChats = Boolean(sideChats && sideChats.length > 0);

    if (!hasSideChats || !sideChats) {
      return (
        <ChatItemRow
          key={chat.id}
          chat={chat}
          isActive={chat.id === activeChatId}
          isGenerating={isGenerating}
          isQueued={isQueued}
          isUnread={isUnread}
          isEditing={!collapsed && editingChatId === chat.id}
          collapsed={collapsed}
          nowMs={nowMs}
          editingTitle={editingTitle}
          editInputRef={editInputRef}
          onSelectChat={handleSelectChatRow}
          onStartRename={startRename}
          onEditingTitleChange={setEditingTitle}
          onCommitRename={commitRename}
          onCancelRename={cancelRename}
          onPrepareDeleteDuringEdit={handlePrepareDeleteDuringEdit}
          onTogglePinChat={onTogglePinChat}
          onDeleteChat={handleDeleteChatRow}
        />
      );
    }

    const isBranchExpanded = !collapsedSideBranches[chat.id];
    let hasHiddenSideUnread = false;
    let hasHiddenSideGenerating = false;
    if (!isBranchExpanded) {
      for (const sc of sideChats) {
        const scGen = liveChatIds.has(sc.id) || sc.status === 'generating';
        if (scGen) {
          hasHiddenSideGenerating = true;
        } else if (sc.id !== activeSideChatId && Boolean(unreadCompletedChatIds[sc.id])) {
          hasHiddenSideUnread = true;
        }
      }
    }

    const hiddenSideCount = sideChats.length - VISIBLE_SIDE_CHAT_LIMIT;
    const hasHiddenSides = hiddenSideCount > 0;
    const isShowingAllSides = hasHiddenSides && Boolean(expandedSideChatLists[chat.id]);
    const visibleSideChats =
      hasHiddenSides && !isShowingAllSides
        ? sideChats.slice(0, VISIBLE_SIDE_CHAT_LIMIT)
        : sideChats;

    return (
      <div
        key={chat.id}
        className={`chat-branch${isBranchExpanded ? ' expanded' : ''}`}
        role="listitem"
      >
        <ChatItemRow
          chat={chat}
          inBranchContainer
          sideChatCount={sideChats.length}
          isSideBranchExpanded={isBranchExpanded}
          hasHiddenSideUnread={hasHiddenSideUnread}
          hasHiddenSideGenerating={hasHiddenSideGenerating}
          isActive={chat.id === activeChatId}
          isGenerating={isGenerating}
          isQueued={isQueued}
          isUnread={isUnread}
          isEditing={!collapsed && editingChatId === chat.id}
          collapsed={collapsed}
          nowMs={nowMs}
          editingTitle={editingTitle}
          editInputRef={editInputRef}
          onSelectChat={handleSelectChatRow}
          onToggleSideBranch={handleToggleSideBranch}
          onStartRename={startRename}
          onEditingTitleChange={setEditingTitle}
          onCommitRename={commitRename}
          onCancelRename={cancelRename}
          onPrepareDeleteDuringEdit={handlePrepareDeleteDuringEdit}
          onTogglePinChat={onTogglePinChat}
          onDeleteChat={handleDeleteChatRow}
        />

        {isBranchExpanded && (
          <div className="chat-side-list" role="list" aria-label="/btw side chats">
            {visibleSideChats.map(renderSideChatRow)}
            {hasHiddenSides && (
              <button
                type="button"
                className="chat-list-toggle-btn chat-side-toggle-btn"
                onClick={() => handleToggleShowAllSideChats(chat.id)}
                aria-expanded={isShowingAllSides}
                tabIndex={collapsed ? -1 : undefined}
              >
                {isShowingAllSides ? 'Show less' : `See all (${hiddenSideCount})`}
              </button>
            )}
          </div>
        )}
      </div>
    );
  };

  return (
    <>
      {!collapsed && (
        <div
          className="sidebar-backdrop"
          onClick={onToggleCollapse}
          aria-hidden="true"
        />
      )}
      <aside
        className={`sidebar${collapsed ? ' collapsed' : ''}`}
        aria-label="Chat navigation"
        aria-hidden={collapsed}
      >
      <div className="sidebar-inner">
        <div className="sidebar-topbar">
          <button
            type="button"
            className="icon-btn sidebar-collapse-btn"
            onClick={onToggleCollapse}
            title="Hide sidebar"
            aria-label="Hide sidebar"
            tabIndex={collapsed ? -1 : undefined}
          >
            <PanelLeftClose size={16} aria-hidden="true" />
          </button>
          <button
            type="button"
            className="icon-btn sidebar-search-btn"
            onClick={onOpenSearch}
            title="Search chats (Ctrl+K)"
            aria-label="Search chats"
            tabIndex={collapsed ? -1 : undefined}
          >
            <Search size={15} aria-hidden="true" />
          </button>
        </div>

        <div className="sidebar-header">
          <button
            type="button"
            className="new-chat-btn"
            onClick={() => handleNewChat(activeProjectId)}
            tabIndex={collapsed ? -1 : undefined}
          >
            <Plus size={15} strokeWidth={1.8} aria-hidden="true" />
            <span>New Chat</span>
          </button>
        </div>

        <div className="chat-list">
          <div className="sidebar-section-header">
            <span className="sidebar-section-title">Projects</span>
            <button
              type="button"
              className="sidebar-icon-btn"
              onClick={handleAddProjectClick}
              disabled={pickingProject}
              title="Add project"
              aria-label="Add project"
              tabIndex={collapsed ? -1 : undefined}
            >
              <FolderPlus size={14} aria-hidden="true" />
            </button>
          </div>

          {projects.map((project) => {
            const projectChats = chatsByProject.get(project.id) ?? [];
            const isSelected = project.id === activeProjectId;
            const isExpanded =
              expandedProjects[project.id] ?? (isSelected || projectChats.length > 0);

            return (
              <div key={project.id} className="project-group">
                <div
                  role="button"
                  className={`project-row${isSelected ? ' selected' : ''}`}
                  tabIndex={collapsed ? -1 : 0}
                  aria-expanded={isExpanded}
                  aria-current={isSelected ? 'true' : undefined}
                  title={project.path}
                  onClick={() => handleToggleProject(project, projectChats.length > 0)}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' || e.key === ' ') {
                      e.preventDefault();
                      handleToggleProject(project, projectChats.length > 0);
                    }
                  }}
                >
                  <span className="project-row-icon" aria-hidden="true">
                    {isExpanded ? <FolderOpen size={15} /> : <Folder size={15} />}
                  </span>
                  <span className="project-row-name">{project.name}</span>

                  <div className="project-row-actions">
                    <button
                      type="button"
                      className="sidebar-icon-btn"
                      title="New chat in project"
                      aria-label={`New chat in ${project.name}`}
                      tabIndex={collapsed ? -1 : undefined}
                      onClick={(e) => {
                        e.stopPropagation();
                        setExpandedProjects((prev) => {
                          if (prev[project.id] === true) return prev;
                          const next = { ...prev, [project.id]: true };
                          persistExpandedProjects(next);
                          return next;
                        });
                        handleNewChat(project.id);
                      }}
                    >
                      <Plus size={13} aria-hidden="true" />
                    </button>
                    <button
                      type="button"
                      className="sidebar-icon-btn project-delete-btn"
                      title="Remove project"
                      aria-label={`Remove ${project.name}`}
                      tabIndex={collapsed ? -1 : undefined}
                      onClick={(e) => {
                        e.stopPropagation();
                        setPendingDelete({
                          kind: 'project',
                          id: project.id,
                          name: project.name,
                        });
                      }}
                    >
                      <Trash2 size={13} aria-hidden="true" />
                    </button>
                  </div>
                </div>

                {isExpanded && projectChats.length > 0 && (
                  <div className="project-chats" role="list">
                    {renderChatGroupItems(projectChats, project.id)}
                  </div>
                )}
              </div>
            );
          })}

          <div className="sidebar-section-header">
            <span className="sidebar-section-title">Chats</span>
            <button
              type="button"
              className="sidebar-icon-btn"
              onClick={() => handleNewChat(null)}
              title="New chat"
              aria-label="New standalone chat"
              tabIndex={collapsed ? -1 : undefined}
            >
              <Plus size={14} aria-hidden="true" />
            </button>
          </div>

          <div className="standalone-chats" role="list">
            {standaloneChats.length === 0 ? (
              <div className="chat-list-empty">No chats yet</div>
            ) : (
              renderChatGroupItems(standaloneChats, STANDALONE_CHAT_GROUP_KEY)
            )}
          </div>
        </div>

        <div className="sidebar-footer">
          <button
            type="button"
            className="settings-btn"
            onClick={onOpenSettings}
            tabIndex={collapsed ? -1 : undefined}
          >
            <Settings size={16} aria-hidden="true" />
            <span>Settings</span>
          </button>
          {!isRemote && (
            <button
              type="button"
              className="sidebar-rules-btn"
              onClick={() =>
                void api.openRulesFolder().catch((err) => {
                  console.error('Failed to open Rules folder:', err);
                })
              }
              title="Open Rules folder"
              aria-label="Open Rules folder"
              tabIndex={collapsed ? -1 : undefined}
            >
              <FolderOpen size={16} aria-hidden="true" />
            </button>
          )}
        </div>
      </div>
      </aside>
      <ConfirmModal
        open={pendingDelete !== null}
        title={
          pendingDelete?.kind === 'project'
            ? 'Remove project'
            : pendingDelete?.kind === 'side_chat'
              ? 'Delete /btw chat'
              : 'Delete chat'
        }
        targetName={pendingDelete?.name}
        description={
          pendingDelete?.kind === 'project'
            ? 'Chats inside stay intact and move to standalone chats.'
            : pendingDelete?.kind === 'side_chat'
              ? 'This /btw side chat and all its messages will be permanently deleted.'
              : 'This chat and all its messages will be permanently deleted.'
        }
        confirmLabel={pendingDelete?.kind === 'project' ? 'Remove' : 'Delete'}
        onCancel={() => setPendingDelete(null)}
        onConfirm={() => {
          if (!pendingDelete) return;
          const item = pendingDelete;
          setPendingDelete(null);
          if (item.kind === 'project') {
            setExpandedProjects((prev) => {
              if (!(item.id in prev)) return prev;
              const next = { ...prev };
              delete next[item.id];
              persistExpandedProjects(next);
              return next;
            });
            onDeleteProject(item.id);
          } else {
            if (item.kind === 'chat') {
              setCollapsedSideBranches((prev) => {
                if (!(item.id in prev)) return prev;
                const next = { ...prev };
                delete next[item.id];
                persistCollapsedSideBranches(next);
                return next;
              });
            }
            onDeleteChat(item.id);
          }
        }}
      />
    </>
  );
});

export default Sidebar;
