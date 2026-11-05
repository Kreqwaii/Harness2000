// Live WebSocket connection to /ws with auto-reconnect.

import type { HarnessEvent } from './types';

const RECONNECT_DELAY_MS = 2000;

export type EventListener = (event: HarnessEvent) => void;
// Слушатели изменения состояния соединения (true = open, false = closed).
export type ConnectionListener = (connected: boolean) => void;

export class EventSocket {
  private socket: WebSocket | null = null;
  private listeners = new Set<EventListener>();
  private connectionListeners = new Set<ConnectionListener>();
  private reconnectTimer: ReturnType<typeof setTimeout> | null = null;

  connect(): void {
    if (this.socket) {
      return;
    }

    const protocol = window.location.protocol === 'https:' ? 'wss' : 'ws';
    this.socket = new WebSocket(`${protocol}://${window.location.host}/ws`);

    this.socket.onopen = () => {
      this.connectionListeners.forEach((listener) => listener(true));
    };

    this.socket.onmessage = (raw) => {
      try {
        this.listeners.forEach((listener) => listener(JSON.parse(raw.data)));
      } catch {
        // Malformed frame — ignore.
      }
    };

    this.socket.onclose = () => {
      this.socket = null;
      this.connectionListeners.forEach((listener) => listener(false));
      this.reconnectTimer = setTimeout(() => this.connect(), RECONNECT_DELAY_MS);
    };
  }

  subscribe(listener: EventListener): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  // Мгновенное уведомление о смене связи + текущее состояние сразу при подписке.
  onConnectionChange(listener: ConnectionListener): () => void {
    this.connectionListeners.add(listener);
    listener(this.is_open());
    return () => this.connectionListeners.delete(listener);
  }

  is_open(): boolean {
    return this.socket !== null && this.socket.readyState === WebSocket.OPEN;
  }

  close(): void {
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
    }
    this.socket?.close();
    this.socket = null;
  }
}

export const eventSocket = new EventSocket();
