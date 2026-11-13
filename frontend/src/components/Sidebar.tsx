import { memo, useEffect, useRef, useState } from 'react';
import { Loader2, PanelLeft, Plus, Settings, Trash2 } from 'lucide-react';
import type { ChatSummary } from '../types';

export interface SidebarProps {
  chats: ChatSummary[];
  activeChatId: string | null;
  liveChatIds: Set<string>;
  collapsed: boolean;
  onToggleCollapse: () => void;
  onNewChat: () => void;
  onSelectChat: (id: string) => void;
  onRenameChat: (id: string, title: string) => void;
  onDeleteChat: (id: string) => void;
  onOpenSettings: () => void;
}

const AGE_REFRESH_INTERVAL_MS = 30_000;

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

export const Sidebar = memo(function Sidebar({
  chats,
  activeChatId,
  liveChatIds,
  collapsed,
  onToggleCollapse,
  onNewChat,
  onSelectChat,
  onRenameChat,
  onDeleteChat,
  onOpenSettings,
}: SidebarProps) {
  const [nowMs, setNowMs] = useState(() => Date.now());
  const [editingChatId, setEditingChatId] = useState<string | null>(null);
  const [editingTitle, setEditingTitle] = useState('');
  const editInputRef = useRef<HTMLInputElement | null>(null);
  const cancelEditRef = useRef(false);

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

  return (
    <aside
      className={`sidebar${collapsed ? ' collapsed' : ''}`}
      aria-label="Chat navigation"
      aria-hidden={collapsed}
    >
      <div className="sidebar-inner">
        <div className="sidebar-header">
          <button
            type="button"
            className="new-chat-btn"
            onClick={onNewChat}
            tabIndex={collapsed ? -1 : undefined}
          >
            <Plus size={15} strokeWidth={2} aria-hidden="true" />
            <span>New Chat</span>
          </button>
          <button
            type="button"
            className="icon-btn sidebar-collapse-btn"
            onClick={onToggleCollapse}
            title="Hide sidebar"
            aria-label="Hide sidebar"
            tabIndex={collapsed ? -1 : undefined}
          >
            <PanelLeft size={16} aria-hidden="true" />
          </button>
        </div>

        <div className="sidebar-section-label">Chats</div>

        <div className="chat-list" role="list">
          {chats.length === 0 ? (
            <div className="chat-list-empty">No chats yet</div>
          ) : (
            chats.map((chat) => {
              const isActive = chat.id === activeChatId;
              const isGenerating =
                liveChatIds.has(chat.id) || chat.status === 'generating';
              const displayTitle = chat.title.trim() || 'New Chat';
              const relativeAge = formatRelativeAge(
                chat.updated_at || chat.created_at,
                nowMs,
              );

              const isEditing = !collapsed && editingChatId === chat.id;

              return (
                <div
                  key={chat.id}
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
                    startRename(chat);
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
                      onChange={(e) => setEditingTitle(e.target.value)}
                      onClick={(e) => e.stopPropagation()}
                      onDoubleClick={(e) => e.stopPropagation()}
                      onBlur={() => commitRename(chat)}
                      onKeyDown={(e) => {
                        e.stopPropagation();
                        if (e.key === 'Enter') {
                          e.preventDefault();
                          commitRename(chat);
                        } else if (e.key === 'Escape') {
                          e.preventDefault();
                          cancelRename();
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
                      <Loader2
                        size={14}
                        className="chat-item-spinner animate-spin"
                        aria-label="Generating"
                      />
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
                          cancelEditRef.current = true;
                        }
                      }}
                      onDoubleClick={(e) => e.stopPropagation()}
                      onClick={(e) => {
                        e.stopPropagation();
                        setEditingChatId(null);
                        onDeleteChat(chat.id);
                      }}
                    >
                      <Trash2 size={14} aria-hidden="true" />
                    </button>
                  </div>
                </div>
              );
            })
          )}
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
        </div>
      </div>
    </aside>
  );
});

export default Sidebar;
