import { memo, useEffect, useRef, useState } from 'react';
import {
  ChevronDown,
  ChevronRight,
  ChevronUp,
  CornerDownLeft,
  Terminal,
  X,
} from 'lucide-react';
import type { TerminalSummary } from '../types';

export interface TerminalBarProps {
  terminals: TerminalSummary[];
  onKillOrDismiss: (id: string) => void;
  onSendStdin?: (id: string, input: string) => void;
}

function formatDuration(durationMs: number | null): string | null {
  if (durationMs === null) return null;
  if (durationMs < 1000) return `${durationMs}ms`;
  return `${(durationMs / 1000).toFixed(1)}s`;
}

function formatCwdLabel(cwd: string): string {
  const normalized = cwd.replace(/[\\/]+$/, '');
  if (!normalized) return cwd;
  const parts = normalized.split(/[\\/]/);
  return parts[parts.length - 1] || normalized;
}

interface TerminalRowProps {
  terminal: TerminalSummary;
  expanded: boolean;
  onToggleExpand: (id: string) => void;
  onKillOrDismiss: (id: string) => void;
  onSendStdin?: (id: string, input: string) => void;
}

const TerminalRow = memo(function TerminalRow({
  terminal,
  expanded,
  onToggleExpand,
  onKillOrDismiss,
  onSendStdin,
}: TerminalRowProps) {
  const [stdinText, setStdinText] = useState('');
  const preRef = useRef<HTMLPreElement | null>(null);

  useEffect(() => {
    if (!expanded) return;
    const el = preRef.current;
    if (el) {
      el.scrollTop = el.scrollHeight;
    }
  }, [expanded, terminal.output_tail]);

  const isRunning = terminal.status === 'running';
  const durationLabel = formatDuration(terminal.duration_ms);
  const cwdLabel = formatCwdLabel(terminal.cwd);

  const handleStdinSubmit = (event: React.FormEvent) => {
    event.preventDefault();
    if (!onSendStdin || !isRunning || !stdinText.length) return;
    onSendStdin(terminal.id, stdinText);
    setStdinText('');
  };

  return (
    <div className="terminal-row-wrap">
      <div className="terminal-row">
        <button
          type="button"
          className="terminal-row-toggle"
          onClick={() => onToggleExpand(terminal.id)}
          aria-expanded={expanded}
          title={expanded ? 'Collapse output' : 'View output'}
        >
          {expanded ? (
            <ChevronDown size={13} aria-hidden="true" />
          ) : (
            <ChevronRight size={13} aria-hidden="true" />
          )}
          <span
            className={`terminal-dot ${terminal.status}`}
            aria-label={`Status: ${terminal.status}`}
          />
          <span className="terminal-bar-cmd" title={terminal.command}>
            {terminal.command}
          </span>
        </button>

        <span className="terminal-bar-cwd" title={terminal.cwd}>
          {cwdLabel}
        </span>

        <span className="terminal-pill tabular-nums">
          <span>PID {terminal.pid}</span>
          {durationLabel !== null && <span>· {durationLabel}</span>}
          {terminal.exit_code !== null && (
            <span className={terminal.exit_code !== 0 ? 'terminal-exit-err' : ''}>
              · exit {terminal.exit_code}
            </span>
          )}
        </span>

        <button
          type="button"
          className="terminal-kill-btn"
          onClick={() => onKillOrDismiss(terminal.id)}
          title={isRunning ? 'Terminate process' : 'Dismiss'}
          aria-label={isRunning ? 'Terminate process' : 'Dismiss'}
        >
          <X size={13} aria-hidden="true" />
        </button>
      </div>

      {expanded && (
        <div className="terminal-row-detail">
          <pre ref={preRef} className="terminal-output-pre">
            {terminal.output_tail || '(no output yet)'}
          </pre>
          {isRunning && onSendStdin && (
            <form className="terminal-stdin-form" onSubmit={handleStdinSubmit}>
              <input
                type="text"
                className="terminal-stdin-input"
                value={stdinText}
                onChange={(e) => setStdinText(e.target.value)}
                placeholder="Send stdin and press Enter..."
                aria-label="Send terminal stdin"
              />
              <button
                type="submit"
                className="terminal-stdin-send"
                disabled={!stdinText.length}
                title="Send stdin"
                aria-label="Send stdin"
              >
                <CornerDownLeft size={12} aria-hidden="true" />
              </button>
            </form>
          )}
        </div>
      )}
    </div>
  );
});

export const TerminalBar = memo(function TerminalBar({
  terminals,
  onKillOrDismiss,
  onSendStdin,
}: TerminalBarProps) {
  const runningCount = terminals.filter((t) => t.status === 'running').length;
  const hasRunning = runningCount > 0;

  const [manualOpen, setManualOpen] = useState<boolean | null>(null);
  const [expandedRows, setExpandedRows] = useState<Record<string, boolean>>({});
  const prevRunningCountRef = useRef(runningCount);

  useEffect(() => {
    if (runningCount > prevRunningCountRef.current) {
      setManualOpen(null);
    }
    prevRunningCountRef.current = runningCount;
  }, [runningCount]);

  if (terminals.length === 0) {
    return null;
  }

  const isExpanded = manualOpen !== null ? manualOpen : hasRunning;
  const headerLabel = hasRunning
    ? `${runningCount} running`
    : `Terminals (${terminals.length})`;

  const handleToggleHeader = () => {
    setManualOpen(!isExpanded);
  };

  const handleToggleRow = (id: string) => {
    setExpandedRows((prev) => ({
      ...prev,
      [id]: !prev[id],
    }));
  };

  return (
    <div className="terminal-bar-wrap">
      <div className="terminal-bar">
        <button
          type="button"
          className="terminal-bar-header"
          onClick={handleToggleHeader}
          aria-expanded={isExpanded}
        >
          <span className="terminal-bar-header-left">
            <Terminal size={13} aria-hidden="true" />
            <span>{headerLabel}</span>
            {hasRunning && terminals.length > runningCount && (
              <span className="terminal-bar-subcount">
                ({terminals.length} total)
              </span>
            )}
          </span>
          {isExpanded ? (
            <ChevronDown size={13} aria-hidden="true" />
          ) : (
            <ChevronUp size={13} aria-hidden="true" />
          )}
        </button>

        {isExpanded && (
          <div className="terminal-bar-list">
            {terminals.map((terminal) => (
              <TerminalRow
                key={terminal.id}
                terminal={terminal}
                expanded={Boolean(expandedRows[terminal.id])}
                onToggleExpand={handleToggleRow}
                onKillOrDismiss={onKillOrDismiss}
                onSendStdin={onSendStdin}
              />
            ))}
          </div>
        )}
      </div>
    </div>
  );
});

export default TerminalBar;
