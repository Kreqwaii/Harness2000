import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Folder,
  FolderOpen,
  FolderPlus,
  Loader2,
  PanelLeftClose,
  Plus,
  Settings,
  Trash2,
} from 'lucide-react';
import type { ChatSummary, Project } from '../types';
import { api } from '../api/client';
import { harnessActions, useStoreSelector } from '../state/store';
import { ConfirmModal } from './ConfirmModal';

export interface SidebarProps {
  projects: Project[];
  activeProjectId: string | null;
  chats: ChatSummary[];
  activeChatId: string | null;
  liveChatIds: Set<string>;
  collapsed: boolean;
  onToggleCollapse: () => void;
  onNewChat: (projectId?: string | null) => void;
  onSelectChat: (id: string) => void;
  onSelectProject: (id: string | null) => void;
  onPickProjectFolder: () => Promise<void> | void;
  onDeleteProject: (id: string) => void;
  onRenameChat: (id: string, title: string) => void;
  onDeleteChat: (id: string) => void;
  onOpenSettings: () => void;
  isRemote?: boolean;
  onSelectChatAfterMobile?: () => void;
}

const AGE_REFRESH_INTERVAL_MS = 30_000;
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

interface ChatItemRowProps {
  chat: ChatSummary;
  isActive: boolean;
  isGenerating: boolean;
  activityBadgeKind: 'queued' | 'stale' | null;
  activityBadgeLabel: string | null;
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
  onDeleteChat: (id: string) => void;
}

const ChatItemRow = memo(function ChatItemRow({
  chat,
  isActive,
  isGenerating,
  activityBadgeKind,
  activityBadgeLabel,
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
  onDeleteChat,
}: ChatItemRowProps) {
  const displayTitle = chat.title.trim() || 'New Chat';
  const relativeAge = formatRelativeAge(chat.updated_at || chat.created_at, nowMs);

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
            {activityBadgeKind && activityBadgeLabel && (
              <span className={`activity-tag ${activityBadgeKind}`}>
                {activityBadgeLabel}
              </span>
            )}
            <Loader2
              size={14}
              className="chat-item-spinner animate-spin"
              aria-label="Generating"
            />
          </>
        ) : (
          <span className="chat-item-age">{relativeAge}</span>
        )}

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
  );
});

export const Sidebar = memo(function Sidebar({
  projects,
  activeProjectId,
  chats,
  activeChatId,
  liveChatIds,
  collapsed,
  onToggleCollapse,
  onNewChat,
  onSelectChat,
  onSelectProject,
  onPickProjectFolder,
  onDeleteProject,
  onRenameChat,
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

    return { chatsByProject: grouped, standaloneChats: standalone };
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
    setExpandedProjects((prev) => {
      const current = prev[project.id] ?? (project.id === activeProjectId || hasChats);
      const next = { ...prev, [project.id]: !current };
      persistExpandedProjects(next);
      return next;
    });
    onSelectProject(project.id);
  };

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
  const systemUpdateStatus = useStoreSelector((s) => s.systemUpdateStatus);
  const backendRestarting = useStoreSelector((s) => s.backendRestarting);

  const hasGeneratingChats = useMemo(
    () => chats.some((c) => liveChatIds.has(c.id) || c.status === 'generating'),
    [chats, liveChatIds],
  );
  const [activityNowMs, setActivityNowMs] = useState(() => Date.now());

  useEffect(() => {
    if (!hasGeneratingChats) return;
    setActivityNowMs(Date.now());
    const timer = window.setInterval(() => {
      setActivityNowMs(Date.now());
    }, 10_000);
    return () => {
      window.clearInterval(timer);
    };
  }, [hasGeneratingChats]);

  const showUpdateCard = Boolean(
    backendRestarting ||
      systemUpdateStatus?.restart_pending ||
      systemUpdateStatus?.staged_available,
  );

  const renderChatRow = (chat: ChatSummary) => {
    const isGenerating = liveChatIds.has(chat.id) || chat.status === 'generating';
    let activityBadgeKind: 'queued' | 'stale' | null = null;
    let activityBadgeLabel: string | null = null;

    if (isGenerating) {
      const activity = agentActivityByChat[chat.id];
      if (activity?.queued) {
        activityBadgeKind = 'queued';
        activityBadgeLabel = 'очередь';
      } else if (activity) {
        const silentSecs = Math.floor(
          Math.max(0, activityNowMs - activity.lastActivityAtMs) / 1000,
        );
        if (silentSecs >= 120) {
          activityBadgeKind = 'stale';
          activityBadgeLabel = `молчит ${Math.floor(silentSecs / 60)}м`;
        }
      }
    }

    return (
      <ChatItemRow
        key={chat.id}
        chat={chat}
        isActive={chat.id === activeChatId}
        isGenerating={isGenerating}
        activityBadgeKind={activityBadgeKind}
        activityBadgeLabel={activityBadgeLabel}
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
                    {projectChats.map(renderChatRow)}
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
              standaloneChats.map(renderChatRow)
            )}
          </div>
        </div>

        {showUpdateCard && (
          <div className="sidebar-update-card">
            {backendRestarting ? (
              <div className="sidebar-update-status">
                <Loader2 size={12} className="animate-spin" aria-hidden="true" />
                <span>Перезапуск бэкенда…</span>
              </div>
            ) : systemUpdateStatus?.restart_pending ? (
              <>
                <div className="sidebar-update-status">
                  <span>
                    Ждёт паузы ({systemUpdateStatus.active_generating_chats} акт.)
                  </span>
                </div>
                <div className="sidebar-update-actions">
                  <button
                    type="button"
                    className="sidebar-update-btn"
                    onClick={() => void harnessActions.requestBackendRestart('cancel')}
                    tabIndex={collapsed ? -1 : undefined}
                  >
                    Отмена
                  </button>
                  <button
                    type="button"
                    className="sidebar-update-btn sidebar-update-btn-primary"
                    onClick={() => void harnessActions.requestBackendRestart('now')}
                    tabIndex={collapsed ? -1 : undefined}
                  >
                    Сейчас
                  </button>
                </div>
              </>
            ) : (
              <>
                <button
                  type="button"
                  className="sidebar-update-btn sidebar-update-btn-primary sidebar-update-btn-full"
                  onClick={() => void harnessActions.requestBackendRestart('when_idle')}
                  tabIndex={collapsed ? -1 : undefined}
                >
                  Обновить бэкенд
                </button>
                <label className="sidebar-update-check">
                  <input
                    type="checkbox"
                    checked={Boolean(systemUpdateStatus?.auto_restart_when_idle)}
                    onChange={(e) =>
                      void harnessActions.setAutoRestartWhenIdle(e.target.checked)
                    }
                    tabIndex={collapsed ? -1 : undefined}
                  />
                  <span>Авто при паузе</span>
                </label>
              </>
            )}
          </div>
        )}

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
