// Providers config: base URL + API key. Inline edit via pencil button.

import { useEffect, useState } from 'react';
import { Pencil, X } from 'lucide-react';
import * as api from '../api';
import type { Provider } from '../types';

export function ProvidersPanel() {
  const [providers, setProviders] = useState<Provider[]>([]);
  const [name, setName] = useState('');
  const [baseUrl, setBaseUrl] = useState('');
  const [apiKey, setApiKey] = useState('');
  const [error, setError] = useState('');
  const [editingId, setEditingId] = useState<string | null>(null);
  const [editName, setEditName] = useState('');
  const [editBaseUrl, setEditBaseUrl] = useState('');
  const [editApiKey, setEditApiKey] = useState('');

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
      });
      setName('');
      setBaseUrl('');
      setApiKey('');
      reload();
    } catch (e) {
      setError(String(e));
    }
  };

  const startEdit = (provider: Provider) => {
    setEditingId(provider.id);
    setEditName(provider.name);
    setEditBaseUrl(provider.base_url);
    setEditApiKey(provider.api_key);
    setError('');
  };

  const cancelEdit = () => {
    setEditingId(null);
    setError('');
  };

  const saveEdit = async () => {
    if (editingId === null) {
      return;
    }
    if (editName.trim() === '' || editBaseUrl.trim() === '') {
      setError('Name and base URL are required');
      return;
    }
    try {
      await api.updateProvider(editingId, {
        name: editName.trim(),
        base_url: editBaseUrl.trim(),
        api_key: editApiKey.trim(),
      });
      cancelEdit();
      reload();
    } catch (e) {
      setError(String(e));
    }
  };

  const onDelete = async (id: string) => {
    await api.deleteProvider(id);
    if (editingId === id) {
      cancelEdit();
    }
    reload();
  };

  return (
    <div className="fill-column">
      <div className="agent-create">
        <input placeholder="Name" value={name} onChange={(e) => setName(e.target.value)} />
        <input placeholder="Base URL (https://…/v1)" value={baseUrl} onChange={(e) => setBaseUrl(e.target.value)} />
        <input placeholder="API key" value={apiKey} onChange={(e) => setApiKey(e.target.value)} />
        <button onClick={onCreate}>Add</button>
      </div>
      {error && <div className="error-line">{error}</div>}
      <div className="scroll-fill">
        {providers.map((provider) =>
          editingId === provider.id ? (
            <div key={provider.id} className="provider-row provider-edit">
              <input placeholder="Name" value={editName} onChange={(e) => setEditName(e.target.value)} />
              <input placeholder="Base URL" value={editBaseUrl} onChange={(e) => setEditBaseUrl(e.target.value)} />
              <input placeholder="API key" value={editApiKey} onChange={(e) => setEditApiKey(e.target.value)} />
              <div className="provider-edit-actions">
                <button className="panel-btn" title="Save" onClick={saveEdit}>Save</button>
                <button className="panel-btn panel-btn-close" title="Cancel" onClick={cancelEdit}>
                  <X size={12} strokeWidth={2.2} />
                </button>
              </div>
            </div>
          ) : (
            <div key={provider.id} className="provider-row">
              <span className="agent-name">{provider.name}</span>
              <span className="provider-url">{provider.base_url}</span>
              <span className="provider-key">{provider.api_key === '' ? '—' : provider.api_key}</span>
              <button className="panel-btn" title="Edit provider" onClick={() => startEdit(provider)}>
                <Pencil size={12} strokeWidth={2.2} />
              </button>
              <button className="panel-btn panel-btn-close" title="Delete provider" onClick={() => onDelete(provider.id)}>
                <X size={12} strokeWidth={2.2} />
              </button>
            </div>
          ),
        )}
        {providers.length === 0 && <div className="empty-hint">No providers — add base URL + API key above</div>}
      </div>
    </div>
  );
}
