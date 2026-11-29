import { useEffect, useRef, useState } from 'react';
import { BellRing, Clock, Lock } from 'lucide-react';
import type { UsageGuardStatus } from '../types';

interface UsageTimerPillProps {
  status: UsageGuardStatus;
  receivedAtMs: number;
  onDismissUrgent?: () => void;
}

function formatTimerShort(totalSecs: number): string {
  const clamped = Math.max(0, Math.floor(totalSecs));
  const hours = Math.floor(clamped / 3600);
  const mins = Math.floor((clamped % 3600) / 60);
  const secs = clamped % 60;
  const pad = (n: number) => String(n).padStart(2, '0');
  if (hours > 0) {
    return `${hours}:${pad(mins)}:${pad(secs)}`;
  }
  return `${pad(mins)}:${pad(secs)}`;
}

function formatResetAt(iso: string | null, windowDurationSecs: number): string {
  if (!iso) return 'Starts on first active session';
  const dt = new Date(iso);
  const windowHours = Math.max(1, Math.round(windowDurationSecs / 3600));
  if (Number.isNaN(dt.getTime())) return `In ${windowHours}h`;
  const timeStr = dt.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
  const now = new Date();
  const sameDay =
    dt.getFullYear() === now.getFullYear() &&
    dt.getMonth() === now.getMonth() &&
    dt.getDate() === now.getDate();
  if (sameDay) return `Today at ${timeStr}`;
  return `Tomorrow at ${timeStr}`;
}

function formatHoursMinutes(totalSecs: number): string {
  const mins = Math.floor(Math.max(0, totalSecs) / 60);
  const h = Math.floor(mins / 60);
  const m = mins % 60;
  if (h <= 0) return `${m}m`;
  if (m === 0) return `${h}h`;
  return `${h}h ${m}m`;
}

export function UsageTimerPill({
  status,
  receivedAtMs,
  onDismissUrgent,
}: UsageTimerPillProps) {
  const [nowMs, setNowMs] = useState<number>(() => Date.now());
  const [popoverOpen, setPopoverOpen] = useState(false);
  const wrapRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    const timer = window.setInterval(() => {
      setNowMs(Date.now());
    }, 1000);
    return () => window.clearInterval(timer);
  }, []);

  useEffect(() => {
    if (!popoverOpen) return;
    const handlePointerDown = (ev: MouseEvent) => {
      if (wrapRef.current && !wrapRef.current.contains(ev.target as Node)) {
        setPopoverOpen(false);
      }
    };
    const handleKey = (ev: KeyboardEvent) => {
      if (ev.key === 'Escape') setPopoverOpen(false);
    };
    document.addEventListener('mousedown', handlePointerDown);
    document.addEventListener('keydown', handleKey);
    return () => {
      document.removeEventListener('mousedown', handlePointerDown);
      document.removeEventListener('keydown', handleKey);
    };
  }, [popoverOpen]);

  if (!status.enabled) return null;

  const elapsedSinceSyncSecs = Math.max(0, Math.floor((nowMs - receivedAtMs) / 1000));

  if (status.mode === 'urgent' && status.urgent_session) {
    const serverNowMs = Date.parse(status.server_now);
    const clockOffsetMs = Number.isFinite(serverNowMs) ? receivedAtMs - serverNowMs : 0;
    const expiresMs = Date.parse(status.urgent_session.expires_at);
    const remainingSecs = Number.isFinite(expiresMs)
      ? Math.max(0, Math.ceil((expiresMs - (nowMs - clockOffsetMs)) / 1000))
      : Math.max(0, status.urgent_session.remaining_secs - elapsedSinceSyncSecs);

    const toneClass = remainingSecs <= 60 ? 'tone-red' : 'tone-amber';

    return (
      <div className="usage-urgent-controls">
        <div
          className={`floating-subagents-pill usage-timer-pill urgent ${toneClass}`}
          title={`Urgent reply window: ${status.urgent_session.reason}`}
        >
          <BellRing size={13} aria-hidden="true" />
          <span className="tabular-nums">{formatTimerShort(remainingSecs)}</span>
        </div>
        {onDismissUrgent && (
          <button
            type="button"
            className="floating-subagents-pill usage-lock-now-btn"
            onClick={onDismissUrgent}
            title="Finish reply and lock Harness2000 now"
          >
            <Lock size={12} aria-hidden="true" />
            <span>Lock</span>
          </button>
        )}
      </div>
    );
  }

  // Normal mode: live remaining daily active time.
  const isTabVisible =
    typeof document === 'undefined' || document.visibilityState === 'visible';
  const liveRemainingSecs = isTabVisible
    ? Math.max(0, status.remaining_secs - elapsedSinceSyncSecs)
    : status.remaining_secs;
  const liveUsedSecs = Math.min(
    status.daily_limit_secs,
    status.daily_limit_secs - liveRemainingSecs,
  );

  const toneClass =
    liveRemainingSecs <= 5 * 60
      ? 'tone-red'
      : liveRemainingSecs <= 20 * 60
        ? 'tone-amber'
        : '';

  return (
    <div className="usage-timer-wrap" ref={wrapRef}>
      <button
        type="button"
        className={`floating-subagents-pill usage-timer-pill ${toneClass}`.trim()}
        onClick={() => setPopoverOpen((v) => !v)}
        aria-expanded={popoverOpen}
        title={`Active time left today: ${formatTimerShort(liveRemainingSecs)}`}
      >
        <Clock size={13} aria-hidden="true" />
        <span className="tabular-nums">{formatTimerShort(liveRemainingSecs)}</span>
      </button>

      {popoverOpen && (
        <div className="usage-timer-popover" role="dialog" aria-label="Usage allowance details">
          <div className="usage-timer-popover-head">
            <span className="usage-timer-popover-title">Daily usage limit</span>
            <span className="usage-timer-popover-remaining tabular-nums">
              {formatTimerShort(liveRemainingSecs)}
            </span>
          </div>
          <div className="usage-timer-popover-bar" aria-hidden="true">
            <div
              className={`usage-timer-popover-bar-fill ${toneClass}`.trim()}
              style={{
                width: `${Math.min(
                  100,
                  Math.max(0, (liveUsedSecs / Math.max(1, status.daily_limit_secs)) * 100),
                )}%`,
              }}
            />
          </div>
          <div className="usage-timer-popover-rows">
            <div className="usage-timer-popover-row">
              <span>Used</span>
              <span className="tabular-nums">
                {formatHoursMinutes(liveUsedSecs)} / {formatHoursMinutes(status.daily_limit_secs)}
              </span>
            </div>
            <div className="usage-timer-popover-row">
              <span>{Math.max(1, Math.round(status.window_duration_secs / 3600))}h reset</span>
              <span>{formatResetAt(status.window_resets_at, status.window_duration_secs)}</span>
            </div>
            <div className="usage-timer-popover-row">
              <span>Night curfew</span>
              <span className="tabular-nums">
                {String(status.night_start_hour).padStart(2, '0')}:00 -{' '}
                {String(status.night_end_hour).padStart(2, '0')}:00
              </span>
            </div>
          </div>
          <p className="usage-timer-popover-note">
            Background agents keep running 24/7. Urgent push alerts unlock only their chat.
          </p>
        </div>
      )}
    </div>
  );
}
