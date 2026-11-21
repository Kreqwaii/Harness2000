import { memo, useCallback, useEffect, useMemo, useState } from 'react';
import {
  AlertCircle,
  Check,
  CheckCircle2,
  Clock,
  ListChecks,
  Loader2,
  Pencil,
  Plus,
  RefreshCw,
  ShieldCheck,
  Square,
  Trash2,
  X,
} from 'lucide-react';
import type { ChatSummary, ChatTask } from '../types';
import { harnessActions, useStoreSelector } from '../state/store';
import {
  deriveTasksPhaseMeta,
  type TasksPhaseMeta,
  type TasksVisualTone,
} from '../utils/tasks';

interface TasksPanelViewProps {
  rootChatId: string | null;
  rootChatBusy: boolean;
  rootChatError: string | null;
  tasks: ChatTask[];
  sideChats: ChatSummary[];
  onCreateTask: (content: string) => Promise<boolean>;
  onUpdateTask: (
    chatId: string,
    taskId: string,
    patch: { content?: string; completed?: boolean },
  ) => void;
  onDeleteTask: (chatId: string, taskId: string) => void;
  onRequestClearCompleted: (chatId: string) => void;
}

const EMPTY_TASKS: ChatTask[] = [];

function getSideChatHandle(chat: ChatSummary): string {
  const raw = chat.agent_name?.trim();
  if (raw) return raw.replace(/^@/, '');
  return `btw-${chat.id.slice(0, 4)}`;
}

function renderPhaseIcon(kind: TasksPhaseMeta['icon']) {
  switch (kind) {
    case 'loader':
      return <Loader2 size={13} className="spin" aria-hidden="true" />;
    case 'clock':
      return <Clock size={13} aria-hidden="true" />;
    case 'refresh':
      return <RefreshCw size={13} className="spin-slow" aria-hidden="true" />;
    case 'check':
      return <CheckCircle2 size={13} aria-hidden="true" />;
    case 'alert':
      return <AlertCircle size={13} aria-hidden="true" />;
    case 'stop':
      return <Square size={11} aria-hidden="true" />;
    case 'list':
    default:
      return <ListChecks size={13} aria-hidden="true" />;
  }
}

function renderVerifyIcon(tone: TasksVisualTone) {
  switch (tone) {
    case 'blue':
      return <Loader2 size={14} className="spin" aria-hidden="true" />;
    case 'green':
      return <CheckCircle2 size={14} aria-hidden="true" />;
    case 'amber':
    case 'red':
      return <AlertCircle size={14} aria-hidden="true" />;
    case 'muted':
    default:
      return <ShieldCheck size={14} aria-hidden="true" />;
  }
}

export const TasksPanelView = memo(function TasksPanelView({
  rootChatId,
  rootChatBusy,
  rootChatError,
  tasks,
  sideChats,
  onCreateTask,
  onUpdateTask,
  onDeleteTask,
  onRequestClearCompleted,
}: TasksPanelViewProps) {
  const tasksByChat = useStoreSelector((s) => s.tasksByChat);
  const taskStateByChat = useStoreSelector((s) => s.taskStateByChat);
  const liveStreamsByChat = useStoreSelector((s) => s.liveStreamsByChat);
  const [activeScopeId, setActiveScopeId] = useState<string>('__main__');
  const [newTaskInput, setNewTaskInput] = useState('');
  const [creatingTask, setCreatingTask] = useState(false);
  const [editingTaskId, setEditingTaskId] = useState<string | null>(null);
  const [editingTaskDraft, setEditingTaskDraft] = useState('');
  const [nowMs, setNowMs] = useState(() => Date.now());

  useEffect(() => {
    setEditingTaskId(null);
    setEditingTaskDraft('');
    setActiveScopeId('__main__');
  }, [rootChatId]);

  useEffect(() => {
    for (const sc of sideChats) {
      if (tasksByChat[sc.id] === undefined) {
        void harnessActions.loadChatTasks(sc.id);
      }
    }
  }, [sideChats, tasksByChat]);

  const sideChatsWithTasks = useMemo(
    () => sideChats.filter((sc) => (tasksByChat[sc.id]?.length ?? 0) > 0),
    [sideChats, tasksByChat],
  );

  const selectedSideChat = useMemo(
    () =>
      activeScopeId !== '__main__'
        ? (sideChatsWithTasks.find((sc) => sc.id === activeScopeId) ?? null)
        : null,
    [activeScopeId, sideChatsWithTasks],
  );

  const scopedChatId = selectedSideChat ? selectedSideChat.id : rootChatId;
  const scopedTasks = selectedSideChat
    ? (tasksByChat[selectedSideChat.id] ?? EMPTY_TASKS)
    : tasks;
  const scopedTaskState = scopedChatId ? (taskStateByChat[scopedChatId] ?? null) : null;
  const scopedBusy = selectedSideChat
    ? Boolean(liveStreamsByChat[selectedSideChat.id]) || selectedSideChat.status === 'generating'
    : rootChatBusy;

  const hasLiveCountdown = Boolean(
    scopedTaskState &&
      ((scopedTaskState.phase === 'retrying' && scopedTaskState.retry_at) ||
        (scopedTaskState.phase === 'waiting' && scopedTaskState.waiting_until)),
  );

  useEffect(() => {
    if (!hasLiveCountdown) return;
    setNowMs(Date.now());
    const timer = window.setInterval(() => {
      setNowMs(Date.now());
    }, 1000);
    return () => window.clearInterval(timer);
  }, [hasLiveCountdown, scopedTaskState?.retry_at, scopedTaskState?.waiting_until]);

  const completedCount = useMemo(
    () => scopedTasks.filter((t) => t.completed).length,
    [scopedTasks],
  );
  const totalCount = scopedTasks.length;

  const phaseMeta = useMemo(
    () => deriveTasksPhaseMeta(scopedTasks, scopedTaskState, scopedBusy, nowMs),
    [scopedTasks, scopedTaskState, scopedBusy, nowMs],
  );

  const handleAddTaskSubmit = useCallback(
    async (e: React.FormEvent) => {
      e.preventDefault();
      const trimmed = newTaskInput.trim();
      if (!trimmed || creatingTask) return;
      setCreatingTask(true);
      try {
        const ok = selectedSideChat
          ? Boolean(await harnessActions.createTaskInChat(selectedSideChat.id, trimmed))
          : await onCreateTask(trimmed);
        if (ok) {
          setNewTaskInput('');
        }
      } finally {
        setCreatingTask(false);
      }
    },
    [newTaskInput, creatingTask, selectedSideChat, onCreateTask],
  );

  const handleStartEditTask = useCallback((task: ChatTask) => {
    setEditingTaskId(task.id);
    setEditingTaskDraft(task.content);
  }, []);

  const handleCommitEditTask = useCallback(
    (task: ChatTask) => {
      if (editingTaskId !== task.id) return;
      const trimmed = editingTaskDraft.trim();
      setEditingTaskId(null);
      setEditingTaskDraft('');
      if (!scopedChatId || !trimmed || trimmed === task.content) return;
      onUpdateTask(scopedChatId, task.id, { content: trimmed });
    },
    [editingTaskId, editingTaskDraft, scopedChatId, onUpdateTask],
  );

  const handleCancelEditTask = useCallback(() => {
    setEditingTaskId(null);
    setEditingTaskDraft('');
  }, []);

  const rootDone = useMemo(() => tasks.filter((t) => t.completed).length, [tasks]);

  return (
    <div className="right-panel-tasks-shell">
      {sideChatsWithTasks.length > 0 && (
        <div className="right-panel-agent-strip" role="tablist" aria-label="Task scopes">
          <button
            type="button"
            role="tab"
            aria-selected={activeScopeId === '__main__'}
            className={`agent-strip-pill${activeScopeId === '__main__' ? ' active' : ''}`}
            onClick={() => {
              setActiveScopeId('__main__');
              setEditingTaskId(null);
            }}
          >
            <span>@main</span>
            <span className="agent-strip-count tabular-nums">{`${rootDone}/${tasks.length}`}</span>
          </button>
          {sideChatsWithTasks.map((sc) => {
            const scTasks = tasksByChat[sc.id] ?? EMPTY_TASKS;
            const scDone = scTasks.filter((t) => t.completed).length;
            const isSelected = activeScopeId === sc.id;
            return (
              <button
                key={sc.id}
                type="button"
                role="tab"
                aria-selected={isSelected}
                className={`agent-strip-pill${isSelected ? ' active' : ''}`}
                onClick={() => {
                  setActiveScopeId(sc.id);
                  setEditingTaskId(null);
                }}
              >
                <span>{`@${getSideChatHandle(sc)}`}</span>
                <span className="agent-strip-count tabular-nums">{`${scDone}/${scTasks.length}`}</span>
              </button>
            );
          })}
        </div>
      )}

      <div className="right-panel-tasks-view">
        {rootChatError !== null && rootChatId !== null && (
          <div className="error-banner" role="alert">
            <span className="error-banner-text">{rootChatError}</span>
            <button
              type="button"
              className="error-banner-close"
              onClick={() => harnessActions.clearChatError(rootChatId)}
              aria-label="Dismiss error"
              title="Dismiss"
            >
              <X size={15} aria-hidden="true" />
            </button>
          </div>
        )}

        <form className="chat-tasks-add-form" onSubmit={(e) => void handleAddTaskSubmit(e)}>
          <input
            type="text"
            name="new-chat-task"
            aria-label="Add task"
            className="chat-tasks-add-input"
            placeholder="Add a task..."
            value={newTaskInput}
            onChange={(e) => setNewTaskInput(e.target.value)}
            disabled={creatingTask}
          />
          <button
            type="submit"
            className="chat-tasks-add-btn"
            disabled={!newTaskInput.trim() || creatingTask}
            title="Add task"
            aria-label="Add task"
          >
            <Plus size={15} aria-hidden="true" />
          </button>
        </form>

        {totalCount > 0 && (
          <div className="chat-tasks-summary-bar">
            <div className="chat-tasks-summary-meta">
              <div className={`chat-tasks-phase tone-${phaseMeta.tone}`}>
                <span className="chat-tasks-phase-icon">{renderPhaseIcon(phaseMeta.icon)}</span>
                <span className="tabular-nums">{phaseMeta.label}</span>
              </div>
              <div className="chat-tasks-meta-right">
                <span className="chat-tasks-count-text tabular-nums">
                  {`${completedCount} / ${totalCount}`}
                </span>
                {completedCount > 0 && scopedChatId !== null && (
                  <button
                    type="button"
                    className="chat-tasks-clear-btn"
                    onClick={() => onRequestClearCompleted(scopedChatId)}
                  >
                    Clear completed
                  </button>
                )}
              </div>
            </div>
            <div className="chat-tasks-progress-track" aria-hidden="true">
              <div
                className={`chat-tasks-progress-fill tone-${phaseMeta.tone}`}
                style={{
                  transform: `scaleX(${totalCount > 0 ? completedCount / totalCount : 0})`,
                }}
              />
            </div>
            {phaseMeta.detail && (
              <div className="chat-tasks-status-detail tabular-nums">{phaseMeta.detail}</div>
            )}
          </div>
        )}

        {totalCount === 0 ? (
          <div className="chat-tasks-empty">
            <div className="chat-tasks-empty-icon" aria-hidden="true">
              <ListChecks size={18} />
            </div>
            <div className="chat-tasks-empty-title">No tasks in this chat</div>
            <div className="chat-tasks-empty-subtitle">
              Tasks stay visible to the agent on every turn. Once checked off, a final verification pass runs automatically.
            </div>
          </div>
        ) : (
          <>
            <div className="chat-tasks-list" role="list">
              {scopedTasks.map((task) => {
                const isEditing = editingTaskId === task.id;
                const canMutate = scopedChatId !== null;
                const reopenNote = task.reopen_note?.trim() || null;

                return (
                  <div
                    key={task.id}
                    role="listitem"
                    className={`chat-task-item${task.completed ? ' completed' : ''}${isEditing ? ' editing' : ''}`}
                  >
                    <button
                      type="button"
                      role="checkbox"
                      aria-checked={task.completed}
                      aria-label={
                        task.completed
                          ? `Mark "${task.content}" incomplete`
                          : `Mark "${task.content}" completed`
                      }
                      className={`chat-task-check-btn${task.completed ? ' checked' : ''}`}
                      disabled={!canMutate}
                      onClick={() => {
                        if (!canMutate || !scopedChatId) return;
                        onUpdateTask(scopedChatId, task.id, {
                          completed: !task.completed,
                        });
                      }}
                    >
                      <span className="chat-task-check-box" aria-hidden="true">
                        {task.completed && <Check size={12} strokeWidth={2.4} />}
                      </span>
                    </button>

                    {isEditing ? (
                      <input
                        type="text"
                        name="edit-chat-task"
                        className="chat-task-edit-input"
                        aria-label="Edit task"
                        value={editingTaskDraft}
                        autoFocus
                        onChange={(e) => setEditingTaskDraft(e.target.value)}
                        onBlur={() => handleCommitEditTask(task)}
                        onKeyDown={(e) => {
                          if (e.key === 'Enter') {
                            e.preventDefault();
                            handleCommitEditTask(task);
                          } else if (e.key === 'Escape') {
                            e.preventDefault();
                            handleCancelEditTask();
                          }
                        }}
                      />
                    ) : (
                      <div className="chat-task-body">
                        <div className="chat-task-text-line">
                          <span
                            className="chat-task-content"
                            onDoubleClick={() => {
                              if (canMutate) {
                                handleStartEditTask(task);
                              }
                            }}
                            title={canMutate ? 'Double-click to edit' : undefined}
                          >
                            {task.content}
                          </span>
                          {task.reopened && !task.completed && (
                            <span className="activity-tag reopened">reopened</span>
                          )}
                        </div>
                        {reopenNote && !task.completed && (
                          <div className="chat-task-note">{reopenNote}</div>
                        )}
                      </div>
                    )}

                    {!isEditing && canMutate && scopedChatId && (
                      <div className="chat-task-actions">
                        <button
                          type="button"
                          className="chat-task-action-btn"
                          onClick={() => handleStartEditTask(task)}
                          title="Edit task"
                          aria-label={`Edit "${task.content}"`}
                        >
                          <Pencil size={12} aria-hidden="true" />
                        </button>
                        <button
                          type="button"
                          className="chat-task-action-btn danger"
                          onClick={() => onDeleteTask(scopedChatId, task.id)}
                          title="Delete task"
                          aria-label={`Delete "${task.content}"`}
                        >
                          <Trash2 size={12} aria-hidden="true" />
                        </button>
                      </div>
                    )}
                  </div>
                );
              })}
            </div>

            <div className={`chat-tasks-verify-section tone-${phaseMeta.verifyTone}`}>
              <div className="chat-tasks-verify-row">
                <div className="chat-tasks-verify-left">
                  <span className="chat-tasks-verify-icon">
                    {renderVerifyIcon(phaseMeta.verifyTone)}
                  </span>
                  <span>Final verification</span>
                </div>
                <span className="chat-tasks-verify-status tabular-nums">
                  {phaseMeta.verifyStatus}
                </span>
              </div>
              {phaseMeta.verifyNote && (
                <div className="chat-tasks-verify-note">{phaseMeta.verifyNote}</div>
              )}
            </div>
          </>
        )}
      </div>
    </div>
  );
});
