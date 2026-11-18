export interface RemoteSessionInfo {
  is_tunnel: boolean;
  authenticated: boolean;
  retry_after_secs: number;
}

export interface RemoteSettingsPublic {
  enabled: boolean;
  url: string;
  has_secret: boolean;
  connected: boolean;
  last_error: string | null;
  connected_since: string | null;
  using_default_pin: boolean;
}

export interface UpdateRemoteSettingsPayload {
  enabled?: boolean;
  url?: string;
  secret?: string;
  new_pin?: string;
}

export interface RemoteAuthErrorInfo {
  status: number;
  message: string;
  remaining_attempts?: number;
  retry_after_secs?: number;
}

export class RemoteAuthError extends Error implements RemoteAuthErrorInfo {
  status: number;
  remaining_attempts?: number;
  retry_after_secs?: number;

  constructor(info: RemoteAuthErrorInfo) {
    super(info.message);
    this.name = 'RemoteAuthError';
    this.status = info.status;
    this.remaining_attempts = info.remaining_attempts;
    this.retry_after_secs = info.retry_after_secs;
  }
}

interface RawErrorPayload {
  error?: unknown;
  message?: unknown;
  detail?: unknown;
  remaining_attempts?: unknown;
  retry_after_secs?: unknown;
}

async function parseErrorPayload(res: Response): Promise<RawErrorPayload> {
  const text = await res.text().catch(() => '');
  if (!text) return {};
  try {
    const parsed = JSON.parse(text) as unknown;
    if (parsed && typeof parsed === 'object') {
      return parsed as RawErrorPayload;
    }
  } catch {
    // Plain text fallback below
  }
  return { message: text };
}

function extractErrorMessage(payload: RawErrorPayload, fallbackStatus: number): string {
  if (typeof payload.error === 'string' && payload.error.trim()) {
    return payload.error.trim();
  }
  if (typeof payload.message === 'string' && payload.message.trim()) {
    return payload.message.trim();
  }
  if (typeof payload.detail === 'string' && payload.detail.trim()) {
    return payload.detail.trim();
  }
  return `HTTP ${fallbackStatus}`;
}

export async function getRemoteSession(): Promise<RemoteSessionInfo> {
  const res = await fetch('/api/remote/session', {
    method: 'GET',
    credentials: 'include',
  });
  if (!res.ok) {
    const payload = await parseErrorPayload(res);
    throw new Error(extractErrorMessage(payload, res.status));
  }
  return (await res.json()) as RemoteSessionInfo;
}

export async function authenticateRemotePin(
  pin: string,
): Promise<{ ok: boolean; authenticated: boolean }> {
  const res = await fetch('/api/remote/auth', {
    method: 'POST',
    credentials: 'include',
    headers: {
      'Content-Type': 'application/json',
    },
    body: JSON.stringify({ pin }),
  });

  if (!res.ok) {
    const payload = await parseErrorPayload(res);
    const message = extractErrorMessage(payload, res.status);
    if (res.status === 401 || res.status === 429) {
      throw new RemoteAuthError({
        status: res.status,
        message,
        remaining_attempts:
          typeof payload.remaining_attempts === 'number'
            ? payload.remaining_attempts
            : undefined,
        retry_after_secs:
          typeof payload.retry_after_secs === 'number'
            ? payload.retry_after_secs
            : undefined,
      });
    }
    throw new Error(message);
  }

  return (await res.json()) as { ok: boolean; authenticated: boolean };
}

export async function logoutRemoteSession(): Promise<void> {
  const res = await fetch('/api/remote/logout', {
    method: 'POST',
    credentials: 'include',
  });
  if (!res.ok) {
    const payload = await parseErrorPayload(res);
    throw new Error(extractErrorMessage(payload, res.status));
  }
}

export async function getRemoteSettings(): Promise<RemoteSettingsPublic> {
  const res = await fetch('/api/remote/settings', {
    method: 'GET',
    credentials: 'include',
  });
  if (!res.ok) {
    const payload = await parseErrorPayload(res);
    throw new Error(extractErrorMessage(payload, res.status));
  }
  return (await res.json()) as RemoteSettingsPublic;
}

export async function updateRemoteSettings(
  payload: UpdateRemoteSettingsPayload,
): Promise<RemoteSettingsPublic> {
  const res = await fetch('/api/remote/settings', {
    method: 'PUT',
    credentials: 'include',
    headers: {
      'Content-Type': 'application/json',
    },
    body: JSON.stringify(payload),
  });
  if (!res.ok) {
    const errPayload = await parseErrorPayload(res);
    throw new Error(extractErrorMessage(errPayload, res.status));
  }
  return (await res.json()) as RemoteSettingsPublic;
}

export async function transcribeRemoteWav(wavBase64: string): Promise<{ text: string }> {
  const res = await fetch('/api/stt/transcribe', {
    method: 'POST',
    credentials: 'include',
    headers: {
      'Content-Type': 'application/json',
    },
    body: JSON.stringify({ wav_base64: wavBase64 }),
  });
  if (!res.ok) {
    const payload = await parseErrorPayload(res);
    throw new Error(extractErrorMessage(payload, res.status));
  }
  return (await res.json()) as { text: string };
}
