// Live event log: everything arriving over the WebSocket.

import { useEffect, useRef, useState } from 'react';
import { eventSocket } from '../eventSocket';
import type { HarnessEvent } from '../types';

interface LogLine {
  time: string;
  text: string;
}

const MAX_LINES = 500;

function describe(event: HarnessEvent): string {
  switch (event.type) {
    case 'agent_status':
      return `agent ${event.agent_id.slice(0, 8)} → ${event.status}`;
    case 'agent_created':
      return `agent created: ${event.name} (${event.agent_id.slice(0, 8)})`;
    case 'agent_deleted':
      return `agent deleted: ${event.agent_id.slice(0, 8)}`;
    case 'agent_renamed':
      return `agent renamed to "${event.name}" (${event.agent_id.slice(0, 8)})`;
    case 'message_saved':
      return `message saved (${event.role}) for ${event.agent_id.slice(0, 8)}`;
    case 'provider_changed':
      return `provider changed: ${event.provider_id.slice(0, 8)}`;
    case 'conversation_rewound':
      return `conversation rewound to ${event.message_id.slice(0, 8)} (${event.agent_id.slice(0, 8)})`;
    case 'tool_call':
      return `tool call: ${event.tool} on ${event.agent_id.slice(0, 8)}`;
    case 'tool_result':
      return `tool ${event.tool} → ${event.is_error ? 'error' : 'ok'} on ${event.agent_id.slice(0, 8)}`;
    case 'projects_changed':
      return 'projects changed';
  }
}

export function LogsPanel() {
  const [lines, setLines] = useState<LogLine[]>([]);
  const scrollRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    return eventSocket.subscribe((event) => {
      const line: LogLine = {
        time: new Date().toLocaleTimeString(),
        text: describe(event),
      };
      setLines((current) => [...current.slice(-(MAX_LINES - 1)), line]);
    });
  }, []);

  useEffect(() => {
    const node = scrollRef.current;
    if (node) {
      node.scrollTop = node.scrollHeight;
    }
  }, [lines]);

  return (
    <div className="scroll-fill" ref={scrollRef}>
      {lines.map((line, index) => (
        <div key={index} className="log-line">
          <span className="log-time">{line.time}</span>
          {line.text}
        </div>
      ))}
      {lines.length === 0 && <div className="empty-hint">Waiting for events…</div>}
    </div>
  );
}
