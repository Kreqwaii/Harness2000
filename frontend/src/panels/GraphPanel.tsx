// Graph viewer: agents ↔ providers topology (placeholder until ReactFlow milestone).

import { useEffect, useState } from 'react';
import { MoveRight } from 'lucide-react';
import * as api from '../api';
import { useAgents } from '../agentsStore';
import type { Provider } from '../types';

export function GraphPanel() {
  const { agents } = useAgents();
  const [providers, setProviders] = useState<Provider[]>([]);

  useEffect(() => {
    api.listProviders().then(setProviders).catch(() => {});
  }, []);

  const providerName = (id: string) => providers.find((p) => p.id === id)?.name ?? 'unknown';

  return (
    <div className="scroll-fill">
      {agents.map((agent) => (
        <div key={agent.id} className="graph-node">
          <span className={`status-dot status-${agent.status}`} />
          <span className="agent-name">{agent.name}</span>
          <MoveRight className="graph-arrow" size={13} strokeWidth={2} />
          <span className="agent-model">{providerName(agent.provider_id)} · {agent.model}</span>
        </div>
      ))}
      {agents.length === 0 && <div className="empty-hint">Graph is empty — create an agent</div>}
    </div>
  );
}
