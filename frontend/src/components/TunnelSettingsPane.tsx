import { useCallback, useEffect, useState } from 'react';
import {
  AlertTriangle,
  Check,
  Copy,
  ExternalLink,
  Globe,
  Loader2,
  Lock,
  RefreshCw,
} from 'lucide-react';
import {
  getRemoteSettings,
  logoutRemoteSession,
  updateRemoteSettings,
  type RemoteSettingsPublic,
  type UpdateRemoteSettingsPayload,
} from '../api/remote';

export interface TunnelSettingsPaneProps {
  isRemote?: boolean;
  onLockRemote?: () => void;
}

export function TunnelSettingsPane({
  isRemote = false,
  onLockRemote,
}: TunnelSettingsPaneProps) {
  const [settings, setSettings] = useState<RemoteSettingsPublic | null>(null);
  const [loading, setLoading] = useState(!isRemote);
  const [saving, setSaving] = useState(false);
  const [toggling, setToggling] = useState(false);
  const [locking, setLocking] = useState(false);

  const [url, setUrl] = useState('');
  const [secret, setSecret] = useState('');
  const [newPin, setNewPin] = useState('');

  const [error, setError] = useState<string | null>(null);
  const [statusMessage, setStatusMessage] = useState<string | null>(null);
  const [copiedUrl, setCopiedUrl] = useState(false);

  const applySettings = useCallback((next: RemoteSettingsPublic, resetFields: boolean) => {
    setSettings(next);
    if (resetFields) {
      setUrl(next.url ?? '');
      setSecret('');
      setNewPin('');
    }
  }, []);

  const loadSettings = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const next = await getRemoteSettings();
      applySettings(next, true);
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : 'Failed to load tunnel settings.');
    } finally {
      setLoading(false);
    }
  }, [applySettings]);

  useEffect(() => {
    if (isRemote) return;
    let cancelled = false;
    void getRemoteSettings()
      .then((next) => {
        if (cancelled) return;
        setError(null);
        applySettings(next, true);
        setLoading(false);
      })
      .catch((err: unknown) => {
        if (cancelled) return;
        setError(err instanceof Error ? err.message : 'Failed to load tunnel settings.');
        setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [applySettings, isRemote]);

  useEffect(() => {
    if (!copiedUrl) return;
    const timer = window.setTimeout(() => setCopiedUrl(false), 1800);
    return () => window.clearTimeout(timer);
  }, [copiedUrl]);

  const handleLockSession = async () => {
    setLocking(true);
    setError(null);
    try {
      await logoutRemoteSession();
      onLockRemote?.();
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : 'Failed to lock remote session.');
    } finally {
      setLocking(false);
    }
  };

  const handleToggleEnabled = async () => {
    if (!settings || toggling || saving) return;
    const nextEnabled = !settings.enabled;
    setToggling(true);
    setError(null);
    setStatusMessage(null);
    try {
      const updated = await updateRemoteSettings({ enabled: nextEnabled });
      applySettings(updated, false);
      setStatusMessage(nextEnabled ? 'Remote tunnel enabled.' : 'Remote tunnel disabled.');
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : 'Failed to toggle remote tunnel.');
    } finally {
      setToggling(false);
    }
  };

  const handleSave = async (event: React.FormEvent) => {
    event.preventDefault();
    if (saving || toggling) return;

    const trimmedUrl = url.trim();
    const trimmedSecret = secret.trim();
    const trimmedPin = newPin.trim();

    if (trimmedPin.length > 0 && (trimmedPin.length < 4 || trimmedPin.length > 12)) {
      setError('PIN must be between 4 and 12 characters.');
      return;
    }

    const payload: UpdateRemoteSettingsPayload = {
      url: trimmedUrl,
    };
    if (trimmedSecret.length > 0) {
      payload.secret = trimmedSecret;
    }
    if (trimmedPin.length > 0) {
      payload.new_pin = trimmedPin;
    }

    setSaving(true);
    setError(null);
    setStatusMessage(null);
    try {
      const updated = await updateRemoteSettings(payload);
      applySettings(updated, true);
      setStatusMessage('Remote tunnel settings saved.');
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : 'Failed to save tunnel settings.');
    } finally {
      setSaving(false);
    }
  };

  const handleCopyUrl = async () => {
    const publicUrl = settings?.url?.trim();
    if (!publicUrl) return;
    try {
      await navigator.clipboard.writeText(publicUrl);
      setCopiedUrl(true);
    } catch {
      setError('Failed to copy URL to clipboard.');
    }
  };

  if (isRemote) {
    return (
      <div className="settings-editor-pane tunnel-settings-pane">
        <div className="tunnel-remote-card">
          <div className="tunnel-remote-card-head">
            <Globe size={18} aria-hidden="true" />
            <div>
              <h3 className="tunnel-remote-card-title">Remote Session Active</h3>
              <p className="tunnel-remote-card-desc">
                Tunnel configuration, worker secret, and access PIN can only be changed locally on
                the host PC.
              </p>
            </div>
          </div>

          {error && <div className="settings-error">{error}</div>}

          <div className="tunnel-remote-actions">
            <button
              type="button"
              className="btn btn-danger"
              onClick={() => void handleLockSession()}
              disabled={locking}
            >
              {locking ? (
                <Loader2 size={14} className="spin" aria-hidden="true" />
              ) : (
                <Lock size={14} aria-hidden="true" />
              )}
              <span>Lock Remote Session</span>
            </button>
          </div>
        </div>
      </div>
    );
  }

  const statusTone = !settings?.enabled
    ? 'offline'
    : settings.connected
      ? 'connected'
      : 'connecting';

  const statusLabel = !settings
    ? 'Unknown'
    : !settings.enabled
      ? 'Disabled'
      : settings.connected
        ? 'Connected'
        : 'Connecting';

  return (
    <div className="settings-editor-pane tunnel-settings-pane">
      <div className="tunnel-status-card">
        <div className="tunnel-status-main">
          <div className="tunnel-status-badge-row">
            <span className={`tunnel-status-dot ${statusTone}`} aria-hidden="true" />
            <span className="tunnel-status-label">{statusLabel}</span>
            {settings?.connected && settings.connected_since && (
              <span className="tunnel-status-since">
                since {new Date(settings.connected_since).toLocaleTimeString()}
              </span>
            )}
          </div>
          {settings?.last_error && (
            <div className="tunnel-last-error">
              <AlertTriangle size={13} aria-hidden="true" />
              <span>{settings.last_error}</span>
            </div>
          )}
        </div>

        <div className="tunnel-status-controls">
          <button
            type="button"
            className="btn btn-secondary tunnel-refresh-btn"
            onClick={() => void loadSettings()}
            disabled={loading || saving || toggling}
            title="Refresh tunnel status"
          >
            <RefreshCw size={13} className={loading ? 'spin' : undefined} aria-hidden="true" />
            <span>Refresh</span>
          </button>
        </div>
      </div>

      <div className="tunnel-toggle-row">
        <div className="tunnel-toggle-copy">
          <span className="tunnel-toggle-title">Enable Remote Tunnel</span>
          <span className="form-hint">
            Connect this host to your Cloudflare Worker so you can access Harness2000 from mobile
            devices.
          </span>
        </div>
        <button
          type="button"
          role="switch"
          aria-checked={Boolean(settings?.enabled)}
          aria-label="Enable Remote Tunnel"
          className={`tunnel-switch${settings?.enabled ? ' active' : ''}`}
          disabled={loading || toggling || !settings}
          onClick={() => void handleToggleEnabled()}
        >
          <span className="tunnel-switch-thumb" />
        </button>
      </div>

      {settings?.url && (
        <div className="tunnel-public-url-card">
          <span className="form-label">Public URL</span>
          <div className="tunnel-public-url-row">
            <code className="tunnel-public-url-text">{settings.url}</code>
            <button
              type="button"
              className="btn btn-secondary tunnel-url-btn"
              onClick={() => void handleCopyUrl()}
              title="Copy URL"
            >
              {copiedUrl ? <Check size={13} aria-hidden="true" /> : <Copy size={13} aria-hidden="true" />}
              <span>{copiedUrl ? 'Copied' : 'Copy'}</span>
            </button>
            <a
              className="btn btn-secondary tunnel-url-btn"
              href={settings.url}
              target="_blank"
              rel="noopener noreferrer"
              title="Open public URL"
            >
              <ExternalLink size={13} aria-hidden="true" />
              <span>Open</span>
            </a>
          </div>
        </div>
      )}

      {settings?.using_default_pin && (
        <div className="tunnel-default-pin-warning">
          <AlertTriangle size={14} aria-hidden="true" />
          <span>
            Default PIN <code>0514</code> is currently active. Set a custom PIN before sharing
            remote access.
          </span>
        </div>
      )}

      <form className="tunnel-settings-form" onSubmit={(e) => void handleSave(e)}>
        <div className="form-group">
          <label className="form-label" htmlFor="tunnel-worker-url">
            Worker URL
          </label>
          <input
            id="tunnel-worker-url"
            type="url"
            className="form-input"
            placeholder="https://harness-tunnel.example.workers.dev"
            value={url}
            onChange={(e) => setUrl(e.target.value)}
            disabled={loading || saving}
          />
        </div>

        <div className="form-group">
          <label className="form-label" htmlFor="tunnel-secret">
            Tunnel Secret
          </label>
          <input
            id="tunnel-secret"
            type="password"
            className="form-input"
            placeholder={
              settings?.has_secret
                ? 'Configured (leave blank to keep current secret)'
                : 'Enter shared tunnel secret'
            }
            value={secret}
            onChange={(e) => setSecret(e.target.value)}
            disabled={loading || saving}
          />
        </div>

        <div className="form-group">
          <label className="form-label" htmlFor="tunnel-pin">
            Change PIN
          </label>
          <input
            id="tunnel-pin"
            type="password"
            inputMode="numeric"
            maxLength={12}
            className="form-input"
            placeholder={
              settings?.using_default_pin
                ? 'Default PIN 0514 active — enter 4-12 chars'
                : 'Leave blank to keep current PIN (4-12 chars)'
            }
            value={newPin}
            onChange={(e) => setNewPin(e.target.value)}
            disabled={loading || saving}
          />
          <div className="form-hint">
            4-12 characters required to unlock remote sessions.
          </div>
        </div>

        {error && <div className="settings-error">{error}</div>}
        {statusMessage && <div className="settings-status">{statusMessage}</div>}

        <div className="form-actions">
          <button
            type="submit"
            className="btn btn-primary"
            disabled={loading || saving || toggling}
          >
            {saving ? (
              <>
                <Loader2 size={14} className="spin" aria-hidden="true" />
                <span>Saving...</span>
              </>
            ) : (
              <span>Save Settings</span>
            )}
          </button>
        </div>
      </form>
    </div>
  );
}

export default TunnelSettingsPane;
