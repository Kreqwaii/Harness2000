import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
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
  activeChatId: string | null;
  liveChatIds: Set<string>;
  unreadCompletedChatIds: Record<string, true>;
  collapsed: boolean;
  onToggleCollapse: () => void;
  onOpenSearch: () => void;
  onNewChat: (projectId?: string | null) => void;
  onSelectChat: (id: string) => void;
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
const STANDALONE_CHAT_GROUP_KEY = '__standalone__';
const EXPANDED_PROJECTS_STORAGE_KEY = 'harness2000.expandedProjects';

function readPersistedExpandedProjects(): Record<string, boolean> {
  const result: Record<string, boolean> = {};
  try {
    if (typeof window === 'undefined') return result;
    const raw = window.localStorage.getItem(EXPANDED_PROJECTS_STORAGE_KEY);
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

function persistExpandedProjects(expanded: Record<string, boolean>): void {
  try {
    if (typeof window === 'undefined') return;
    window.localStorage.setItem(EXPANDED_PROJECTS_STORAGE_KEY, JSON.stringify(expanded));
  } catch {
    // Ignore storage errors
  }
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
  isActive: boolean;
  isGenerating: boolean;
  isQueued: boolean;
  isUnread: boolean;
  isEditing: boolean;
  collapsed: boolean;
  nowMs: number;
  editingTitle: string;
  editInputRef: React.RefObject<HTMLInputElement | null>;
  onSelectChat: (id: string) => void;
  onStartRename: (chat: ChatSummary) => void;
  onEditingTitleChange: (title: string) => void;
  onCommitRename: (chat: ChatSummary) => void;
  onCancelRename: () => void;
  onPrepareDeleteDuringEdit: () => void;
  onTogglePinChat: (id: string, pinned: boolean) => void;
  onDeleteChat: (id: string) => void;
}

const ChatItemRow = memo(function ChatItemRow({
  chat,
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
  onStartRename,
  onEditingTitleChange,
  onCommitRename,
  onCancelRename,
  onPrepareDeleteDuringEdit,
  onTogglePinChat,
  onDeleteChat,
}: ChatItemRowProps) {
  const displayTitle = chat.title.trim() || 'New Chat';
  const relativeAge = formatRelativeAge(chat.updated_at || chat.created_at, nowMs);
  const isPinned = Boolean(chat.pinned_at);

  return (
    <div
      role="listitem"
      className={`chat-item${isActive ? ' active' : ''}`}
      tabIndex={collapsed ? -1 : 0}
      aria-current={isActive ? 'page' : undefined}
      onClick={() => {
        if (!isEditing) {
          onSelectChat(chat.id);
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
          onSelectChat(chat.id);
        }
      }}
    >
      {isEditing ? (
        <input
          ref={editInputRef}
          type="text"
          className="chat-item-rename-input"
          value={editingTitle}
          aria-label="Rename chat"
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
              size={14}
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
            title={isPinned ? 'Unpin chat' : 'Pin chat'}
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
            title="Delete chat"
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
              onDeleteChat(chat.id);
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
  activeChatId,
  liveChatIds,
  unreadCompletedChatIds,
  collapsed,
  onToggleCollapse,
  onOpenSearch,
  onNewChat,
  onSelectChat,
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
  const [pickingProject, setPickingProject] = useState(false);
  const [pendingDelete, setPendingDelete] = useState<{
    kind: 'project' | 'chat';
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

  const startRename = (chat: ChatSummary) => {
    cancelEditRef.current = false;
    setEditingChatId(chat.id);
    setEditingTitle(chat.title.trim() || 'New Chat');
  };

  const commitRename = (chat: ChatSummary) => {
    if (cancelEditRef.current) {
      cancelEditRef.current = false;
      setEditingChatId(null);
      return;
    }

    const nextTitle = editingTitle.trim();
    const currentTitle = chat.title.trim() || 'New Chat';
    setEditingChatId(null);

    if (nextTitle && nextTitle !== currentTitle) {
      onRenameChat(chat.id, nextTitle);
    }
  };

  const cancelRename = () => {
    cancelEditRef.current = true;
    setEditingChatId(null);
  };

  const handlePrepareDeleteDuringEdit = () => {
    cancelEditRef.current = true;
  };

  const handleDeleteChatRow = (id: string) => {
    setEditingChatId(null);
    const target = chats.find((c) => c.id === id);
    const name = target?.title.trim() || 'New Chat';
    setPendingDelete({ kind: 'chat', id, name });
  };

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

  const handleSelectChat = useCallback(
    (id: string) => {
      onSelectChat(id);
      onSelectChatAfterMobile?.();
    },
    [onSelectChat, onSelectChatAfterMobile],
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

  const renderChatRow = (chat: ChatSummary) => {
    const isGenerating = liveChatIds.has(chat.id) || chat.status === 'generating';
    const isQueued = isGenerating && Boolean(agentActivityByChat[chat.id]?.queued);
    const isUnread =
      !isGenerating && chat.id !== activeChatId && Boolean(unreadCompletedChatIds[chat.id]);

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
        onSelectChat={handleSelectChat}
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
        title={pendingDelete?.kind === 'project' ? 'Remove project' : 'Delete chat'}
        targetName={pendingDelete?.name}
        description={
          pendingDelete?.kind === 'project'
            ? 'Chats inside stay intact and move to standalone chats.'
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
            onDeleteChat(item.id);
          }
        }}
      />
    </>
  );
});

export default Sidebar;
