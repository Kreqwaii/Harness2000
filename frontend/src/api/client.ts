import type {
  ChatDetailResponse,
  ChatSummary,
  CreateChatRequest,
  CreateProviderRequest,
  Message,
  Provider,
  RewindResponse,
  SendMessageRequest,
  SseDonePayload,
  SseErrorPayload,
  SseStagePayload,
  SseTitleUpdatedPayload,
  UpdateChatRequest,
  UpdateProviderRequest,
} from '../types';

const API_BASE = '/api';

export interface ChatStreamHandlers {
  onUserSaved?: (message: Message) => void;
  onStage?: (payload: SseStagePayload) => void;
  onThinking?: (delta: string) => void;
  onContent?: (delta: string) => void;
  onTitleUpdated?: (payload: SseTitleUpdatedPayload) => void;
  onDone?: (payload: SseDonePayload) => void;
  onError?: (payload: SseErrorPayload) => void;
}

function isObjectRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === 'object' && value !== null;
}

function parseJsonSafe(text: string): unknown {
  if (!text) return undefined;
  try {
    return JSON.parse(text) as unknown;
  } catch {
    return undefined;
  }
}

function extractErrorMessage(
  status: number,
  statusText: string,
  rawText: string,
  parsed: unknown,
): string {
  if (isObjectRecord(parsed) && typeof parsed.error === 'string' && parsed.error.trim()) {
    return parsed.error;
  }
  if (rawText.trim()) {
    return rawText.trim();
  }
  return statusText || `Request failed with status ${status}`;
}

async function request<T>(path: string, init?: RequestInit): Promise<T> {
  const headers = new Headers(init?.headers);
  if (init?.body !== undefined && !headers.has('Content-Type')) {
    headers.set('Content-Type', 'application/json');
  }

  const response = await fetch(`${API_BASE}${path}`, {
    ...init,
    headers,
  });

  const rawText = await response.text();
  const parsed = parseJsonSafe(rawText);

  if (!response.ok) {
    throw new Error(extractErrorMessage(response.status, response.statusText, rawText, parsed));
  }

  return parsed as T;
}

function dispatchSseEvent(eventName: string, rawData: string, handlers: ChatStreamHandlers): void {
  const parsed = parseJsonSafe(rawData);

  switch (eventName) {
    case 'user_saved': {
      if (!isObjectRecord(parsed)) return;
      const message = 'message' in parsed ? (parsed.message as Message) : (parsed as unknown as Message);
      handlers.onUserSaved?.(message);
      return;
    }
    case 'stage': {
      if (!isObjectRecord(parsed)) return;
      handlers.onStage?.(parsed as unknown as SseStagePayload);
      return;
    }
    case 'thinking': {
      if (!isObjectRecord(parsed) || typeof parsed.delta !== 'string' || !parsed.delta) return;
      handlers.onThinking?.(parsed.delta);
      return;
    }
    case 'content': {
      if (!isObjectRecord(parsed) || typeof parsed.delta !== 'string' || !parsed.delta) return;
      handlers.onContent?.(parsed.delta);
      return;
    }
    case 'title_updated': {
      if (!isObjectRecord(parsed)) return;
      handlers.onTitleUpdated?.(parsed as unknown as SseTitleUpdatedPayload);
      return;
    }
    case 'done': {
      if (!isObjectRecord(parsed)) return;
      handlers.onDone?.(parsed as unknown as SseDonePayload);
      return;
    }
    case 'error': {
      if (isObjectRecord(parsed) && typeof parsed.message === 'string') {
        handlers.onError?.(parsed as unknown as SseErrorPayload);
        return;
      }
      handlers.onError?.({ message: rawData || 'Stream error' });
      return;
    }
    default:
      return;
  }
}

export const api = {
  health(): Promise<{ ok: boolean }> {
    return request<{ ok: boolean }>('/health');
  },

  listProviders(): Promise<Provider[]> {
    return request<Provider[]>('/providers');
  },

  createProvider(body: CreateProviderRequest): Promise<Provider> {
    return request<Provider>('/providers', {
      method: 'POST',
      body: JSON.stringify(body),
    });
  },

  updateProvider(id: string, body: UpdateProviderRequest): Promise<Provider> {
    return request<Provider>(`/providers/${encodeURIComponent(id)}`, {
      method: 'PATCH',
      body: JSON.stringify(body),
    });
  },

  deleteProvider(id: string): Promise<{ ok: boolean }> {
    return request<{ ok: boolean }>(`/providers/${encodeURIComponent(id)}`, {
      method: 'DELETE',
    });
  },

  fetchProviderModels(id: string): Promise<{ models: string[] }> {
    return request<{ models: string[] }>(`/providers/${encodeURIComponent(id)}/models`);
  },

  saveProviderModels(id: string, selected_models: string[]): Promise<{ selected_models: string[] }> {
    return request<{ selected_models: string[] }>(`/providers/${encodeURIComponent(id)}/models`, {
      method: 'PUT',
      body: JSON.stringify({ selected_models }),
    });
  },

  listChats(): Promise<ChatSummary[]> {
    return request<ChatSummary[]>('/chats');
  },

  createChat(body?: CreateChatRequest): Promise<ChatSummary> {
    return request<ChatSummary>('/chats', {
      method: 'POST',
      body: body ? JSON.stringify(body) : undefined,
    });
  },

  getChat(id: string): Promise<ChatDetailResponse> {
    return request<ChatDetailResponse>(`/chats/${encodeURIComponent(id)}`);
  },

  updateChat(id: string, body: UpdateChatRequest): Promise<ChatSummary> {
    return request<ChatSummary>(`/chats/${encodeURIComponent(id)}`, {
      method: 'PATCH',
      body: JSON.stringify(body),
    });
  },

  deleteChat(id: string): Promise<{ ok: boolean }> {
    return request<{ ok: boolean }>(`/chats/${encodeURIComponent(id)}`, {
      method: 'DELETE',
    });
  },

  rewindChat(id: string, message_seq: number): Promise<RewindResponse> {
    return request<RewindResponse>(`/chats/${encodeURIComponent(id)}/rewind`, {
      method: 'POST',
      body: JSON.stringify({ message_seq }),
    });
  },

  stopChat(id: string): Promise<{ stopped: boolean }> {
    return request<{ stopped: boolean }>(`/chats/${encodeURIComponent(id)}/stop`, {
      method: 'POST',
    });
  },

  waitChatTitle(id: string): Promise<SseTitleUpdatedPayload> {
    return request<SseTitleUpdatedPayload>(`/chats/${encodeURIComponent(id)}/title/wait`);
  },

  async sendChatStream(
    chatId: string,
    body: SendMessageRequest,
    handlers: ChatStreamHandlers,
    signal?: AbortSignal,
  ): Promise<void> {
    const response = await fetch(`${API_BASE}/chats/${encodeURIComponent(chatId)}/send`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
      signal,
    });

    if (!response.ok) {
      const rawText = await response.text();
      const parsed = parseJsonSafe(rawText);
      throw new Error(extractErrorMessage(response.status, response.statusText, rawText, parsed));
    }

    if (!response.body) {
      throw new Error('Streaming response body is unavailable');
    }

    const reader = response.body.getReader();
    const decoder = new TextDecoder();
    let buffer = '';
    let eventName = 'message';
    let dataLines: string[] = [];

    const processLine = (rawLine: string): void => {
      const line = rawLine.endsWith('\r') ? rawLine.slice(0, -1) : rawLine;

      if (line === '') {
        if (dataLines.length > 0) {
          dispatchSseEvent(eventName, dataLines.join('\n'), handlers);
          eventName = 'message';
          dataLines = [];
        }
        return;
      }

      if (line.startsWith(':')) {
        return;
      }

      const colonIdx = line.indexOf(':');
      const field = colonIdx === -1 ? line : line.slice(0, colonIdx);
      let value = colonIdx === -1 ? '' : line.slice(colonIdx + 1);
      if (value.startsWith(' ')) {
        value = value.slice(1);
      }

      if (field === 'event') {
        eventName = value || 'message';
      } else if (field === 'data') {
        dataLines.push(value);
      }
    };

    try {
      while (true) {
        if (signal?.aborted) {
          await reader.cancel();
          break;
        }
        const { value, done } = await reader.read();
        if (done) {
          buffer += decoder.decode();
          break;
        }

        buffer += decoder.decode(value, { stream: true });

        let newlineIdx = buffer.indexOf('\n');
        while (newlineIdx !== -1) {
          const line = buffer.slice(0, newlineIdx);
          buffer = buffer.slice(newlineIdx + 1);
          processLine(line);
          newlineIdx = buffer.indexOf('\n');
        }
      }

      if (buffer.length > 0) {
        processLine(buffer);
      }
      if (dataLines.length > 0) {
        dispatchSseEvent(eventName, dataLines.join('\n'), handlers);
      }
    } finally {
      reader.releaseLock();
    }
  },
};
