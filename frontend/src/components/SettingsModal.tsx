import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Loader2, Plus, RefreshCw, Save, Trash2, X } from 'lucide-react';
import { api } from '../api/client';
import {
  bumpNotificationSoundCache,
  getBrowserNotificationPermission,
  playBrowserCompletionSound,
  requestBrowserNotificationPermission,
  shouldUseBrowserNotifications,
  showBrowserCompletionNotification,
  type BrowserNotificationPermission,
} from '../utils/notifications';
import { harnessActions, useStoreSelector } from '../state/store';
import { TunnelSettingsPane } from './TunnelSettingsPane';
import { ConfirmModal } from './ConfirmModal';
import type {
  McpServerDto,
  McpTransport,
  Provider,
  SaveMcpServerInput,
  SystemSettings,
  UpdateProviderRequest,
} from '../types';

export interface SettingsModalProps {
  providers: Provider[];
  onClose: () => void;
  onProvidersChanged: () => Promise<void> | void;
  isRemote?: boolean;
  onLockRemote?: () => void;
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
  const [confirmDeleteOpen, setConfirmDeleteOpen] = useState(false);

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
              onClick={() => setConfirmDeleteOpen(true)}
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

      <ConfirmModal
        open={confirmDeleteOpen && activeProvider !== null}
        title="Delete provider"
        targetName={activeProvider?.name}
        description="This provider and its saved configuration will be removed."
        confirmLabel="Delete"
        onCancel={() => setConfirmDeleteOpen(false)}
        onConfirm={() => {
          setConfirmDeleteOpen(false);
          void handleDeleteProvider();
        }}
      />
    </div>
  );
}

function formatKeyValueLines(record: Record<string, string> | undefined, sep: string): string {
  if (!record) return '';
  return Object.entries(record)
    .map(([k, v]) => `${k}${sep}${v}`)
    .join('\n');
}

function parseKeyValueLines(
  raw: string,
  sep: '=' | ':',
  label: string,
): { ok: true; value: Record<string, string> } | { ok: false; error: string } {
  const result: Record<string, string> = {};
  const lines = raw.split(/\r?\n/);
  for (const line of lines) {
    const trimmed = line.trim();
    if (!trimmed) continue;
    const idx = trimmed.indexOf(sep);
    if (idx <= 0) {
      const expected = sep === '=' ? 'KEY=VALUE' : 'Key: Value';
      return { ok: false, error: `Invalid ${label} line (expected ${expected}): ${trimmed}` };
    }
    const key = trimmed.slice(0, idx).trim();
    const val = trimmed.slice(idx + 1).trim();
    if (!key) {
      return { ok: false, error: `Empty ${label} key in line: ${trimmed}` };
    }
    result[key] = val;
  }
  return { ok: true, value: result };
}

function parseArgsLines(raw: string): string[] {
  return raw
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line.length > 0);
}

interface McpServerEditorPaneProps {
  activeServer: McpServerDto | null;
  servers: McpServerDto[];
  busy: boolean;
  setBusy: (busy: boolean) => void;
  onSelectServerId: (id: string | null) => void;
  onSetCreating: (creating: boolean) => void;
  onServersUpdated: (updater: (prev: McpServerDto[]) => McpServerDto[]) => void;
}

function McpServerEditorPane({
  activeServer,
  servers,
  busy,
  setBusy,
  onSelectServerId,
  onSetCreating,
  onServersUpdated,
}: McpServerEditorPaneProps) {
  const [name, setName] = useState(() => activeServer?.name ?? '');
  const [enabled, setEnabled] = useState(() => activeServer?.enabled ?? true);
  const [transport, setTransport] = useState<McpTransport>(
    () => activeServer?.transport ?? 'stdio',
  );
  const [command, setCommand] = useState(() => activeServer?.command ?? '');
  const [argsText, setArgsText] = useState(() => (activeServer?.args ?? []).join('\n'));
  const [cwd, setCwd] = useState(() => activeServer?.cwd ?? '');
  const [envText, setEnvText] = useState(() => formatKeyValueLines(activeServer?.env, '='));
  const [url, setUrl] = useState(() => activeServer?.url ?? '');
  const [headersText, setHeadersText] = useState(() =>
    formatKeyValueLines(activeServer?.headers, ': '),
  );

  const [saving, setSaving] = useState(false);
  const [reconnecting, setReconnecting] = useState(false);
  const [deleting, setDeleting] = useState(false);
  const [statusMessage, setStatusMessage] = useState<string | null>(null);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);
  const [confirmDeleteOpen, setConfirmDeleteOpen] = useState(false);

  const syncFromDto = (dto: McpServerDto) => {
    setName(dto.name);
    setEnabled(dto.enabled);
    setTransport(dto.transport);
    setCommand(dto.command);
    setArgsText(dto.args.join('\n'));
    setCwd(dto.cwd);
    setEnvText(formatKeyValueLines(dto.env, '='));
    setUrl(dto.url);
    setHeadersText(formatKeyValueLines(dto.headers, ': '));
  };

  const handleSave = async (event: React.FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    setStatusMessage(null);
    setErrorMessage(null);

    const trimmedName = name.trim();
    if (!trimmedName) {
      setErrorMessage('Server name is required.');
      return;
    }

    const trimmedCommand = command.trim();
    const trimmedUrl = url.trim();
    if (transport === 'stdio' && !trimmedCommand) {
      setErrorMessage('Command is required for Stdio transport.');
      return;
    }
    if (transport === 'http' && !trimmedUrl) {
      setErrorMessage('Server URL is required for HTTP transport.');
      return;
    }

    const parsedEnv = parseKeyValueLines(envText, '=', 'environment');
    if (!parsedEnv.ok) {
      setErrorMessage(parsedEnv.error);
      return;
    }

    const parsedHeaders = parseKeyValueLines(headersText, ':', 'header');
    if (!parsedHeaders.ok) {
      setErrorMessage(parsedHeaders.error);
      return;
    }

    const input: SaveMcpServerInput = {
      name: trimmedName,
      transport,
      enabled,
      command: trimmedCommand,
      args: parseArgsLines(argsText),
      env: parsedEnv.value,
      cwd: cwd.trim(),
      url: trimmedUrl,
      headers: parsedHeaders.value,
    };

    setSaving(true);
    setBusy(true);
    try {
      if (!activeServer) {
        const created = await api.createMcpServer(input);
        onServersUpdated((prev) => [...prev, created]);
        onSetCreating(false);
        onSelectServerId(created.id);
      } else {
        const updated = await api.updateMcpServer(activeServer.id, input);
        onServersUpdated((prev) => prev.map((s) => (s.id === updated.id ? updated : s)));
        syncFromDto(updated);
        setStatusMessage(
          updated.status === 'connected'
            ? `Saved and connected (${updated.tools.length} tools).`
            : 'Server saved.',
        );
      }
    } catch (err) {
      setErrorMessage(err instanceof Error ? err.message : 'Failed to save MCP server.');
    } finally {
      setSaving(false);
      setBusy(false);
    }
  };

  const handleReconnect = async () => {
    if (!activeServer) return;
    setStatusMessage(null);
    setErrorMessage(null);
    setReconnecting(true);
    setBusy(true);
    try {
      const updated = await api.reconnectMcpServer(activeServer.id);
      onServersUpdated((prev) => prev.map((s) => (s.id === updated.id ? updated : s)));
      syncFromDto(updated);
      if (updated.status === 'connected') {
        setStatusMessage(`Connected (${updated.tools.length} tools).`);
      } else if (!updated.enabled) {
        setStatusMessage('Server is disabled.');
      } else {
        setStatusMessage(`Status: ${updated.status}`);
      }
    } catch (err) {
      setErrorMessage(err instanceof Error ? err.message : 'Failed to reconnect MCP server.');
    } finally {
      setReconnecting(false);
      setBusy(false);
    }
  };

  const handleDelete = async () => {
    if (!activeServer) return;
    setStatusMessage(null);
    setErrorMessage(null);
    setDeleting(true);
    setBusy(true);
    try {
      const deletedId = activeServer.id;
      await api.deleteMcpServer(deletedId);
      const remaining = servers.filter((s) => s.id !== deletedId);
      onServersUpdated(() => remaining);
      if (remaining.length > 0) {
        onSelectServerId(remaining[0].id);
        onSetCreating(false);
      } else {
        onSelectServerId(null);
        onSetCreating(true);
      }
    } catch (err) {
      setErrorMessage(err instanceof Error ? err.message : 'Failed to delete MCP server.');
    } finally {
      setDeleting(false);
      setBusy(false);
    }
  };

  const tools = activeServer?.tools ?? [];

  return (
    <div className="settings-editor-pane">
      <form className="settings-section" onSubmit={handleSave}>
        <h3 className="settings-section-title">
          {activeServer ? 'Edit MCP Server' : 'New MCP Server'}
        </h3>

        <div className="mcp-top-row">
          <div className="form-group mcp-name-field">
            <label className="form-label" htmlFor="mcp-name-input">
              Name
            </label>
            <input
              id="mcp-name-input"
              type="text"
              className="form-input"
              value={name}
              onChange={(e) => setName(e.target.value)}
              placeholder="filesystem"
            />
          </div>

          <label className="mcp-enabled-toggle" htmlFor="mcp-enabled-checkbox">
            <input
              id="mcp-enabled-checkbox"
              type="checkbox"
              checked={enabled}
              onChange={(e) => setEnabled(e.target.checked)}
            />
            <span>Enabled</span>
          </label>
        </div>

        <div className="form-group">
          <span className="form-label">Transport</span>
          <div className="mcp-segmented" role="group" aria-label="Transport">
            <button
              type="button"
              className={`mcp-segment-btn${transport === 'stdio' ? ' active' : ''}`}
              onClick={() => setTransport('stdio')}
            >
              Stdio
            </button>
            <button
              type="button"
              className={`mcp-segment-btn${transport === 'http' ? ' active' : ''}`}
              onClick={() => setTransport('http')}
            >
              HTTP
            </button>
          </div>
        </div>

        {transport === 'stdio' ? (
          <>
            <div className="form-group">
              <label className="form-label" htmlFor="mcp-command-input">
                Command
              </label>
              <input
                id="mcp-command-input"
                type="text"
                className="form-input"
                value={command}
                onChange={(e) => setCommand(e.target.value)}
                placeholder="npx, python, node, C:\path\server.exe"
              />
            </div>

            <div className="form-group">
              <label className="form-label" htmlFor="mcp-args-input">
                Arguments (one per line)
              </label>
              <textarea
                id="mcp-args-input"
                className="form-input form-textarea"
                rows={3}
                value={argsText}
                onChange={(e) => setArgsText(e.target.value)}
                placeholder="-y&#10;@modelcontextprotocol/server-filesystem&#10;C:\Projects"
              />
            </div>

            <div className="form-group">
              <label className="form-label" htmlFor="mcp-cwd-input">
                Working Directory (optional)
              </label>
              <input
                id="mcp-cwd-input"
                type="text"
                className="form-input"
                value={cwd}
                onChange={(e) => setCwd(e.target.value)}
                placeholder="C:\Users\..."
              />
            </div>

            <div className="form-group">
              <label className="form-label" htmlFor="mcp-env-input">
                Environment (optional, KEY=VALUE per line)
              </label>
              <textarea
                id="mcp-env-input"
                className="form-input form-textarea"
                rows={3}
                value={envText}
                onChange={(e) => setEnvText(e.target.value)}
                placeholder="API_TOKEN=secret"
              />
            </div>
          </>
        ) : (
          <>
            <div className="form-group">
              <label className="form-label" htmlFor="mcp-url-input">
                Server URL
              </label>
              <input
                id="mcp-url-input"
                type="text"
                className="form-input"
                value={url}
                onChange={(e) => setUrl(e.target.value)}
                placeholder="http://127.0.0.1:13337/mcp"
              />
            </div>

            <div className="form-group">
              <label className="form-label" htmlFor="mcp-headers-input">
                Headers (optional, Key: Value per line)
              </label>
              <textarea
                id="mcp-headers-input"
                className="form-input form-textarea"
                rows={3}
                value={headersText}
                onChange={(e) => setHeadersText(e.target.value)}
                placeholder="Authorization: Bearer ..."
              />
            </div>
          </>
        )}

        <div className="form-actions">
          <div className="form-actions-left">
            <button type="submit" className="btn btn-primary" disabled={busy}>
              {saving ? (
                <Loader2 size={14} className="animate-spin" aria-hidden="true" />
              ) : (
                <Save size={14} aria-hidden="true" />
              )}
              <span>Save</span>
            </button>

            {activeServer && (
              <button
                type="button"
                className="btn btn-secondary"
                onClick={handleReconnect}
                disabled={busy}
              >
                <RefreshCw
                  size={14}
                  className={reconnecting ? 'animate-spin' : undefined}
                  aria-hidden="true"
                />
                <span>Reconnect</span>
              </button>
            )}
          </div>

          {activeServer && (
            <button
              type="button"
              className="btn btn-danger"
              onClick={() => setConfirmDeleteOpen(true)}
              disabled={busy}
            >
              {deleting ? (
                <Loader2 size={14} className="animate-spin" aria-hidden="true" />
              ) : (
                <Trash2 size={14} aria-hidden="true" />
              )}
              <span>Delete</span>
            </button>
          )}
        </div>
      </form>

      {statusMessage && <div className="settings-status">{statusMessage}</div>}
      {errorMessage && <div className="settings-error">{errorMessage}</div>}
      {activeServer?.error && <div className="settings-error">{activeServer.error}</div>}

      {activeServer && (
        <div className="models-section">
          <h3 className="settings-section-title">Tools ({tools.length})</h3>
          <div className="mcp-tools-list">
            {tools.length === 0 ? (
              <div className="chat-list-empty">No tools discovered yet</div>
            ) : (
              tools.map((tool) => (
                <div key={tool.qualified_name} className="mcp-tool-item">
                  <div className="mcp-tool-header">
                    <span className="mcp-tool-name">{tool.original_name}</span>
                    {tool.read_only_hint && <span className="mcp-tool-badge">read-only</span>}
                  </div>
                  {tool.description && (
                    <div className="mcp-tool-desc">{tool.description}</div>
                  )}
                </div>
              ))
            )}
          </div>
        </div>
      )}

      <ConfirmModal
        open={confirmDeleteOpen && activeServer !== null}
        title="Delete MCP server"
        targetName={activeServer?.name}
        description="This MCP server configuration will be removed."
        confirmLabel="Delete"
        onCancel={() => setConfirmDeleteOpen(false)}
        onConfirm={() => {
          setConfirmDeleteOpen(false);
          void handleDelete();
        }}
      />
    </div>
  );
}

type SettingsTab = 'providers' | 'mcp' | 'remote' | 'general';

function GeneralSettingsPane({ isRemote = false }: { isRemote?: boolean }) {
  const systemUpdateStatus = useStoreSelector((s) => s.systemUpdateStatus);
  const [settings, setSettings] = useState<SystemSettings | null>(null);
  const [draftLimit, setDraftLimit] = useState('8');
  const [draftVolume, setDraftVolume] = useState(75);
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [savingNotify, setSavingNotify] = useState(false);
  const [savingUsageGuard, setSavingUsageGuard] = useState(false);
  const [uploadingSound, setUploadingSound] = useState(false);
  const [testingNotify, setTestingNotify] = useState(false);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);
  const [statusMessage, setStatusMessage] = useState<string | null>(null);
  const [notifyError, setNotifyError] = useState<string | null>(null);
  const [usageGuardError, setUsageGuardError] = useState<string | null>(null);
  const [browserPermission, setBrowserPermission] = useState<BrowserNotificationPermission>(() =>
    getBrowserNotificationPermission(),
  );
  const savedTimerRef = useRef<number | null>(null);
  const soundFileInputRef = useRef<HTMLInputElement | null>(null);

  const scheduleClearStatus = useCallback(() => {
    if (savedTimerRef.current !== null) {
      window.clearTimeout(savedTimerRef.current);
    }
    savedTimerRef.current = window.setTimeout(() => {
      savedTimerRef.current = null;
      setStatusMessage(null);
    }, 2500);
  }, []);

  useEffect(() => {
    const controller = new AbortController();
    void api
      .getSystemSettings(controller.signal)
      .then((res) => {
        if (controller.signal.aborted) return;
        setSettings(res);
        setDraftLimit(String(res.max_concurrent_subagents));
        setDraftVolume(res.completion_sound_volume ?? 75);
        setErrorMessage(null);
        setLoading(false);
      })
      .catch((err: unknown) => {
        if (controller.signal.aborted) return;
        setErrorMessage(err instanceof Error ? err.message : 'Failed to load settings.');
        setLoading(false);
      });
    return () => {
      controller.abort();
      if (savedTimerRef.current !== null) {
        window.clearTimeout(savedTimerRef.current);
      }
    };
  }, []);

  const minLimit = settings?.min_concurrent_subagents ?? 1;
  const maxLimit = settings?.max_concurrent_subagents_limit ?? 256;
  const defaultLimit = settings?.default_max_concurrent_subagents ?? 8;
  const currentSaved = settings?.max_concurrent_subagents ?? defaultLimit;
  const notificationsEnabled = settings?.completion_notifications_enabled ?? true;
  const soundEnabled = settings?.completion_sound_enabled ?? true;
  const savedVolume = settings?.completion_sound_volume ?? 75;
  const customSoundName = settings?.completion_sound_name ?? null;
  const usageGuardEnabled = settings?.usage_guard_enabled ?? false;
  const useBrowserNotify = isRemote || shouldUseBrowserNotifications();

  const handleToggleUsageGuard = useCallback(async (enabled: boolean) => {
    setUsageGuardError(null);
    setSavingUsageGuard(true);
    setSettings((prev) => (prev ? { ...prev, usage_guard_enabled: enabled } : prev));
    try {
      const updated = await api.updateSystemSettings({ usage_guard_enabled: enabled });
      setSettings(updated);
      void harnessActions.loadUsageStatus();
    } catch (err) {
      setUsageGuardError(
        err instanceof Error ? err.message : 'Failed to save Usage Guard setting.',
      );
      try {
        const fresh = await api.getSystemSettings();
        setSettings(fresh);
      } catch {
        // Keep inline error visible if refresh also fails.
      }
    } finally {
      setSavingUsageGuard(false);
    }
  }, []);

  const commitNotificationSettings = useCallback(
    async (patch: {
      completion_notifications_enabled?: boolean;
      completion_sound_enabled?: boolean;
      completion_sound_volume?: number;
    }) => {
      setNotifyError(null);
      setSavingNotify(true);
      if (patch.completion_notifications_enabled && useBrowserNotify) {
        const perm = await requestBrowserNotificationPermission();
        setBrowserPermission(perm);
      }
      setSettings((prev) => (prev ? { ...prev, ...patch } : prev));
      if (patch.completion_sound_volume !== undefined) {
        setDraftVolume(patch.completion_sound_volume);
      }
      try {
        const updated = await api.updateSystemSettings(patch);
        setSettings(updated);
        setDraftVolume(updated.completion_sound_volume ?? 75);
      } catch (err) {
        setNotifyError(err instanceof Error ? err.message : 'Failed to save notification setting.');
        try {
          const fresh = await api.getSystemSettings();
          setSettings(fresh);
          setDraftVolume(fresh.completion_sound_volume ?? 75);
        } catch {
          // Keep inline error visible if refresh also fails.
        }
      } finally {
        setSavingNotify(false);
      }
    },
    [useBrowserNotify],
  );

  const handleUploadSoundFile = useCallback(async (file: File) => {
    setNotifyError(null);
    setUploadingSound(true);
    try {
      const updated = await api.uploadNotificationSound(file);
      bumpNotificationSoundCache();
      setSettings(updated);
      setDraftVolume(updated.completion_sound_volume ?? 75);
    } catch (err) {
      setNotifyError(err instanceof Error ? err.message : 'Failed to upload custom sound.');
    } finally {
      setUploadingSound(false);
      if (soundFileInputRef.current) {
        soundFileInputRef.current.value = '';
      }
    }
  }, []);

  const handleResetSoundFile = useCallback(async () => {
    setNotifyError(null);
    setUploadingSound(true);
    try {
      const updated = await api.deleteNotificationSound();
      bumpNotificationSoundCache();
      setSettings(updated);
      setDraftVolume(updated.completion_sound_volume ?? 75);
    } catch (err) {
      setNotifyError(err instanceof Error ? err.message : 'Failed to reset custom sound.');
    } finally {
      setUploadingSound(false);
    }
  }, []);

  const handleRequestBrowserPermission = useCallback(async () => {
    setNotifyError(null);
    const perm = await requestBrowserNotificationPermission();
    setBrowserPermission(perm);
    if (perm === 'denied') {
      setNotifyError('Notifications are blocked in this browser. Allow them in site settings.');
    }
  }, []);

  const handleTestNotification = useCallback(async () => {
    setNotifyError(null);
    setTestingNotify(true);
    try {
      if (useBrowserNotify) {
        if (notificationsEnabled) {
          const perm = await requestBrowserNotificationPermission();
          setBrowserPermission(perm);
          if (perm === 'granted') {
            await showBrowserCompletionNotification({
              chat_id: '',
              root_chat_id: null,
              is_side_chat: false,
              title: 'Harness2000',
              preview: 'Completion notifications are ready.',
              is_error: false,
              notify: true,
              play_sound: false,
              sound_volume: draftVolume,
            });
          } else if (perm === 'denied') {
            setNotifyError('Notifications are blocked in this browser. Allow them in site settings.');
          }
        }
        if (soundEnabled && draftVolume > 0) {
          await playBrowserCompletionSound(draftVolume);
        }
      } else {
        await api.testCompletionNotification();
      }
    } catch (err) {
      setNotifyError(err instanceof Error ? err.message : 'Failed to send test notification.');
    } finally {
      setTestingNotify(false);
    }
  }, [draftVolume, notificationsEnabled, soundEnabled, useBrowserNotify]);

  const commitLimit = useCallback(
    async (nextValue: number) => {
      setErrorMessage(null);
      setStatusMessage(null);
      if (!Number.isInteger(nextValue) || nextValue < minLimit || nextValue > maxLimit) {
        setErrorMessage(`Enter a whole number between ${minLimit} and ${maxLimit}.`);
        return;
      }
      setSaving(true);
      try {
        const updated = await api.updateSystemSettings({
          max_concurrent_subagents: nextValue,
        });
        setSettings(updated);
        setDraftLimit(String(updated.max_concurrent_subagents));
        setStatusMessage('Saved.');
        scheduleClearStatus();
      } catch (err) {
        setErrorMessage(err instanceof Error ? err.message : 'Failed to save settings.');
      } finally {
        setSaving(false);
      }
    },
    [maxLimit, minLimit, scheduleClearStatus],
  );

  const handleSubmit = (event: React.FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    const parsed = Number(draftLimit.trim());
    void commitLimit(parsed);
  };

  const parsedDraft = Number(draftLimit.trim());
  const isDirty =
    draftLimit.trim() !== String(currentSaved) ||
    !Number.isInteger(parsedDraft) ||
    parsedDraft !== currentSaved;

  return (
    <div className="settings-body settings-body-single">
      <div className="settings-editor-pane settings-general-pane">
        <div className="settings-section">
          <h3 className="settings-section-title">Subagents</h3>
          <form className="settings-system-row settings-system-row-static" onSubmit={handleSubmit}>
            <div className="settings-system-row-text">
              <label
                className="settings-system-row-title"
                htmlFor="max-concurrent-subagents-input"
              >
                Max parallel subagents
              </label>
              <span className="settings-system-row-desc">
                Concurrent subagent LLM requests (default {defaultLimit}). Editable in{' '}
                <code>config/settings.json</code>.
              </span>
              {errorMessage && <span className="settings-inline-error">{errorMessage}</span>}
              {statusMessage && <span className="settings-inline-status">{statusMessage}</span>}
            </div>
            <div className="settings-number-control">
              <input
                id="max-concurrent-subagents-input"
                type="number"
                className="settings-number-input"
                min={minLimit}
                max={maxLimit}
                step={1}
                value={draftLimit}
                disabled={loading || saving}
                onChange={(e) => {
                  setDraftLimit(e.target.value);
                  setErrorMessage(null);
                  setStatusMessage(null);
                }}
              />
              {currentSaved !== defaultLimit && (
                <button
                  type="button"
                  className="btn btn-secondary settings-compact-btn"
                  disabled={loading || saving}
                  onClick={() => void commitLimit(defaultLimit)}
                  title={`Reset to default (${defaultLimit})`}
                >
                  Reset
                </button>
              )}
              <button
                type="submit"
                className="btn btn-primary settings-compact-btn"
                disabled={loading || saving || !isDirty}
              >
                {saving ? <Loader2 size={13} className="spin" aria-hidden="true" /> : 'Save'}
              </button>
            </div>
          </form>
        </div>

        <div className="settings-section">
          <div className="settings-section-header">
            <h3 className="settings-section-title">Notifications</h3>
            <button
              type="button"
              className="btn btn-secondary settings-compact-btn"
              disabled={
                loading ||
                savingNotify ||
                uploadingSound ||
                testingNotify ||
                (!notificationsEnabled && (!soundEnabled || draftVolume === 0))
              }
              onClick={() => void handleTestNotification()}
            >
              {testingNotify ? <Loader2 size={13} className="spin" aria-hidden="true" /> : 'Test'}
            </button>
          </div>
          <label className="settings-system-row" htmlFor="completion-notifications-checkbox">
            <div className="settings-system-row-text">
              <span className="settings-system-row-title">
                {useBrowserNotify ? 'Browser notifications' : 'Windows notifications'}
              </span>
              <span className="settings-system-row-desc">
                {useBrowserNotify
                  ? 'Show a browser notification with the chat title and reply preview when work finishes'
                  : 'Show a Windows notification with the chat title and reply preview when work finishes'}
              </span>
            </div>
            <span className="settings-system-toggle">
              {useBrowserNotify && notificationsEnabled && browserPermission === 'default' && (
                <button
                  type="button"
                  className="btn btn-secondary settings-compact-btn"
                  style={{ marginRight: 10 }}
                  onClick={(e) => {
                    e.preventDefault();
                    void handleRequestBrowserPermission();
                  }}
                >
                  Allow
                </button>
              )}
              <input
                id="completion-notifications-checkbox"
                type="checkbox"
                checked={notificationsEnabled}
                disabled={loading || savingNotify}
                onChange={(e) =>
                  void commitNotificationSettings({
                    completion_notifications_enabled: e.target.checked,
                  })
                }
              />
            </span>
          </label>
          <label className="settings-system-row" htmlFor="completion-sound-checkbox">
            <div className="settings-system-row-text">
              <span className="settings-system-row-title">Completion sound</span>
              <span className="settings-system-row-desc">
                Play a sound when a chat finishes working
              </span>
            </div>
            <span className="settings-system-toggle">
              <input
                id="completion-sound-checkbox"
                type="checkbox"
                checked={soundEnabled}
                disabled={loading || savingNotify}
                onChange={(e) =>
                  void commitNotificationSettings({
                    completion_sound_enabled: e.target.checked,
                  })
                }
              />
            </span>
          </label>
          <div className="settings-system-row settings-system-row-static">
            <div className="settings-system-row-text">
              <label className="settings-system-row-title" htmlFor="completion-sound-volume-slider">
                Sound volume
              </label>
              <span className="settings-system-row-desc">
                Adjust completion sound loudness (0–100%)
              </span>
            </div>
            <div className="settings-volume-control">
              <input
                id="completion-sound-volume-slider"
                type="range"
                className="settings-volume-slider"
                min={0}
                max={100}
                step={1}
                value={draftVolume}
                disabled={loading || !soundEnabled}
                onChange={(e) => setDraftVolume(Number(e.target.value))}
                onMouseUp={(e) => {
                  const val = Number((e.target as HTMLInputElement).value);
                  if (val !== savedVolume) {
                    void commitNotificationSettings({ completion_sound_volume: val });
                  }
                }}
                onTouchEnd={(e) => {
                  const val = Number((e.target as HTMLInputElement).value);
                  if (val !== savedVolume) {
                    void commitNotificationSettings({ completion_sound_volume: val });
                  }
                }}
                onKeyUp={(e) => {
                  const val = Number((e.target as HTMLInputElement).value);
                  if (val !== savedVolume) {
                    void commitNotificationSettings({ completion_sound_volume: val });
                  }
                }}
              />
              <span className="settings-volume-value">{draftVolume}%</span>
            </div>
          </div>
          <div className="settings-system-row settings-system-row-static">
            <div className="settings-system-row-text">
              <span className="settings-system-row-title">Custom sound</span>
              <span className="settings-system-row-desc">
                {customSoundName
                  ? `Active: ${customSoundName}`
                  : 'Default chime · upload MP4, MP3, WAV, OGG, or M4A'}
              </span>
            </div>
            <div className="settings-sound-actions">
              <input
                ref={soundFileInputRef}
                type="file"
                className="settings-sound-file-input"
                accept="audio/*,video/mp4,video/webm,video/quicktime,.mp4,.mp3,.wav,.ogg,.m4a,.flac,.aac,.mov,.webm"
                onChange={(e) => {
                  const file = e.target.files?.[0];
                  if (file) {
                    void handleUploadSoundFile(file);
                  }
                }}
              />
              {customSoundName && (
                <button
                  type="button"
                  className="btn btn-secondary settings-compact-btn"
                  disabled={loading || uploadingSound}
                  onClick={() => void handleResetSoundFile()}
                >
                  Reset
                </button>
              )}
              <button
                type="button"
                className="btn btn-secondary settings-compact-btn"
                disabled={loading || uploadingSound}
                onClick={() => soundFileInputRef.current?.click()}
              >
                {uploadingSound ? (
                  <Loader2 size={13} className="spin" aria-hidden="true" />
                ) : (
                  'Upload'
                )}
              </button>
            </div>
          </div>
          {notifyError && <span className="settings-inline-error">{notifyError}</span>}
        </div>

        <div className="settings-section">
          <h3 className="settings-section-title">Usage Guard</h3>
          <label className="settings-system-row" htmlFor="usage-guard-enabled-checkbox">
            <div className="settings-system-row-text">
              <span className="settings-system-row-title">Daily limit & night curfew</span>
              <span className="settings-system-row-desc">
                Limit active UI time to 1h on weekdays / 2h on weekends (23h rolling reset) and lock
                UI during 23:00–06:00. Background agents keep running 24/7.
              </span>
            </div>
            <span className="settings-system-toggle">
              <input
                id="usage-guard-enabled-checkbox"
                type="checkbox"
                checked={usageGuardEnabled}
                disabled={loading || savingUsageGuard}
                onChange={(e) => void handleToggleUsageGuard(e.target.checked)}
              />
            </span>
          </label>
          {usageGuardError && <span className="settings-inline-error">{usageGuardError}</span>}
        </div>

        <div className="settings-section">
          <h3 className="settings-section-title">Updates</h3>
          <label className="settings-system-row" htmlFor="auto-restart-when-idle-checkbox">
            <div className="settings-system-row-text">
              <span className="settings-system-row-title">Auto-update backend on idle</span>
              <span className="settings-system-row-desc">
                Automatically apply staged backend builds when all chats are idle
              </span>
            </div>
            <span className="settings-system-toggle">
              <input
                id="auto-restart-when-idle-checkbox"
                type="checkbox"
                checked={Boolean(systemUpdateStatus?.auto_restart_when_idle)}
                onChange={(e) =>
                  void harnessActions.setAutoRestartWhenIdle(e.target.checked)
                }
              />
            </span>
          </label>
        </div>
      </div>
    </div>
  );
}

export function SettingsModal({
  providers,
  onClose,
  onProvidersChanged,
  isRemote = false,
  onLockRemote,
}: SettingsModalProps) {
  const [activeTab, setActiveTab] = useState<SettingsTab>('providers');
  const [selectedId, setSelectedId] = useState<string | null>(() => providers[0]?.id ?? null);
  const [isCreating, setIsCreating] = useState<boolean>(() => providers.length === 0);
  const [busy, setBusy] = useState(false);

  const [mcpServers, setMcpServers] = useState<McpServerDto[]>([]);
  const [mcpLoading, setMcpLoading] = useState(true);
  const [mcpLoadError, setMcpLoadError] = useState<string | null>(null);
  const [selectedMcpId, setSelectedMcpId] = useState<string | null>(null);
  const [isCreatingMcp, setIsCreatingMcp] = useState<boolean>(false);

  const applyMcpList = useCallback((list: McpServerDto[]) => {
    setMcpServers(list);
    setIsCreatingMcp((prevCreating) => {
      if (list.length === 0) return true;
      return prevCreating;
    });
    setSelectedMcpId((prevId) => {
      if (prevId && list.some((s) => s.id === prevId)) return prevId;
      return list[0]?.id ?? null;
    });
  }, []);

  const refreshMcpServers = useCallback(async () => {
    setMcpLoading(true);
    setMcpLoadError(null);
    try {
      const list = await api.listMcpServers();
      applyMcpList(list);
    } catch (err) {
      setMcpLoadError(err instanceof Error ? err.message : 'Failed to load MCP servers.');
    } finally {
      setMcpLoading(false);
    }
  }, [applyMcpList]);

  useEffect(() => {
    let cancelled = false;
    void api
      .listMcpServers()
      .then((list) => {
        if (cancelled) return;
        setMcpLoadError(null);
        applyMcpList(list);
        setMcpLoading(false);
      })
      .catch((err: unknown) => {
        if (cancelled) return;
        setMcpLoadError(err instanceof Error ? err.message : 'Failed to load MCP servers.');
        setMcpLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [applyMcpList]);

  const activeProvider = useMemo(() => {
    if (isCreating) return null;
    if (selectedId) {
      const found = providers.find((p) => p.id === selectedId);
      if (found) return found;
    }
    return providers[0] ?? null;
  }, [isCreating, providers, selectedId]);

  const activeMcpServer = useMemo(() => {
    if (isCreatingMcp) return null;
    if (selectedMcpId) {
      const found = mcpServers.find((s) => s.id === selectedMcpId);
      if (found) return found;
    }
    return mcpServers[0] ?? null;
  }, [isCreatingMcp, mcpServers, selectedMcpId]);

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
        <div className="modal-header settings-header">
          <div className="settings-header-left">
            <h2 id="settings-modal-title" className="modal-title">
              Settings
            </h2>
            <div className="settings-tabs" role="tablist" aria-label="Settings tabs">
              <button
                type="button"
                role="tab"
                aria-selected={activeTab === 'providers'}
                className={`settings-tab${activeTab === 'providers' ? ' active' : ''}`}
                onClick={() => setActiveTab('providers')}
              >
                Providers
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={activeTab === 'mcp'}
                className={`settings-tab${activeTab === 'mcp' ? ' active' : ''}`}
                onClick={() => {
                  setActiveTab('mcp');
                  void refreshMcpServers();
                }}
              >
                MCP Servers
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={activeTab === 'remote'}
                className={`settings-tab${activeTab === 'remote' ? ' active' : ''}`}
                onClick={() => setActiveTab('remote')}
              >
                Remote
              </button>
              <button
                type="button"
                role="tab"
                aria-selected={activeTab === 'general'}
                className={`settings-tab${activeTab === 'general' ? ' active' : ''}`}
                onClick={() => setActiveTab('general')}
              >
                General
              </button>
            </div>
          </div>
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

        {activeTab === 'providers' ? (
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
        ) : activeTab === 'mcp' ? (
          <div className="settings-body">
            <div className="settings-providers-pane">
              <button
                type="button"
                className="btn btn-secondary"
                onClick={() => {
                  setIsCreatingMcp(true);
                  setSelectedMcpId(null);
                }}
                disabled={busy}
              >
                <Plus size={15} aria-hidden="true" />
                <span>Add Server</span>
              </button>

              {mcpLoadError && <div className="settings-error">{mcpLoadError}</div>}

              <div className="provider-list">
                {mcpLoading && mcpServers.length === 0 ? (
                  <div className="chat-list-empty">Loading MCP servers...</div>
                ) : mcpServers.length === 0 ? (
                  <div className="chat-list-empty">No MCP servers configured</div>
                ) : (
                  mcpServers.map((srv) => {
                    const isActive = !isCreatingMcp && srv.id === activeMcpServer?.id;
                    const statusClass =
                      srv.status === 'connected'
                        ? 'connected'
                        : srv.status === 'error'
                          ? 'error'
                          : srv.status === 'connecting'
                            ? 'connecting'
                            : 'muted';
                    return (
                      <button
                        key={srv.id}
                        type="button"
                        className={`provider-item${isActive ? ' active' : ''}`}
                        onClick={() => {
                          setIsCreatingMcp(false);
                          setSelectedMcpId(srv.id);
                        }}
                      >
                        <span className="mcp-server-item-title">
                          <span
                            className={`mcp-status-dot ${statusClass}`}
                            aria-hidden="true"
                          />
                          <span className="provider-item-name">{srv.name}</span>
                        </span>
                        <span className="provider-item-meta">
                          {srv.enabled
                            ? `${srv.transport} · ${srv.tools.length} tools`
                            : 'disabled'}
                        </span>
                      </button>
                    );
                  })
                )}
              </div>
            </div>

            <McpServerEditorPane
              key={activeMcpServer?.id ?? 'new-mcp'}
              activeServer={activeMcpServer}
              servers={mcpServers}
              busy={busy}
              setBusy={setBusy}
              onSelectServerId={setSelectedMcpId}
              onSetCreating={setIsCreatingMcp}
              onServersUpdated={setMcpServers}
            />
          </div>
        ) : activeTab === 'remote' ? (
          <div className="settings-body settings-body-single">
            <TunnelSettingsPane isRemote={isRemote} onLockRemote={onLockRemote} />
          </div>
        ) : (
          <GeneralSettingsPane isRemote={isRemote} />
        )}
      </div>
    </div>
  );
}
