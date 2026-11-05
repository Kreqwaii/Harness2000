// Providers config: base URL + API key + default model.

import { useEffect, useState } from 'react';
import { X } from 'lucide-react';
import * as api from '../api';
import type { Provider } from '../types';

const MASK = '••••••••';

export function ProvidersPanel() {
  const [providers, setProviders] = useState<Provider[]>([]);
  const [name, setName] = useState('');
  const [baseUrl, setBaseUrl] = useState('');
  const [apiKey, setApiKey] = useState('');
  const [defaultModel, setDefaultModel] = useState('');
  const [error, setError] = useState('');

  const reload = () => {
    api.listProviders().then(setProviders).catch((e) => setError(String(e)));
  };

  useEffect(reload, []);

  const onCreate = async () => {
    setError('');
    if (name.trim() === '' || baseUrl.trim() === '') {
      setError('Name and base URL are required');
      return;
    }
    try {
      await api.createProvider({
        name: name.trim(),
        base_url: baseUrl.trim(),
        api_key: apiKey.trim(),
        default_model: defaultModel.trim() || 'default',
      });
      setName('');
      setBaseUrl('');
      setApiKey('');
      setDefaultModel('');
      reload();
    } catch (e) {
      setError(String(e));
    }
  };

  const onDelete = async (id: string) => {
    await api.deleteProvider(id);
    reload();
  };

  return (
    <div className="fill-column">
      <div className="agent-create">
        <input placeholder="Name" value={name} onChange={(e) => setName(e.target.value)} />
        <input placeholder="Base URL (https://…/v1)" value={baseUrl} onChange={(e) => setBaseUrl(e.target.value)} />
        <input placeholder="API key" type="password" value={apiKey} onChange={(e) => setApiKey(e.target.value)} />
        <input placeholder="Default model" value={defaultModel} onChange={(e) => setDefaultModel(e.target.value)} />
        <button onClick={onCreate}>Add</button>
      </div>
      {error && <div className="error-line">{error}</div>}
      <div className="scroll-fill">
        {providers.map((provider) => (
          <div key={provider.id} className="provider-row">
            <span className="agent-name">{provider.name}</span>
            <span className="provider-url">{provider.base_url}</span>
            <span className="agent-model">{provider.default_model}</span>
            <span className="provider-key" title={provider.api_key}>
              {provider.api_key === '' ? '—' : MASK}
            </span>
            <button className="panel-btn panel-btn-close" title="Delete provider" onClick={() => onDelete(provider.id)}>
              <X size={12} strokeWidth={2.2} />
            </button>
          </div>
        ))}
        {providers.length === 0 && <div className="empty-hint">No providers — add base URL + API key above</div>}
      </div>
    </div>
  );
}
