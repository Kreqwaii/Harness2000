import { notifyRemoteUnauthorized } from './client';

export interface ChatSearchResult {
  id: string;
  title: string;
  project_id: string | null;
  project_name: string | null;
  is_side_chat: boolean;
  root_chat_id: string | null;
  root_chat_title: string | null;
  status: 'idle' | 'generating';
  updated_at: string;
  created_at: string;
  match_source: 'recent' | 'title' | 'prompt' | 'both';
  matched_snippet: string | null;
}

export class ChatSearchApiError extends Error {
  readonly status: number;

  constructor(status: number, message: string) {
    super(message);
    this.name = 'ChatSearchApiError';
    this.status = status;
  }
}

export async function searchChats(
  query: string,
  options?: { limit?: number; signal?: AbortSignal },
): Promise<ChatSearchResult[]> {
  const params = new URLSearchParams();
  if (query.trim().length > 0) {
    params.set('q', query.trim());
  }
  if (options?.limit !== undefined) {
    params.set('limit', String(options.limit));
  }
  const qs = params.toString();
  const url = qs ? `/api/chats/search?${qs}` : '/api/chats/search';

  const res = await fetch(url, {
    credentials: 'same-origin',
    signal: options?.signal,
  });

  if (res.status === 401) {
    notifyRemoteUnauthorized();
    throw new ChatSearchApiError(401, 'Unauthorized');
  }
  if (!res.ok) {
    throw new ChatSearchApiError(res.status, `Search failed (${res.status})`);
  }

  return (await res.json()) as ChatSearchResult[];
}
