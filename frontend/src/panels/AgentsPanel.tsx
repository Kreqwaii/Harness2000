// Agents list: statuses, open chat, create agent.

import { useEffect, useState } from 'react';
import { X } from 'lucide-react';
import * as api from '../api';
import { useAgents } from '../agentsStore';
import { isTempChatName } from './types';
import type { Provider } from '../types';
import type { PanelKind } from './types';

const EMPTY_MODEL = '';
const NO_PROVIDER = '';

export function AgentsPanel({ onSpawn }: { onSpawn: (kind: PanelKind, agentId?: string) => void }) {
  const { agents, statuses } = useAgents();
  const [providers, setProviders] = useState<Provider[]>([]);
  const [name, setName] = useState('');
  const [providerId, setProviderId] = useState(NO_PROVIDER);
  const [model, setModel] = useState(EMPTY_MODEL);
  const [error, setError] = useState('');

  useEffect(() => {
    api.listProviders().then((all) => {
      setProviders(all);
      if (all.length > 0 && providerId === NO_PROVIDER) {
        setProviderId(all[0].id);
        setModel(all[0].default_model);
      }
    }).catch((e) => setError(String(e)));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const onCreate = async () => {
    setError('');
    if (name.trim() === '' || providerId === NO_PROVIDER) {
      setError('Name and provider are required');
      return;
    }
    try {
      const agent = await api.createAgent({
        name: name.trim(),
        provider_id: providerId,
        model: model.trim() || providers.find((p) => p.id === providerId)?.default_model || 'default',
      });
      setName('');
      onSpawn('agent-chat', agent.id);
    } catch (e) {
      setError(String(e));
    }
  };

  const onDelete = async (id: string) => {
    await api.deleteAgent(id);
  };

  return (
    <div className="fill-column">
      <div className="agent-create">
        <input placeholder="Agent name" value={name} onChange={(e) => setName(e.target.value)} />
        <select value={providerId} onChange={(e) => {
          setProviderId(e.target.value);
          const provider = providers.find((p) => p.id === e.target.value);
          if (provider) {
            setModel(provider.default_model);
          }
        }}>
          {providers.length === 0 && <option value="">No providers yet</option>}
          {providers.map((provider) => (
            <option key={provider.id} value={provider.id}>
              {provider.name}
            </option>
          ))}
        </select>
        <input placeholder="Model" value={model} onChange={(e) => setModel(e.target.value)} />
        <button onClick={onCreate}>Create</button>
      </div>
      {error && <div className="error-line">{error}</div>}
      <div className="scroll-fill">
        {agents.map((agent) => (
          <div key={agent.id} className="agent-row">
            <span className={`status-dot status-${agent.status ?? statuses[agent.id]}`} />
            <span className="agent-name">{isTempChatName(agent.name) ? 'New chat…' : agent.name}</span>
            <span className="agent-model">{agent.model}</span>
            <button className="panel-btn" onClick={() => onSpawn('agent-chat', agent.id)}>
              Open
            </button>
            <button className="panel-btn panel-btn-close" title="Delete agent" onClick={() => onDelete(agent.id)}>
              <X size={12} strokeWidth={2.2} />
            </button>
          </div>
        ))}
        {agents.length === 0 && <div className="empty-hint">No agents yet — create one above</div>}
      </div>
    </div>
  );
}
