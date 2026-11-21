import type { ChatTask, ChatTaskState, TaskAutopilotPhase } from '../types';

export type TasksVisualTone = 'blue' | 'amber' | 'green' | 'red' | 'muted';

export interface TasksPhaseMeta {
  phase: TaskAutopilotPhase;
  tone: TasksVisualTone;
  label: string;
  icon: 'loader' | 'clock' | 'refresh' | 'check' | 'alert' | 'stop' | 'list';
  detail: string;
  verifyTone: TasksVisualTone;
  verifyStatus: string;
  verifyNote: string;
}

function formatCountdown(seconds: number): string {
  const clamped = Math.max(0, Math.floor(seconds));
  const hours = Math.floor(clamped / 3600);
  const mins = Math.floor((clamped % 3600) / 60);
  const secs = clamped % 60;
  if (hours > 0) {
    return `${hours}:${String(mins).padStart(2, '0')}:${String(secs).padStart(2, '0')}`;
  }
  return `${String(mins).padStart(2, '0')}:${String(secs).padStart(2, '0')}`;
}

function parseRemainingSeconds(
  isoTimestamp: string | null | undefined,
  nowMs: number,
): number | null {
  if (!isoTimestamp) return null;
  const targetMs = Date.parse(isoTimestamp);
  if (!Number.isFinite(targetMs)) return null;
  return Math.max(0, Math.ceil((targetMs - nowMs) / 1000));
}

export function deriveTasksPhaseMeta(
  tasks: ChatTask[],
  taskState: ChatTaskState | null,
  isBusy: boolean,
  nowMs: number,
): TasksPhaseMeta {
  const totalCount = tasks.length;
  const completedCount = tasks.filter((t) => t.completed).length;
  const openCount = totalCount - completedCount;
  const reopenedCount = tasks.filter((t) => !t.completed && Boolean(t.reopened)).length;

  let effectivePhase: TaskAutopilotPhase;
  if (taskState?.phase) {
    effectivePhase =
      taskState.phase === 'ready' && isBusy
        ? openCount === 0 && totalCount > 0
          ? 'verifying'
          : 'working'
        : taskState.phase;
  } else if (totalCount > 0 && openCount === 0) {
    effectivePhase = isBusy ? 'verifying' : 'verified';
  } else if (isBusy) {
    effectivePhase = reopenedCount > 0 ? 'reopened' : 'working';
  } else if (reopenedCount > 0) {
    effectivePhase = 'reopened';
  } else {
    effectivePhase = 'ready';
  }

  const passCount = taskState?.verify_pass_count ?? 0;
  const verifyStatusKind =
    taskState?.verify_status ??
    (effectivePhase === 'verifying'
      ? 'running'
      : effectivePhase === 'verified'
        ? 'passed'
        : effectivePhase === 'reopened'
          ? 'reopened'
          : effectivePhase === 'paused'
            ? 'blocked'
            : 'pending');

  let verifyTone: TasksVisualTone = 'muted';
  let verifyStatus = 'Pending';
  let verifyNote = taskState?.verify_note?.trim() ?? '';

  if (verifyStatusKind === 'running') {
    verifyTone = 'blue';
    verifyStatus = passCount > 0 ? `Running · pass ${passCount}` : 'Running';
    if (!verifyNote) {
      verifyNote = 'Re-checking completed items before marking the chat verified';
    }
  } else if (verifyStatusKind === 'reopened') {
    verifyTone = 'amber';
    verifyStatus = reopenedCount > 0 ? `Reopened ${reopenedCount}` : 'Reopened';
    if (!verifyNote) {
      verifyNote = 'Re-running verification automatically once reopened items are complete';
    }
  } else if (verifyStatusKind === 'passed') {
    verifyTone = 'green';
    verifyStatus = passCount > 1 ? `Passed · pass ${passCount}` : 'Passed';
    if (!verifyNote) {
      verifyNote = 'All checklist items confirmed complete';
    }
  } else if (verifyStatusKind === 'blocked') {
    verifyTone = 'red';
    verifyStatus = 'Blocked';
    if (!verifyNote) {
      verifyNote = 'Automatic wakeups paused until you reply';
    }
  }

  switch (effectivePhase) {
    case 'working':
      return {
        phase: 'working',
        tone: 'blue',
        label: 'Working',
        icon: 'loader',
        detail: taskState?.detail?.trim() || 'Visible to the agent on every turn',
        verifyTone,
        verifyStatus,
        verifyNote,
      };

    case 'verifying':
      return {
        phase: 'verifying',
        tone: 'blue',
        label: 'Verifying work',
        icon: 'loader',
        detail:
          taskState?.detail?.trim() ||
          (passCount > 0
            ? `Pass ${passCount} · Checking completed items before finishing`
            : 'Checking completed items before finishing'),
        verifyTone,
        verifyStatus,
        verifyNote,
      };

    case 'reopened':
      return {
        phase: 'reopened',
        tone: 'amber',
        label: 'Fixing verification issue',
        icon: isBusy ? 'loader' : 'alert',
        detail:
          taskState?.detail?.trim() ||
          (reopenedCount > 0
            ? `${reopenedCount} reopened item${reopenedCount === 1 ? '' : 's'} remaining`
            : 'Fixing reopened verification items'),
        verifyTone,
        verifyStatus,
        verifyNote,
      };

    case 'waiting': {
      const reason =
        taskState?.waiting_reason?.trim() ||
        taskState?.detail?.trim() ||
        'Waiting for external wakeup';
      const remaining = parseRemainingSeconds(taskState?.waiting_until, nowMs);
      const detail =
        remaining !== null && remaining > 0
          ? `${reason} · ${formatCountdown(remaining)}`
          : reason;
      return {
        phase: 'waiting',
        tone: 'amber',
        label: 'Waiting',
        icon: 'clock',
        detail,
        verifyTone,
        verifyStatus,
        verifyNote,
      };
    }

    case 'retrying': {
      const remaining = parseRemainingSeconds(taskState?.retry_at, nowMs);
      const attempt = taskState?.retry_attempt ?? 0;
      const errText = taskState?.retry_error?.trim();
      const label =
        remaining !== null && remaining > 0 ? `Retrying in ${remaining}s` : 'Retrying...';
      const detail =
        taskState?.detail?.trim() ||
        (errText
          ? attempt > 0
            ? `${errText} · retry ${attempt}/5`
            : errText
          : attempt > 0
            ? `Recovering after transient error · retry ${attempt}/5`
            : 'Recovering after transient error');
      return {
        phase: 'retrying',
        tone: 'amber',
        label,
        icon: 'refresh',
        detail,
        verifyTone,
        verifyStatus,
        verifyNote,
      };
    }

    case 'stopped':
      return {
        phase: 'stopped',
        tone: 'muted',
        label: 'Stopped',
        icon: 'stop',
        detail: taskState?.detail?.trim() || 'Stopped manually · send a message to continue',
        verifyTone,
        verifyStatus,
        verifyNote,
      };

    case 'paused':
      return {
        phase: 'paused',
        tone: 'red',
        label: 'Paused',
        icon: 'alert',
        detail:
          taskState?.detail?.trim() ||
          'Automatic wakeups paused · waiting for input',
        verifyTone,
        verifyStatus,
        verifyNote,
      };

    case 'verified':
      return {
        phase: 'verified',
        tone: 'green',
        label: 'Verified',
        icon: 'check',
        detail: taskState?.detail?.trim() || 'All tasks completed and verified',
        verifyTone,
        verifyStatus,
        verifyNote,
      };

    case 'ready':
    default:
      return {
        phase: 'ready',
        tone: 'muted',
        label: 'Ready',
        icon: 'list',
        detail: taskState?.detail?.trim() || 'Visible to the agent on the next turn',
        verifyTone,
        verifyStatus,
        verifyNote,
      };
  }
}
