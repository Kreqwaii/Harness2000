import { memo, useEffect, useState } from 'react';
import { Clock, Loader2 } from 'lucide-react';
import type { LiveStreamState, StageName, StageTiming, TurnTimings } from '../types';

export interface StageTimerProps {
  live?: LiveStreamState;
  timings?: TurnTimings | null;
  lastActivityAtMs?: number;
}

type VisibleStageName = Exclude<StageName, 'building_prompt' | 'sending_request'>;

const DESKTOP_TICK_INTERVAL_MS = 25;
const MOBILE_TICK_INTERVAL_MS = 50;
const MOBILE_MEDIA_QUERY = '(max-width: 768px)';

function getTickIntervalMs(): number {
  if (typeof window !== 'undefined' && typeof window.matchMedia === 'function') {
    return window.matchMedia(MOBILE_MEDIA_QUERY).matches
      ? MOBILE_TICK_INTERVAL_MS
      : DESKTOP_TICK_INTERVAL_MS;
  }
  return DESKTOP_TICK_INTERVAL_MS;
}

const VISIBLE_STAGE_ORDER: readonly VisibleStageName[] = [
  'waiting_response',
  'compacting',
  'thinking',
  'running_tool',
  'streaming',
];

const STAGE_LABELS: Record<VisibleStageName, string> = {
  waiting_response: 'Waiting for response',
  compacting: 'Compacting',
  thinking: 'Thinking',
  running_tool: 'Running tool',
  streaming: 'Streaming',
};

const SHORT_STAGE_LABELS: Record<VisibleStageName, string> = {
  waiting_response: 'Waiting',
  compacting: 'Compacting',
  thinking: 'Thinking',
  running_tool: 'Tool',
  streaming: 'Streaming',
};

function formatSeconds(ms: number): string {
  return `${(Math.max(0, ms) / 1000).toFixed(2)}s`;
}

function isVisibleStage(stage: StageName | null): stage is VisibleStageName {
  return stage !== null && stage !== 'building_prompt' && stage !== 'sending_request';
}

function aggregateVisibleStages(
  stages: StageTiming[],
): Array<{ stage: VisibleStageName; durationMs: number }> {
  const totals = new Map<VisibleStageName, number>();
  for (const item of stages) {
    if (!isVisibleStage(item.stage)) continue;
    totals.set(item.stage, (totals.get(item.stage) ?? 0) + Math.max(0, item.duration_ms));
  }
  return VISIBLE_STAGE_ORDER.filter((stage) => totals.has(stage)).map((stage) => ({
    stage,
    durationMs: totals.get(stage) ?? 0,
  }));
}

export const StageTimer = memo(function StageTimer({
  live,
  timings,
  lastActivityAtMs,
}: StageTimerProps) {
  const [nowMs, setNowMs] = useState<number>(() => Date.now());
  const isLiveRunning = Boolean(live && live.activeStage !== null);

  useEffect(() => {
    if (live) {
      setNowMs(Date.now());
    }
  }, [live]);

  useEffect(() => {
    if (!isLiveRunning) return;

    let intervalId: number | null = null;

    const stopTimer = () => {
      if (intervalId !== null) {
        window.clearInterval(intervalId);
        intervalId = null;
      }
    };

    const startTimer = () => {
      if (document.hidden) {
        stopTimer();
        return;
      }
      setNowMs(Date.now());
      stopTimer();
      intervalId = window.setInterval(() => {
        setNowMs(Date.now());
      }, getTickIntervalMs());
    };

    startTimer();

    const handleVisibilityChange = () => {
      if (document.hidden) {
        stopTimer();
      } else {
        startTimer();
      }
    };

    const mediaQuery =
      typeof window !== 'undefined' && typeof window.matchMedia === 'function'
        ? window.matchMedia(MOBILE_MEDIA_QUERY)
        : null;

    const handleMediaChange = () => {
      if (!document.hidden) {
        startTimer();
      }
    };

    document.addEventListener('visibilitychange', handleVisibilityChange);
    mediaQuery?.addEventListener?.('change', handleMediaChange);
    return () => {
      stopTimer();
      document.removeEventListener('visibilitychange', handleVisibilityChange);
      mediaQuery?.removeEventListener?.('change', handleMediaChange);
    };
  }, [isLiveRunning]);

  if (live) {
    const activeVisibleStage = isVisibleStage(live.activeStage) ? live.activeStage : null;
    const activeElapsedMs = activeVisibleStage
      ? Math.max(0, nowMs - live.stageStartedAtMs)
      : 0;
    const totalElapsedMs = Math.max(0, nowMs - live.totalStartedAtMs);
    const effectiveLastActivityMs = lastActivityAtMs ?? live.stageStartedAtMs;
    const silentSecs =
      live.activeStage !== null
        ? Math.floor(Math.max(0, nowMs - effectiveLastActivityMs) / 1000)
        : 0;
    const showSilent = silentSecs >= 60;
    const silentMins = Math.floor(silentSecs / 60);

    return (
      <div className="timings-bar timings-bar-live" aria-live="polite">
        <span className="timings-total-wrap">
          <Loader2 size={12} className="spin" aria-hidden="true" />
          <span className="timings-total tabular-nums">
            Total {formatSeconds(totalElapsedMs)}
          </span>
        </span>
        {activeVisibleStage && (
          <span className="timings-stages">
            <span
              className="timings-stage-item"
              title={STAGE_LABELS[activeVisibleStage]}
            >
              <span>{SHORT_STAGE_LABELS[activeVisibleStage]}</span>
              <span className="stage-time tabular-nums">
                {formatSeconds(activeElapsedMs)}
              </span>
            </span>
          </span>
        )}
        {showSilent && (
          <span
            className={`timings-silent${silentSecs >= 120 ? ' timings-silent-warn' : ''}`}
            title={`Нет активности ${silentMins} мин`}
          >
            <span className="timings-sep" aria-hidden="true">·</span>
            <span>молчит {silentMins}м</span>
          </span>
        )}
      </div>
    );
  }

  if (!timings || (timings.stages.length === 0 && timings.total_ms <= 0)) {
    return null;
  }

  const aggregatedStages = aggregateVisibleStages(timings.stages);

  return (
    <div className="timings-bar">
      <span className="timings-total-wrap">
        <Clock size={12} aria-hidden="true" />
        <span className="timings-total tabular-nums">
          Total {formatSeconds(timings.total_ms)}
        </span>
      </span>
      {aggregatedStages.length > 0 && (
        <span className="timings-stages">
          {aggregatedStages.map((item, idx) => (
            <span
              key={item.stage}
              className="timings-stage-item"
              title={`${STAGE_LABELS[item.stage]}: ${formatSeconds(item.durationMs)}`}
            >
              {idx > 0 && <span className="timings-sep" aria-hidden="true">·</span>}
              <span>{SHORT_STAGE_LABELS[item.stage]}</span>
              <span className="stage-time tabular-nums">
                {formatSeconds(item.durationMs)}
              </span>
            </span>
          ))}
        </span>
      )}
    </div>
  );
});
