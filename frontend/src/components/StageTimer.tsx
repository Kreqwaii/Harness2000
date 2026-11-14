import { memo, useEffect, useState } from 'react';
import { CheckCircle2, Clock, Loader2 } from 'lucide-react';
import type { LiveStreamState, StageName, TurnTimings } from '../types';

export interface StageTimerProps {
  live?: LiveStreamState;
  timings?: TurnTimings | null;
}

const TICK_INTERVAL_MS = 25;

const STAGE_LABELS: Record<StageName, string> = {
  building_prompt: 'Building prompt',
  sending_request: 'Sending request',
  waiting_response: 'Waiting for response',
  thinking: 'Thinking',
  running_tool: 'Running tool',
  streaming: 'Streaming',
};

const SHORT_STAGE_LABELS: Record<StageName, string> = {
  building_prompt: 'Building',
  sending_request: 'Sending',
  waiting_response: 'Waiting',
  thinking: 'Thinking',
  running_tool: 'Tool',
  streaming: 'Streaming',
};

function formatSeconds(ms: number): string {
  return `${(Math.max(0, ms) / 1000).toFixed(2)}s`;
}

export const StageTimer = memo(function StageTimer({ live, timings }: StageTimerProps) {
  const [nowMs, setNowMs] = useState<number>(() => performance.now());
  const isLiveRunning = Boolean(live && live.activeStage !== null);

  useEffect(() => {
    if (!isLiveRunning) return;
    const intervalId = window.setInterval(() => {
      setNowMs(performance.now());
    }, TICK_INTERVAL_MS);
    return () => window.clearInterval(intervalId);
  }, [isLiveRunning]);

  if (live) {
    const activeElapsedMs = live.activeStage
      ? Math.max(0, nowMs - live.stageStartedAtMs)
      : 0;
    const totalElapsedMs = Math.max(0, nowMs - live.totalStartedAtMs);

    return (
      <div className="stage-timer-live" aria-live="polite">
        <div className="stage-timer-pills">
          {live.completedStages.map((stageItem, idx) => (
            <span key={`${stageItem.stage}-${idx}`} className="stage-pill stage-pill-done">
              <CheckCircle2 size={12} aria-hidden="true" />
              <span>{stageItem.label || STAGE_LABELS[stageItem.stage]}</span>
              <span className="stage-time tabular-nums">
                {formatSeconds(stageItem.duration_ms)}
              </span>
            </span>
          ))}
          {live.activeStage && (
            <span className="stage-pill stage-pill-active">
              <Loader2 size={12} className="spin" aria-hidden="true" />
              <span>{STAGE_LABELS[live.activeStage]}</span>
              <span className="stage-time tabular-nums">
                {formatSeconds(activeElapsedMs)}
              </span>
            </span>
          )}
        </div>
        <span className="stage-timer-total tabular-nums">
          Total {formatSeconds(totalElapsedMs)}
        </span>
      </div>
    );
  }

  if (!timings || (timings.stages.length === 0 && timings.total_ms <= 0)) {
    return null;
  }

  return (
    <div className="timings-bar">
      <span className="timings-total-wrap">
        <Clock size={12} aria-hidden="true" />
        <span className="timings-total tabular-nums">
          Total {formatSeconds(timings.total_ms)}
        </span>
      </span>
      {timings.stages.length > 0 && (
        <span className="timings-stages">
          {timings.stages.map((stageItem, idx) => (
            <span
              key={`${stageItem.stage}-${idx}`}
              className="timings-stage-item"
              title={`${stageItem.label || STAGE_LABELS[stageItem.stage]}: ${formatSeconds(stageItem.duration_ms)}`}
            >
              {idx > 0 && <span className="timings-sep" aria-hidden="true">·</span>}
              <span>{SHORT_STAGE_LABELS[stageItem.stage] ?? stageItem.label}</span>
              <span className="stage-time tabular-nums">
                {formatSeconds(stageItem.duration_ms)}
              </span>
            </span>
          ))}
        </span>
      )}
    </div>
  );
});
