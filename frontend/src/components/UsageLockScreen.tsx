import { useEffect, useState } from 'react';
import { Bell, Clock, Lock, Moon } from 'lucide-react';
import type { UsageGuardStatus } from '../types';
import {
  getBrowserNotificationPermission,
  requestBrowserNotificationPermission,
  shouldUseBrowserNotifications,
} from '../utils/notifications';

interface UsageLockScreenProps {
  status: UsageGuardStatus;
  receivedAtMs: number;
  urgentError?: string | null;
}

function formatCountdown(totalSecs: number): string {
  const clamped = Math.max(0, Math.floor(totalSecs));
  const hours = Math.floor(clamped / 3600);
  const mins = Math.floor((clamped % 3600) / 60);
  const secs = clamped % 60;
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${pad(hours)}:${pad(mins)}:${pad(secs)}`;
}

function formatUnlockTimeLabel(unlocksAtIso: string | null): string {
  if (!unlocksAtIso) return '';
  const dt = new Date(unlocksAtIso);
  if (Number.isNaN(dt.getTime())) return '';
  const now = new Date();
  const timeStr = dt.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
  const sameDay =
    dt.getFullYear() === now.getFullYear() &&
    dt.getMonth() === now.getMonth() &&
    dt.getDate() === now.getDate();
  if (sameDay) {
    return `Unlocks today at ${timeStr}`;
  }
  const tomorrow = new Date(now.getFullYear(), now.getMonth(), now.getDate() + 1);
  const isTomorrow =
    dt.getFullYear() === tomorrow.getFullYear() &&
    dt.getMonth() === tomorrow.getMonth() &&
    dt.getDate() === tomorrow.getDate();
  if (isTomorrow) {
    return `Unlocks tomorrow at ${timeStr}`;
  }
  const dateStr = dt.toLocaleDateString([], { month: 'short', day: 'numeric' });
  return `Unlocks ${dateStr} at ${timeStr}`;
}

function formatHoursMinutes(totalSecs: number): string {
  const mins = Math.floor(Math.max(0, totalSecs) / 60);
  const h = Math.floor(mins / 60);
  const m = mins % 60;
  if (h <= 0) return `${m}m`;
  if (m === 0) return `${h}h`;
  return `${h}h ${m}m`;
}

export function UsageLockScreen({
  status,
  receivedAtMs,
  urgentError,
}: UsageLockScreenProps) {
  const [nowMs, setNowMs] = useState<number>(() => Date.now());
  const [notifPerm, setNotifPerm] = useState<string>(() => getBrowserNotificationPermission());

  useEffect(() => {
    const timer = window.setInterval(() => {
      setNowMs(Date.now());
    }, 1000);
    return () => window.clearInterval(timer);
  }, []);

  const serverNowMs = Date.parse(status.server_now);
  const clockOffsetMs = Number.isFinite(serverNowMs) ? receivedAtMs - serverNowMs : 0;
  const effectiveNowMs = nowMs - clockOffsetMs;

  const unlocksAtMs = status.unlocks_at ? Date.parse(status.unlocks_at) : NaN;
  const secondsUntilUnlock = Number.isFinite(unlocksAtMs)
    ? Math.max(0, Math.ceil((unlocksAtMs - effectiveNowMs) / 1000))
    : 0;

  const isNightOnly = status.lock_reason === 'night_curfew';
  const isBoth = status.lock_reason === 'daily_and_night';

  const title = isNightOnly
    ? 'Night curfew active'
    : isBoth
      ? 'Daily limit reached'
      : 'Daily limit reached';

  const subtitle = isNightOnly
    ? `Unavailable between ${String(status.night_start_hour).padStart(2, '0')}:00 and ${String(status.night_end_hour).padStart(2, '0')}:00 local time`
    : `You used ${formatHoursMinutes(status.used_secs)} of your ${formatHoursMinutes(status.daily_limit_secs)} active allowance`;

  const unlockLabel = formatUnlockTimeLabel(status.unlocks_at);
  const showPushPrompt = shouldUseBrowserNotifications() && notifPerm === 'default';

  const handleEnablePush = async () => {
    const res = await requestBrowserNotificationPermission();
    setNotifPerm(res);
  };

  return (
    <div className="usage-lock-screen" role="main" aria-label="Harness2000 locked">
      <div className="usage-lock-card">
        <div className={`usage-lock-icon ${isNightOnly ? 'night' : 'limit'}`} aria-hidden="true">
          {isNightOnly ? <Moon size={22} /> : <Lock size={22} />}
        </div>

        <h1 className="usage-lock-title">{title}</h1>
        <p className="usage-lock-subtitle">{subtitle}</p>

        <div className="usage-lock-countdown-box">
          <span className="usage-lock-countdown-label">Time until unlock</span>
          <div className="usage-lock-countdown tabular-nums">
            {formatCountdown(secondsUntilUnlock)}
          </div>
          {unlockLabel && (
            <div className="usage-lock-unlock-at">
              <Clock size={12} aria-hidden="true" />
              <span>{unlockLabel}</span>
            </div>
          )}
        </div>

        <div className="usage-lock-meta">
          <div className="usage-lock-meta-row">
            <span>Background agents</span>
            <span className="usage-lock-meta-value">Running 24/7</span>
          </div>
          <div className="usage-lock-meta-row">
            <span>Active allowance</span>
            <span className="usage-lock-meta-value tabular-nums">
              {formatHoursMinutes(status.used_secs)} / {formatHoursMinutes(status.daily_limit_secs)}
            </span>
          </div>
          <div className="usage-lock-meta-row">
            <span>Night curfew</span>
            <span className="usage-lock-meta-value tabular-nums">
              {String(status.night_start_hour).padStart(2, '0')}:00 -{' '}
              {String(status.night_end_hour).padStart(2, '0')}:00
            </span>
          </div>
        </div>

        <p className="usage-lock-hint">
          If an agent needs your immediate reply, clicking its urgent push notification opens only
          that chat for a limited timer.
        </p>

        {urgentError && (
          <div className="usage-lock-error" role="alert">
            {urgentError}
          </div>
        )}

        {showPushPrompt && (
          <button
            type="button"
            className="btn usage-lock-push-btn"
            onClick={() => void handleEnablePush()}
          >
            <Bell size={14} aria-hidden="true" />
            <span>Enable urgent push alerts</span>
          </button>
        )}
      </div>
    </div>
  );
}
