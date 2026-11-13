import { useEffect, useMemo, useState } from 'react';
import { Loader2, Plus, RefreshCw, Save, Trash2, X } from 'lucide-react';
import { api } from '../api/client';
import type { Provider, UpdateProviderRequest } from '../types';

export interface SettingsModalProps {
  providers: Provider[];
  onClose: () => void;
  onProvidersChanged: () => Promise<void> | void;
}

const DEFAULT_BASE_URL_PLACEHOLDER = 'https://api.openai.com/v1';

function mergeUniqueModels(fetched: string[], selected: string[]): string[] {
  const seen = new Set<string>();
  const combined: string[] = [];

  for (const id of fetched) {
    if (!seen.has(id)) {
      seen.add(id);
      combined.push(id);
    }
  }
  for (const id of selected) {
    if (!seen.has(id)) {
      seen.add(id);
      combined.push(id);
    }
  }
  return combined;
}

interface ProviderEditorPaneProps {
  activeProvider: Provider | null;
  providers: Provider[];
  busy: boolean;
  setBusy: (busy: boolean) => void;
  onSelectProviderId: (id: string | null) => void;
  onSetCreating: (creating: boolean) => void;
  onProvidersChanged: () => Promise<void> | void;
}

function ProviderEditorPane({
  activeProvider,
  providers,
  busy,
  setBusy,
  onSelectProviderId,
  onSetCreating,
  onProvidersChanged,
}: ProviderEditorPaneProps) {
  const [name, setName] = useState(() => activeProvider?.name ?? '');
  const [baseUrl, setBaseUrl] = useState(() => activeProvider?.base_url ?? '');
  const [apiKey, setApiKey] = useState('');

  const [fetchedModels, setFetchedModels] = useState<string[]>([]);
  const [checkedModels, setCheckedModels] = useState<string[]>(
    () => activeProvider?.selected_models ?? [],
  );
  const [modelSearch, setModelSearch] = useState('');

  const [savingProvider, setSavingProvider] = useState(false);
  const [deletingProvider, setDeletingProvider] = useState(false);
  const [fetchingModels, setFetchingModels] = useState(false);
  const [savingModels, setSavingModels] = useState(false);

  const [statusMessage, setStatusMessage] = useState<string | null>(null);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);

  const displayedModels = useMemo(
    () => mergeUniqueModels(fetchedModels, checkedModels),
    [fetchedModels, checkedModels],
  );

  const filteredModels = useMemo(() => {
    const query = modelSearch.trim().toLowerCase();
    if (!query) return displayedModels;
    return displayedModels.filter((m) => m.toLowerCase().includes(query));
  }, [displayedModels, modelSearch]);

  const checkedSet = useMemo(() => new Set(checkedModels), [checkedModels]);

  const handleSaveProvider = async (event: React.FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    setStatusMessage(null);
    setErrorMessage(null);

    const trimmedName = name.trim();
    const trimmedUrl = baseUrl.trim();
    const trimmedKey = apiKey.trim();

    if (!trimmedName) {
      setErrorMessage('Provider name is required.');
      return;
    }
    if (!trimmedUrl) {
      setErrorMessage('Base URL is required.');
      return;
    }
    if (!activeProvider && !trimmedKey) {
      setErrorMessage('API key is required for a new provider.');
      return;
    }

    setSavingProvider(true);
    setBusy(true);
    try {
      if (!activeProvider) {
        const created = await api.createProvider({
          name: trimmedName,
          base_url: trimmedUrl,
          api_key: trimmedKey,
        });
        await onProvidersChanged();
        onSetCreating(false);
        onSelectProviderId(created.id);
      } else {
        const patch: UpdateProviderRequest = {
          name: trimmedName,
          base_url: trimmedUrl,
        };
        if (trimmedKey) {
          patch.api_key = trimmedKey;
        }
        await api.updateProvider(activeProvider.id, patch);
        await onProvidersChanged();
        setApiKey('');
        setStatusMessage('Provider updated.');
      }
    } catch (err) {
      setErrorMessage(err instanceof Error ? err.message : 'Failed to save provider.');
    } finally {
      setSavingProvider(false);
      setBusy(false);
    }
  };

  const handleDeleteProvider = async () => {
    if (!activeProvider) return;
    setStatusMessage(null);
    setErrorMessage(null);
    setDeletingProvider(true);
    setBusy(true);
    try {
      const deletedId = activeProvider.id;
      await api.deleteProvider(deletedId);
      const remaining = providers.filter((p) => p.id !== deletedId);
      if (remaining.length > 0) {
        onSelectProviderId(remaining[0].id);
        onSetCreating(false);
      } else {
        onSelectProviderId(null);
        onSetCreating(true);
      }
      await onProvidersChanged();
    } catch (err) {
      setErrorMessage(err instanceof Error ? err.message : 'Failed to delete provider.');
    } finally {
      setDeletingProvider(false);
      setBusy(false);
    }
  };

  const handleFetchModels = async () => {
    if (!activeProvider) return;
    setStatusMessage(null);
    setErrorMessage(null);
    setFetchingModels(true);
    setBusy(true);
    try {
      const res = await api.fetchProviderModels(activeProvider.id);
      setFetchedModels(res.models);
      setStatusMessage(`Fetched ${res.models.length} models.`);
    } catch (err) {
      setErrorMessage(err instanceof Error ? err.message : 'Failed to fetch models.');
    } finally {
      setFetchingModels(false);
      setBusy(false);
    }
  };

  const toggleModel = (modelId: string) => {
    setCheckedModels((prev) => {
      if (prev.includes(modelId)) {
        return prev.filter((id) => id !== modelId);
      }
      return [...prev, modelId];
    });
  };

  const handleSelectAll = () => {
    setCheckedModels((prev) => {
      const next = new Set(prev);
      for (const id of filteredModels) {
        next.add(id);
      }
      return Array.from(next);
    });
  };

  const handleClearModels = () => {
    if (!modelSearch.trim()) {
      setCheckedModels([]);
      return;
    }
    const visibleSet = new Set(filteredModels);
    setCheckedModels((prev) => prev.filter((id) => !visibleSet.has(id)));
  };

  const handleSaveModels = async () => {
    if (!activeProvider) return;
    setStatusMessage(null);
    setErrorMessage(null);
    setSavingModels(true);
    setBusy(true);
    try {
      const res = await api.saveProviderModels(activeProvider.id, checkedModels);
      setCheckedModels(res.selected_models);
      await onProvidersChanged();
      setStatusMessage(`Saved ${res.selected_models.length} selected models.`);
    } catch (err) {
      setErrorMessage(err instanceof Error ? err.message : 'Failed to save models.');
    } finally {
      setSavingModels(false);
      setBusy(false);
    }
  };

  return (
    <div className="settings-editor-pane">
      <form className="settings-section" onSubmit={handleSaveProvider}>
        <h3 className="settings-section-title">
          {activeProvider ? 'Edit Provider' : 'New Provider'}
        </h3>

        <div className="form-group">
          <label className="form-label" htmlFor="provider-name-input">
            Name
          </label>
          <input
            id="provider-name-input"
            type="text"
            className="form-input"
            value={name}
            onChange={(e) => setName(e.target.value)}
            placeholder="OpenAI"
          />
        </div>

        <div className="form-group">
          <label className="form-label" htmlFor="provider-url-input">
            Base URL
          </label>
          <input
            id="provider-url-input"
            type="text"
            className="form-input"
            value={baseUrl}
            onChange={(e) => setBaseUrl(e.target.value)}
            placeholder={DEFAULT_BASE_URL_PLACEHOLDER}
          />
        </div>

        <div className="form-group">
          <label className="form-label" htmlFor="provider-key-input">
            API Key
          </label>
          <input
            id="provider-key-input"
            type="password"
            className="form-input"
            value={apiKey}
            onChange={(e) => setApiKey(e.target.value)}
            placeholder={
              activeProvider?.has_api_key
                ? `Stored: ${activeProvider.api_key_masked} (leave blank to keep)`
                : 'sk-...'
            }
            autoComplete="off"
          />
          {activeProvider?.has_api_key && (
            <span className="form-hint">
              Current key: {activeProvider.api_key_masked}. Leave blank to keep existing key.
            </span>
          )}
        </div>

        <div className="form-actions">
          <button type="submit" className="btn btn-primary" disabled={busy}>
            {savingProvider ? (
              <Loader2 size={14} className="animate-spin" aria-hidden="true" />
            ) : (
              <Save size={14} aria-hidden="true" />
            )}
            <span>Save Provider</span>
          </button>

          {activeProvider && (
            <button
              type="button"
              className="btn btn-danger"
              onClick={handleDeleteProvider}
              disabled={busy}
            >
              {deletingProvider ? (
                <Loader2 size={14} className="animate-spin" aria-hidden="true" />
              ) : (
                <Trash2 size={14} aria-hidden="true" />
              )}
              <span>Delete Provider</span>
            </button>
          )}
        </div>
      </form>

      {activeProvider && (
        <div className="models-section">
          <h3 className="settings-section-title">
            Models ({checkedModels.length} selected)
          </h3>

          <div className="models-toolbar">
            <button
              type="button"
              className="btn btn-secondary"
              onClick={handleFetchModels}
              disabled={busy}
            >
              <RefreshCw
                size={14}
                className={fetchingModels ? 'animate-spin' : undefined}
                aria-hidden="true"
              />
              <span>Fetch Models</span>
            </button>

            <input
              type="text"
              className="form-input models-search"
              value={modelSearch}
              onChange={(e) => setModelSearch(e.target.value)}
              placeholder="Search models..."
              aria-label="Filter models"
            />

            <button
              type="button"
              className="btn btn-secondary"
              onClick={handleSelectAll}
              disabled={filteredModels.length === 0 || busy}
            >
              Select All
            </button>

            <button
              type="button"
              className="btn btn-secondary"
              onClick={handleClearModels}
              disabled={checkedModels.length === 0 || busy}
            >
              Clear
            </button>
          </div>

          <div className="models-checklist">
            {filteredModels.length === 0 ? (
              <div className="chat-list-empty">
                {displayedModels.length === 0
                  ? 'Click "Fetch Models" to load available models from this provider.'
                  : 'No models match your search.'}
              </div>
            ) : (
              filteredModels.map((modelId) => {
                const isChecked = checkedSet.has(modelId);
                return (
                  <label key={modelId} className="model-check-item">
                    <input
                      type="checkbox"
                      checked={isChecked}
                      onChange={() => toggleModel(modelId)}
                    />
                    <span className="model-check-id" title={modelId}>
                      {modelId}
                    </span>
                  </label>
                );
              })
            )}
          </div>

          <div className="form-actions">
            <button
              type="button"
              className="btn btn-primary"
              onClick={handleSaveModels}
              disabled={busy}
            >
              {savingModels ? (
                <Loader2 size={14} className="animate-spin" aria-hidden="true" />
              ) : (
                <Save size={14} aria-hidden="true" />
              )}
              <span>Save Models</span>
            </button>
          </div>
        </div>
      )}

      {statusMessage && <div className="settings-status">{statusMessage}</div>}
      {errorMessage && <div className="settings-error">{errorMessage}</div>}
    </div>
  );
}

export function SettingsModal({
  providers,
  onClose,
  onProvidersChanged,
}: SettingsModalProps) {
  const [selectedId, setSelectedId] = useState<string | null>(() => providers[0]?.id ?? null);
  const [isCreating, setIsCreating] = useState<boolean>(() => providers.length === 0);
  const [busy, setBusy] = useState(false);

  const activeProvider = useMemo(() => {
    if (isCreating) return null;
    if (selectedId) {
      const found = providers.find((p) => p.id === selectedId);
      if (found) return found;
    }
    return providers[0] ?? null;
  }, [isCreating, providers, selectedId]);

  useEffect(() => {
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        onClose();
      }
    };
    document.addEventListener('keydown', handleKeyDown);
    return () => {
      document.removeEventListener('keydown', handleKeyDown);
    };
  }, [onClose]);

  return (
    <div
      className="modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-labelledby="settings-modal-title"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) {
          onClose();
        }
      }}
    >
      <div className="settings-modal">
        <div className="modal-header">
          <h2 id="settings-modal-title" className="modal-title">
            Provider Settings
          </h2>
          <button
            type="button"
            className="icon-btn"
            onClick={onClose}
            aria-label="Close settings"
            title="Close"
          >
            <X size={18} aria-hidden="true" />
          </button>
        </div>

        <div className="settings-body">
          <div className="settings-providers-pane">
            <button
              type="button"
              className="btn btn-secondary"
              onClick={() => {
                setIsCreating(true);
                setSelectedId(null);
              }}
              disabled={busy}
            >
              <Plus size={15} aria-hidden="true" />
              <span>Add Provider</span>
            </button>

            <div className="provider-list">
              {providers.length === 0 ? (
                <div className="chat-list-empty">No providers added yet</div>
              ) : (
                providers.map((provider) => {
                  const isActive = !isCreating && provider.id === activeProvider?.id;
                  return (
                    <button
                      key={provider.id}
                      type="button"
                      className={`provider-item${isActive ? ' active' : ''}`}
                      onClick={() => {
                        setIsCreating(false);
                        setSelectedId(provider.id);
                      }}
                    >
                      <span className="provider-item-name">{provider.name}</span>
                      <span className="provider-item-meta">
                        {provider.selected_models.length} models · {provider.base_url}
                      </span>
                    </button>
                  );
                })
              )}
            </div>
          </div>

          <ProviderEditorPane
            key={activeProvider?.id ?? 'new'}
            activeProvider={activeProvider}
            providers={providers}
            busy={busy}
            setBusy={setBusy}
            onSelectProviderId={setSelectedId}
            onSetCreating={setIsCreating}
            onProvidersChanged={onProvidersChanged}
          />
        </div>
      </div>
    </div>
  );
}
