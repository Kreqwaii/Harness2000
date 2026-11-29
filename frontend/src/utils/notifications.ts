import type {
  SseChatFocusRequestedPayload,
  SseChatWorkCompletedPayload,
  SseUrgentOwnerAlertPayload,
} from '../types';

export type BrowserNotificationPermission = 'granted' | 'denied' | 'default' | 'unsupported';

let remoteModeEnabled = false;
let swRegistrationPromise: Promise<ServiceWorkerRegistration | null> | null = null;
let activeAudioEl: HTMLAudioElement | null = null;
let bridgeInstalled = false;
let focusCallback: ((target: SseChatFocusRequestedPayload) => void) | null = null;
let audioUnlockAttached = false;
let soundCacheBust = 0;

export function setNotificationRemoteMode(isRemote: boolean): void {
  remoteModeEnabled = isRemote;
}

export function bumpNotificationSoundCache(): void {
  soundCacheBust = Date.now();
}

function isLocalhostHost(): boolean {
  if (typeof window === 'undefined') return true;
  const host = window.location.hostname.toLowerCase();
  return host === 'localhost' || host === '127.0.0.1' || host === '[::1]' || host === '::1';
}

/**
 * Browser notifications & HTML audio run on remote/mobile clients; local Windows desktop
 * uses the backend's native Windows Toast + WinMM sound so alerts never duplicate.
 */
export function shouldUseBrowserNotifications(): boolean {
  return remoteModeEnabled || !isLocalhostHost();
}

export function getBrowserNotificationPermission(): BrowserNotificationPermission {
  if (typeof window === 'undefined' || typeof Notification === 'undefined') {
    return 'unsupported';
  }
  return Notification.permission;
}

export async function requestBrowserNotificationPermission(): Promise<BrowserNotificationPermission> {
  if (typeof window === 'undefined' || typeof Notification === 'undefined') {
    return 'unsupported';
  }
  if (Notification.permission === 'granted') {
    void ensureNotificationServiceWorker();
    return 'granted';
  }
  if (Notification.permission === 'denied') {
    return 'denied';
  }
  try {
    const result = await Notification.requestPermission();
    if (result === 'granted') {
      void ensureNotificationServiceWorker();
    }
    return result;
  } catch {
    return Notification.permission;
  }
}

export function ensureNotificationServiceWorker(): Promise<ServiceWorkerRegistration | null> {
  if (
    typeof window === 'undefined' ||
    typeof navigator === 'undefined' ||
    !('serviceWorker' in navigator)
  ) {
    return Promise.resolve(null);
  }
  if (!swRegistrationPromise) {
    swRegistrationPromise = navigator.serviceWorker
      .register('/sw.js', { scope: '/' })
      .then((reg) => reg)
      .catch(() => null);
  }
  return swRegistrationPromise;
}

export function setupBrowserNotificationBridge(
  onFocusChat: (target: SseChatFocusRequestedPayload) => void,
): void {
  focusCallback = onFocusChat;
  if (typeof window === 'undefined' || typeof navigator === 'undefined') return;

  if (!bridgeInstalled && 'serviceWorker' in navigator) {
    bridgeInstalled = true;
    navigator.serviceWorker.addEventListener('message', (event: MessageEvent) => {
      const data = event.data;
      if (!data || typeof data !== 'object' || data.type !== 'harness:focus-chat') {
        return;
      }
      const chatId = typeof data.chat_id === 'string' ? data.chat_id : '';
      if (!chatId) return;
      focusCallback?.({
        chat_id: chatId,
        root_chat_id: typeof data.root_chat_id === 'string' ? data.root_chat_id : null,
        is_side_chat: Boolean(data.is_side_chat),
        urgent_alert_id: typeof data.urgent_alert_id === 'string' ? data.urgent_alert_id : null,
      });
    });
  }

  if (shouldUseBrowserNotifications()) {
    void ensureNotificationServiceWorker();
    attachAudioUnlockListener();
  }
}

function attachAudioUnlockListener(): void {
  if (audioUnlockAttached || typeof window === 'undefined') return;
  audioUnlockAttached = true;

  const unlock = () => {
    window.removeEventListener('pointerdown', unlock, true);
    window.removeEventListener('keydown', unlock, true);
    try {
      const AudioCtx =
        window.AudioContext ||
        (window as unknown as { webkitAudioContext?: typeof AudioContext }).webkitAudioContext;
      if (AudioCtx) {
        const ctx = new AudioCtx();
        if (ctx.state === 'suspended') {
          void ctx.resume().finally(() => void ctx.close());
        } else {
          void ctx.close();
        }
      }
    } catch {
      // Ignore browser autoplay restrictions during passive unlock.
    }
  };

  window.addEventListener('pointerdown', unlock, true);
  window.addEventListener('keydown', unlock, true);
}

function buildFocusUrl(target: SseChatFocusRequestedPayload): string {
  if (target.urgent_alert_id) {
    if (!target.chat_id) {
      return `/?urgent=${encodeURIComponent(target.urgent_alert_id)}`;
    }
    return `/?chat=${encodeURIComponent(target.chat_id)}&urgent=${encodeURIComponent(target.urgent_alert_id)}`;
  }
  if (!target.chat_id) return '/';
  if (target.is_side_chat && target.root_chat_id) {
    return `/?chat=${encodeURIComponent(target.root_chat_id)}&side=${encodeURIComponent(target.chat_id)}`;
  }
  return `/?chat=${encodeURIComponent(target.chat_id)}`;
}

export async function playBrowserCompletionSound(volumePercent: number): Promise<boolean> {
  if (typeof window === 'undefined' || typeof Audio === 'undefined') return false;
  const clamped = Math.max(0, Math.min(100, Math.round(volumePercent)));
  if (clamped <= 0) return false;

  const gain = Math.pow(clamped / 100, 1.35);
  try {
    if (activeAudioEl) {
      activeAudioEl.pause();
      activeAudioEl.currentTime = 0;
    }
    const qs = soundCacheBust > 0 ? `?v=${soundCacheBust}` : `?v=${Date.now()}`;
    const audio = new Audio(`/api/system/notifications/sound${qs}`);
    audio.volume = Math.max(0, Math.min(1, gain));
    activeAudioEl = audio;
    await audio.play();
    return true;
  } catch {
    return false;
  }
}

export async function showBrowserCompletionNotification(
  payload: SseChatWorkCompletedPayload,
): Promise<boolean> {
  if (typeof window === 'undefined' || typeof Notification === 'undefined') return false;
  if (Notification.permission !== 'granted') return false;

  const focusTarget: SseChatFocusRequestedPayload = {
    chat_id: payload.chat_id,
    root_chat_id: payload.root_chat_id ?? null,
    is_side_chat: payload.is_side_chat,
  };
  const tag = payload.chat_id ? `h2k-${payload.chat_id.slice(0, 12)}` : 'h2k-test';
  const url = buildFocusUrl(focusTarget);

  try {
    const reg = await ensureNotificationServiceWorker();
    if (reg && typeof reg.showNotification === 'function') {
      await reg.showNotification(payload.title || 'Harness2000', {
        body: payload.preview || 'Finished',
        tag,
        silent: true,
        data: {
          chat_id: focusTarget.chat_id,
          root_chat_id: focusTarget.root_chat_id,
          is_side_chat: focusTarget.is_side_chat,
          url,
        },
      });
      return true;
    }
  } catch {
    // Fall back to direct Notification constructor below.
  }

  try {
    const n = new Notification(payload.title || 'Harness2000', {
      body: payload.preview || 'Finished',
      tag,
      silent: true,
    });
    n.onclick = () => {
      window.focus();
      if (focusTarget.chat_id) {
        focusCallback?.(focusTarget);
      }
      n.close();
    };
    return true;
  } catch {
    return false;
  }
}

export function handleBrowserCompletionNotification(
  payload: SseChatWorkCompletedPayload,
): void {
  if (!shouldUseBrowserNotifications()) return;
  if (payload.play_sound && payload.sound_volume > 0) {
    void playBrowserCompletionSound(payload.sound_volume);
  }
  if (payload.notify) {
    void showBrowserCompletionNotification(payload);
  }
}

export async function playBrowserUrgentSound(volumePercent: number): Promise<boolean> {
  if (typeof window === 'undefined' || typeof Audio === 'undefined') return false;
  const clamped = Math.max(70, Math.min(100, Math.round(volumePercent || 85)));
  const gain = Math.pow(clamped / 100, 1.35);
  try {
    if (activeAudioEl) {
      activeAudioEl.pause();
      activeAudioEl.currentTime = 0;
    }
    const audio = new Audio(`/api/system/notifications/sound?kind=urgent&v=${Date.now()}`);
    audio.volume = Math.max(0, Math.min(1, gain));
    activeAudioEl = audio;
    await audio.play();
    return true;
  } catch {
    return false;
  }
}

function formatUrgentDurationLabel(durationSecs: number): string {
  const secs = Math.max(1, Math.round(durationSecs));
  if (secs < 60) return `${secs}s`;
  const mins = Math.round(secs / 60);
  return `${mins} min`;
}

export async function showBrowserUrgentNotification(
  payload: SseUrgentOwnerAlertPayload,
): Promise<boolean> {
  if (typeof window === 'undefined' || typeof Notification === 'undefined') return false;
  if (Notification.permission !== 'granted') return false;

  const focusTarget: SseChatFocusRequestedPayload = {
    chat_id: payload.chat_id,
    root_chat_id: payload.root_chat_id ?? null,
    is_side_chat: payload.is_side_chat,
    urgent_alert_id: payload.alert_id,
  };
  const tag = `h2k-urgent-${payload.alert_id.slice(0, 12)}`;
  const url = buildFocusUrl(focusTarget);
  const title = `Urgent: ${payload.chat_title || 'Agent Alert'}`;
  const body = `${payload.reason} (${formatUrgentDurationLabel(payload.duration_secs)})`;

  try {
    const reg = await ensureNotificationServiceWorker();
    if (reg && typeof reg.showNotification === 'function') {
      await reg.showNotification(title, {
        body,
        tag,
        requireInteraction: true,
        silent: false,
        data: {
          chat_id: focusTarget.chat_id,
          root_chat_id: focusTarget.root_chat_id,
          is_side_chat: focusTarget.is_side_chat,
          urgent_alert_id: payload.alert_id,
          url,
        },
      });
      return true;
    }
  } catch {
    // Fall back to direct Notification constructor below.
  }

  try {
    const n = new Notification(title, {
      body,
      tag,
      requireInteraction: true,
    });
    n.onclick = () => {
      window.focus();
      focusCallback?.(focusTarget);
      n.close();
    };
    return true;
  } catch {
    return false;
  }
}

export function handleBrowserUrgentAlert(payload: SseUrgentOwnerAlertPayload): void {
  if (!shouldUseBrowserNotifications()) return;
  void playBrowserUrgentSound(payload.sound_volume);
  void showBrowserUrgentNotification(payload);
}
