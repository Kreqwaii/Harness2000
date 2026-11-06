// Agents list: statuses, open chat, create agent.

import { useEffect, useState } from 'react';
import { X } from 'lucide-react';
import * as api from '../api';
import { useAgents } from '../agentsStore';
import type { Provider, Reasoning } from '../types';
import type { PanelKind } from './types';

const NO_PROVIDER = '';

export function AgentsPanel({ onSpawn }: { onSpawn: (kind: PanelKind, agentId?: string) => void }) {
  const { agents, statuses } = useAgents();
  const [providers, setProviders] = useState<Provider[]>([]);
  const [name, setName] = useState('');
  const [providerId, setProviderId] = useState(NO_PROVIDER);
  const [models, setModels] = useState<string[]>([]);
  const [model, setModel] = useState('');
  const [reasoning, setReasoning] = useState<Reasoning>('medium');
  const [error, setError] = useState('');

  useEffect(() => {
    api.listProviders().then((all) => {
      setProviders(all);
      if (all.length > 0 && providerId === NO_PROVIDER) {
        setProviderId(all[0].id);
      }
    }).catch((e) => setError(String(e)));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    if (providerId === NO_PROVIDER) {
      setModels([]);
      return;
    }
    api.getSelectedModels(providerId)
      .then((res) => setModels(res))
      .catch(() => setModels([]));
  }, [providerId]);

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
        model: model,
        reasoning,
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
        <select value={providerId} onChange={(e) => setProviderId(e.target.value)}>
          {providers.length === 0 && <option value="">No providers yet</option>}
          {providers.map((provider) => (
            <option key={provider.id} value={provider.id}>
              {provider.name}
            </option>
          ))}
        </select>
        <select value={model} onChange={(e) => setModel(e.target.value)}>
          {models.length === 0 && <option value="">No selected models</option>}
          {models.map((modelId) => (
            <option key={modelId} value={modelId}>{modelId}</option>
          ))}
        </select>
        <select value={reasoning} onChange={(e) => setReasoning(e.target.value as Reasoning)}>
          <option value="low">Low</option>
          <option value="medium">Medium</option>
          <option value="high">High</option>
        </select>
        <button onClick={onCreate}>Create</button>
      </div>
      {error && <div className="error-line">{error}</div>}
      <div className="scroll-fill">
        {agents.map((agent) => (
          <div key={agent.id} className="agent-row">
            <span className={`status-dot status-${agent.status ?? statuses[agent.id]}`} />
            <span className="agent-name">{agent.name.trim() === '' ? 'New chat…' : agent.name}</span>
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
