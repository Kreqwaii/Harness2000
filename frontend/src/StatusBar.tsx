// Bottom status bar: backend connectivity + agent counters.

import { useEffect, useState } from 'react';
import { eventSocket } from './eventSocket';
import { useAgents } from './agentsStore';

export function StatusBar() {
  const [connected, setConnected] = useState(false);
  const { agents } = useAgents();

  useEffect(() => {
    return eventSocket.onConnectionChange(setConnected);
  }, []);

  const busy = agents.filter((a) => a.status === 'thinking').length;

  return (
    <div className="statusbar">
      <span className={`status-dot ${connected ? 'status-idle' : 'status-error'}`} />
      <span>{connected ? 'backend online' : 'backend offline'}</span>
      <span className="statusbar-spacer" />
      <span>{agents.length} agents</span>
      {busy > 0 && <span className="streaming-badge">{busy} thinking</span>}
    </div>
  );
}
