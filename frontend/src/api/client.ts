import type {
  AgentMessage,
  ApprovalDecision,
  ChatDetailResponse,
  ChatSummary,
  ChatTask,
  ChatTaskState,
  ClaimUrgentResponse,
  CreateChatRequest,
  CreateProviderRequest,
  CreateSideChatRequest,
  FileChange,
  FileReadResponse,
  LiveTurnSnapshot,
  LocalPortInfo,
  McpServerDto,
  Message,
  PendingApprovalInfo,
  Project,
  PrompterStreamRequest,
  Provider,
  RewindResponse,
  RulesCatalogResponse,
  SaveMcpServerInput,
  SendMessageRequest,
  SseActiveTurnsSyncPayload,
  SseChatFocusRequestedPayload,
  SseChatWorkCompletedPayload,
  SseCompactedPayload,
  SseContextUsagePayload,
  SseDeltaPayload,
  SseDonePayload,
  SseErrorPayload,
  SseEvent,
  SseFilesChangedPayload,
  SseStagePayload,
  SseTitleUpdatedPayload,
  SseToolCallResultPayload,
  SseToolCallStartPayload,
  SseTurnEventPayload,
  SseTurnFileChangesUpdatedPayload,
  SseUrgentOwnerAlertPayload,
  SseUserSavedPayload,
  SseWakeupBlockPayload,
  SseWakeupTurnEventPayload,
  SttCancelResponse,
  SttStartResponse,
  SttStatusResponse,
  SttStopResponse,
  SubagentSwarmResponse,
  SystemActivityResponse,
  SystemRestartRequest,
  SystemSettings,
  SystemUpdateStatus,
  TerminalSummary,
  TestNotificationResponse,
  ToolApprovalResolvedPayload,
  ToolCallDetailResponse,
  TurnBlock,
  UpdateChatRequest,
  UpdateProviderRequest,
  UpdateSystemSettingsRequest,
  UsageGuardStatus,
} from '../types';
import { buildFilePreviewUrl } from '../utils/filePaths';

const API_BASE = '/api';

export const REMOTE_UNAUTHORIZED_EVENT = 'harness:remote-unauthorized';
export const USAGE_LOCKED_EVENT = 'harness:usage-locked';

export function notifyRemoteUnauthorized(): void {
  if (typeof window !== 'undefined') {
    window.dispatchEvent(new CustomEvent(REMOTE_UNAUTHORIZED_EVENT));
  }
}

export function notifyUsageLocked(status: UsageGuardStatus | null): void {
  if (typeof window !== 'undefined') {
    window.dispatchEvent(new CustomEvent(USAGE_LOCKED_EVENT, { detail: status }));
  }
}

export interface SseEventMeta {
  runId?: string;
  seq?: number;
}

export interface SseStepResetPayload {
  thinking: string;
  content: string;
  blocks: TurnBlock[];
  attempt?: number;
  max_attempts?: number | null;
  delay_ms?: number;
  reason?: string;
  detail?: string | null;
}

export type StreamEvent = SseEvent | { event: 'step_reset'; data: SseStepResetPayload };

export interface PrompterStreamHandlers {
  onThinkingDelta?: (delta: string) => void;
  onContentDelta?: (delta: string) => void;
  onDone?: (stopped: boolean) => void;
  onError?: (message: string) => void;
}

export interface ChatStreamHandlers {
  onStreamOpen?: () => void;
  onUserSaved?: (message: Message, meta?: SseEventMeta) => void;
  onStage?: (payload: SseStagePayload, meta?: SseEventMeta) => void;
  onThinking?: (delta: string, meta?: SseEventMeta) => void;
  onContent?: (delta: string, meta?: SseEventMeta) => void;
  onStepReset?: (payload: SseStepResetPayload, meta?: SseEventMeta) => void;
  onToolCallStart?: (payload: SseToolCallStartPayload, meta?: SseEventMeta) => void;
  onToolCallResult?: (payload: SseToolCallResultPayload, meta?: SseEventMeta) => void;
  onWakeupBlock?: (payload: SseWakeupBlockPayload, meta?: SseEventMeta) => void;
  onTitleUpdated?: (payload: SseTitleUpdatedPayload, meta?: SseEventMeta) => void;
  onContextUsage?: (payload: SseContextUsagePayload, meta?: SseEventMeta) => void;
  onCompacted?: (payload: SseCompactedPayload, meta?: SseEventMeta) => void;
  onDone?: (payload: SseDonePayload, meta?: SseEventMeta) => void;
  onError?: (payload: SseErrorPayload, meta?: SseEventMeta) => void;
}

export interface GlobalEventHandlers {
  onTerminalUpdated?: (terminal: TerminalSummary) => void;
  onTerminalRemoved?: (payload: { id: string }) => void;
  onProjectsChanged?: () => void;
  onTitleUpdated?: (payload: SseTitleUpdatedPayload) => void;
  onChatCreated?: (chat: ChatSummary) => void;
  onChatUpdated?: (chat: ChatSummary) => void;
  onChatDeleted?: (payload: { id: string }) => void;
  onSubagentUpdated?: (subagent: ChatSummary) => void;
  onSubagentsRemoved?: (payload: { root_chat_id: string; chat_ids: string[] }) => void;
  onSubagentMessagesRewound?: (payload: {
    root_chat_id: string;
    chat_id: string;
    from_seq: number;
  }) => void;
  onAgentMessageSent?: (edge: AgentMessage) => void;
  onChatTasksUpdated?: (payload: {
    chat_id: string;
    tasks: ChatTask[];
    state?: ChatTaskState | null;
  }) => void;
  onTurnFileChangesUpdated?: (payload: SseTurnFileChangesUpdatedPayload) => void;
  onFilesChanged?: (payload: SseFilesChangedPayload) => void;
  onActiveTurnsSync?: (payload: SseActiveTurnsSyncPayload) => void;
  onTurnEvent?: (payload: SseTurnEventPayload) => void;
  onWakeupTurnEvent?: (payload: SseWakeupTurnEventPayload) => void;
  onSystemUpdateChanged?: (status: SystemUpdateStatus) => void;
  onAgentActivity?: (ev: {
    chat_id: string;
    last_activity_at_ms: number;
    queued: boolean;
  }) => void;
  onChatWorkCompleted?: (payload: SseChatWorkCompletedPayload) => void;
  onChatFocusRequested?: (payload: SseChatFocusRequestedPayload) => void;
  onUsageGuardUpdated?: (status: UsageGuardStatus) => void;
  onUrgentOwnerAlert?: (payload: SseUrgentOwnerAlertPayload) => void;
  onToolApprovalRequired?: (approval: PendingApprovalInfo) => void;
  onToolApprovalResolved?: (payload: ToolApprovalResolvedPayload) => void;
  onConnect?: () => void;
  onDisconnect?: () => void;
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
    credentials: 'include',
    headers,
  });

  if (response.status === 401) {
    notifyRemoteUnauthorized();
  }

  const rawText = await response.text();
  const parsed = parseJsonSafe(rawText);

  if (response.status === 423) {
    const lockedStatus =
      isObjectRecord(parsed) && isObjectRecord(parsed.status)
        ? (parsed.status as unknown as UsageGuardStatus)
        : null;
    notifyUsageLocked(lockedStatus);
  }

  if (!response.ok) {
    const err = new Error(
      extractErrorMessage(response.status, response.statusText, rawText, parsed),
    ) as Error & { status?: number };
    err.status = response.status;
    throw err;
  }

  return parsed as T;
}

function parseSseEventId(rawId?: string): SseEventMeta | undefined {
  if (!rawId) return undefined;
  const sep = rawId.lastIndexOf(':');
  if (sep <= 0) return { runId: rawId };
  const runId = rawId.slice(0, sep);
  if (!runId) return undefined;
  const seq = Number(rawId.slice(sep + 1));
  return Number.isSafeInteger(seq) && seq >= 0 ? { runId, seq } : { runId };
}

export function dispatchSseEvent(
  eventName: string,
  rawData: string,
  handlers: ChatStreamHandlers,
  rawId?: string,
): void {
  const parsed = parseJsonSafe(rawData);
  const meta = parseSseEventId(rawId);

  switch (eventName) {
    case 'user_saved': {
      if (!isObjectRecord(parsed)) return;
      const message =
        'message' in parsed ? (parsed.message as Message | null) : (parsed as unknown as Message);
      if (!message) return;
      handlers.onUserSaved?.(message, meta);
      return;
    }
    case 'stage': {
      if (!isObjectRecord(parsed)) return;
      handlers.onStage?.(parsed as unknown as SseStagePayload, meta);
      return;
    }
    case 'thinking': {
      if (!isObjectRecord(parsed) || typeof parsed.delta !== 'string' || !parsed.delta) return;
      handlers.onThinking?.(parsed.delta, meta);
      return;
    }
    case 'content': {
      if (!isObjectRecord(parsed) || typeof parsed.delta !== 'string' || !parsed.delta) return;
      handlers.onContent?.(parsed.delta, meta);
      return;
    }
    case 'step_reset': {
      if (!isObjectRecord(parsed)) return;
      const payload: SseStepResetPayload = {
        thinking: typeof parsed.thinking === 'string' ? parsed.thinking : '',
        content: typeof parsed.content === 'string' ? parsed.content : '',
        blocks: Array.isArray(parsed.blocks) ? (parsed.blocks as TurnBlock[]) : [],
        ...(typeof parsed.attempt === 'number' ? { attempt: parsed.attempt } : {}),
        ...(typeof parsed.max_attempts === 'number' ? { max_attempts: parsed.max_attempts } : {}),
        ...(typeof parsed.delay_ms === 'number' ? { delay_ms: parsed.delay_ms } : {}),
        ...(typeof parsed.reason === 'string' ? { reason: parsed.reason } : {}),
        ...(typeof parsed.detail === 'string' ? { detail: parsed.detail } : {}),
      };
      handlers.onStepReset?.(payload, meta);
      return;
    }
    case 'tool_call_start': {
      if (!isObjectRecord(parsed)) return;
      handlers.onToolCallStart?.(parsed as unknown as SseToolCallStartPayload, meta);
      return;
    }
    case 'tool_call_result': {
      if (!isObjectRecord(parsed)) return;
      handlers.onToolCallResult?.(parsed as unknown as SseToolCallResultPayload, meta);
      return;
    }
    case 'wakeup_block': {
      if (!isObjectRecord(parsed)) return;
      handlers.onWakeupBlock?.(parsed as unknown as SseWakeupBlockPayload, meta);
      return;
    }
    case 'title_updated': {
      if (!isObjectRecord(parsed)) return;
      handlers.onTitleUpdated?.(parsed as unknown as SseTitleUpdatedPayload, meta);
      return;
    }
    case 'context_usage': {
      if (!isObjectRecord(parsed)) return;
      handlers.onContextUsage?.(parsed as unknown as SseContextUsagePayload, meta);
      return;
    }
    case 'compacted': {
      if (!isObjectRecord(parsed)) return;
      handlers.onCompacted?.(parsed as unknown as SseCompactedPayload, meta);
      return;
    }
    case 'done': {
      if (!isObjectRecord(parsed)) return;
      handlers.onDone?.(parsed as unknown as SseDonePayload, meta);
      return;
    }
    case 'error': {
      if (isObjectRecord(parsed) && typeof parsed.message === 'string') {
        handlers.onError?.(parsed as unknown as SseErrorPayload, meta);
        return;
      }
      handlers.onError?.({ message: rawData || 'Stream error' }, meta);
      return;
    }
    default:
      return;
  }
}

function dispatchGlobalEvent(
  eventName: string,
  rawData: string,
  handlers: GlobalEventHandlers,
): void {
  const parsed = parseJsonSafe(rawData);

  switch (eventName) {
    case 'terminal_updated': {
      if (!isObjectRecord(parsed)) return;
      handlers.onTerminalUpdated?.(parsed as unknown as TerminalSummary);
      return;
    }
    case 'terminal_removed': {
      if (!isObjectRecord(parsed) || typeof parsed.id !== 'string') return;
      handlers.onTerminalRemoved?.({ id: parsed.id });
      return;
    }
    case 'projects_changed': {
      handlers.onProjectsChanged?.();
      return;
    }
    case 'title_updated': {
      if (!isObjectRecord(parsed)) return;
      handlers.onTitleUpdated?.(parsed as unknown as SseTitleUpdatedPayload);
      return;
    }
    case 'chat_created': {
      if (!isObjectRecord(parsed) || typeof parsed.id !== 'string') return;
      handlers.onChatCreated?.(parsed as unknown as ChatSummary);
      return;
    }
    case 'chat_updated': {
      if (!isObjectRecord(parsed) || typeof parsed.id !== 'string') return;
      handlers.onChatUpdated?.(parsed as unknown as ChatSummary);
      return;
    }
    case 'chat_deleted': {
      if (!isObjectRecord(parsed) || typeof parsed.id !== 'string') return;
      handlers.onChatDeleted?.({ id: parsed.id });
      return;
    }
    case 'subagent_updated': {
      if (!isObjectRecord(parsed) || typeof parsed.id !== 'string') return;
      handlers.onSubagentUpdated?.(parsed as unknown as ChatSummary);
      return;
    }
    case 'subagents_removed': {
      if (
        !isObjectRecord(parsed) ||
        typeof parsed.root_chat_id !== 'string' ||
        !Array.isArray(parsed.chat_ids)
      ) {
        return;
      }
      handlers.onSubagentsRemoved?.(
        parsed as unknown as { root_chat_id: string; chat_ids: string[] },
      );
      return;
    }
    case 'subagent_messages_rewound': {
      if (
        !isObjectRecord(parsed) ||
        typeof parsed.root_chat_id !== 'string' ||
        typeof parsed.chat_id !== 'string' ||
        typeof parsed.from_seq !== 'number'
      ) {
        return;
      }
      handlers.onSubagentMessagesRewound?.(
        parsed as unknown as { root_chat_id: string; chat_id: string; from_seq: number },
      );
      return;
    }
    case 'agent_message_sent': {
      if (!isObjectRecord(parsed) || typeof parsed.id !== 'string') return;
      handlers.onAgentMessageSent?.(parsed as unknown as AgentMessage);
      return;
    }
    case 'chat_tasks_updated': {
      if (
        !isObjectRecord(parsed) ||
        typeof parsed.chat_id !== 'string' ||
        !Array.isArray(parsed.tasks)
      ) {
        return;
      }
      handlers.onChatTasksUpdated?.({
        chat_id: parsed.chat_id,
        tasks: parsed.tasks as ChatTask[],
        state: isObjectRecord(parsed.state)
          ? (parsed.state as unknown as ChatTaskState)
          : null,
      });
      return;
    }
    case 'turn_file_changes_updated': {
      if (
        !isObjectRecord(parsed) ||
        typeof parsed.chat_id !== 'string' ||
        typeof parsed.turn_seq !== 'number' ||
        !Array.isArray(parsed.file_changes)
      ) {
        return;
      }
      const touchedPaths = Array.isArray(parsed.touched_paths)
        ? parsed.touched_paths.filter((p): p is string => typeof p === 'string')
        : [];
      handlers.onTurnFileChangesUpdated?.({
        chat_id: parsed.chat_id,
        turn_seq: parsed.turn_seq,
        file_changes: parsed.file_changes as FileChange[],
        touched_paths: touchedPaths,
      });
      return;
    }
    case 'files_changed': {
      if (!isObjectRecord(parsed) || !Array.isArray(parsed.paths)) {
        return;
      }
      const paths = parsed.paths.filter((p): p is string => typeof p === 'string');
      if (paths.length === 0) return;
      handlers.onFilesChanged?.({ paths });
      return;
    }
    case 'active_turns_sync': {
      if (!isObjectRecord(parsed) || !Array.isArray(parsed.turns)) return;
      handlers.onActiveTurnsSync?.(parsed as unknown as SseActiveTurnsSyncPayload);
      return;
    }
    case 'turn_event': {
      if (!isObjectRecord(parsed)) return;
      handlers.onTurnEvent?.(parsed as unknown as SseTurnEventPayload);
      return;
    }
    case 'wakeup_turn_event': {
      if (!isObjectRecord(parsed)) return;
      handlers.onWakeupTurnEvent?.(parsed as unknown as SseWakeupTurnEventPayload);
      return;
    }
    case 'system_update_changed': {
      if (!isObjectRecord(parsed) || !isObjectRecord(parsed.status)) return;
      handlers.onSystemUpdateChanged?.(parsed.status as unknown as SystemUpdateStatus);
      return;
    }
    case 'agent_activity': {
      if (
        !isObjectRecord(parsed) ||
        typeof parsed.chat_id !== 'string' ||
        typeof parsed.last_activity_at_ms !== 'number'
      ) {
        return;
      }
      handlers.onAgentActivity?.({
        chat_id: parsed.chat_id,
        last_activity_at_ms: parsed.last_activity_at_ms,
        queued: Boolean(parsed.queued),
      });
      return;
    }
    case 'chat_work_completed': {
      if (
        !isObjectRecord(parsed) ||
        typeof parsed.chat_id !== 'string' ||
        typeof parsed.title !== 'string' ||
        typeof parsed.preview !== 'string'
      ) {
        return;
      }
      handlers.onChatWorkCompleted?.({
        chat_id: parsed.chat_id,
        root_chat_id: typeof parsed.root_chat_id === 'string' ? parsed.root_chat_id : null,
        is_side_chat: Boolean(parsed.is_side_chat),
        title: parsed.title,
        preview: parsed.preview,
        is_error: Boolean(parsed.is_error),
        notify: Boolean(parsed.notify),
        play_sound: Boolean(parsed.play_sound),
        sound_volume: typeof parsed.sound_volume === 'number' ? parsed.sound_volume : 75,
      });
      return;
    }
    case 'chat_focus_requested': {
      if (!isObjectRecord(parsed) || typeof parsed.chat_id !== 'string') {
        return;
      }
      handlers.onChatFocusRequested?.({
        chat_id: parsed.chat_id,
        root_chat_id: typeof parsed.root_chat_id === 'string' ? parsed.root_chat_id : null,
        is_side_chat: Boolean(parsed.is_side_chat),
        urgent_alert_id:
          typeof parsed.urgent_alert_id === 'string' ? parsed.urgent_alert_id : null,
      });
      return;
    }
    case 'usage_guard_updated': {
      if (!isObjectRecord(parsed) || !isObjectRecord(parsed.status)) {
        return;
      }
      handlers.onUsageGuardUpdated?.(parsed.status as unknown as UsageGuardStatus);
      return;
    }
    case 'urgent_owner_alert': {
      if (
        !isObjectRecord(parsed) ||
        typeof parsed.alert_id !== 'string' ||
        typeof parsed.chat_id !== 'string'
      ) {
        return;
      }
      handlers.onUrgentOwnerAlert?.({
        alert_id: parsed.alert_id,
        chat_id: parsed.chat_id,
        root_chat_id: typeof parsed.root_chat_id === 'string' ? parsed.root_chat_id : null,
        is_side_chat: Boolean(parsed.is_side_chat),
        chat_title: typeof parsed.chat_title === 'string' ? parsed.chat_title : 'Chat',
        reason: typeof parsed.reason === 'string' ? parsed.reason : '',
        duration_secs: typeof parsed.duration_secs === 'number' ? parsed.duration_secs : 300,
        sound_volume: typeof parsed.sound_volume === 'number' ? parsed.sound_volume : 85,
        created_at: typeof parsed.created_at === 'string' ? parsed.created_at : '',
      });
      return;
    }
    case 'tool_approval_required': {
      if (
        !isObjectRecord(parsed) ||
        typeof parsed.chat_id !== 'string' ||
        typeof parsed.tool_call_id !== 'string'
      ) {
        return;
      }
      handlers.onToolApprovalRequired?.(parsed as unknown as PendingApprovalInfo);
      return;
    }
    case 'tool_approval_resolved': {
      if (
        !isObjectRecord(parsed) ||
        typeof parsed.chat_id !== 'string' ||
        typeof parsed.tool_call_id !== 'string'
      ) {
        return;
      }
      handlers.onToolApprovalResolved?.({
        chat_id: parsed.chat_id,
        tool_call_id: parsed.tool_call_id,
        decision: typeof parsed.decision === 'string' ? parsed.decision : 'cancelled',
      });
      return;
    }
    default:
      return;
  }
}

async function readSseStream(
  body: ReadableStream<Uint8Array>,
  onEvent: (eventName: string, rawData: string, eventId?: string) => void,
  signal?: AbortSignal,
  idleTimeoutMs?: number,
): Promise<void> {
  const reader = body.getReader();
  const decoder = new TextDecoder();
  let buffer = '';
  let eventName = 'message';
  let eventId = '';
  let dataLines: string[] = [];

  const processLine = (rawLine: string): void => {
    const line = rawLine.endsWith('\r') ? rawLine.slice(0, -1) : rawLine;

    if (line === '') {
      if (dataLines.length > 0) {
        onEvent(eventName, dataLines.join('\n'), eventId || undefined);
        eventName = 'message';
        eventId = '';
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
    } else if (field === 'id') {
      eventId = value;
    } else if (field === 'data') {
      dataLines.push(value);
    }
  };

  let idleTimer: ReturnType<typeof setTimeout> | null = null;
  let timedOut = false;

  const clearIdleTimer = (): void => {
    if (idleTimer !== null) {
      clearTimeout(idleTimer);
      idleTimer = null;
    }
  };

  const resetIdleTimer = (): void => {
    clearIdleTimer();
    if (!idleTimeoutMs || idleTimeoutMs <= 0) return;
    idleTimer = setTimeout(() => {
      timedOut = true;
      void reader.cancel().catch(() => {});
    }, idleTimeoutMs);
  };

  try {
    while (true) {
      if (signal?.aborted) {
        await reader.cancel();
        break;
      }
      resetIdleTimer();
      const { value, done } = await reader.read();
      clearIdleTimer();
      if (timedOut) {
        throw new Error('SSE stream idle timeout');
      }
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

    if (!signal?.aborted) {
      if (buffer.length > 0) {
        processLine(buffer);
      }
      if (dataLines.length > 0) {
        onEvent(eventName, dataLines.join('\n'), eventId || undefined);
      }
    }
  } finally {
    clearIdleTimer();
    reader.releaseLock();
  }
}

function waitWithAbort(ms: number, signal?: AbortSignal): Promise<void> {
  if (signal?.aborted) return Promise.resolve();
  return new Promise((resolve) => {
    const onAbort = (): void => {
      clearTimeout(timer);
      resolve();
    };
    const timer = setTimeout(() => {
      signal?.removeEventListener('abort', onAbort);
      resolve();
    }, ms);
    signal?.addEventListener('abort', onAbort, { once: true });
  });
}

export const api = {
  health(): Promise<{ ok: boolean }> {
    return request<{ ok: boolean }>('/health');
  },

  readFile(path: string, chatId?: string | null): Promise<FileReadResponse> {
    const params = new URLSearchParams({ path });
    if (chatId) params.set('chat_id', chatId);
    return request<FileReadResponse>(`/files/read?${params.toString()}`);
  },

  revealFileInExplorer(path: string, chatId?: string | null): Promise<{ ok: boolean }> {
    return request<{ ok: boolean }>('/files/reveal', {
      method: 'POST',
      body: JSON.stringify({
        path,
        ...(chatId ? { chat_id: chatId } : {}),
      }),
    });
  },

  filePreviewUrl(
    absPath: string,
    options?: { root?: string | null; rev?: number | null },
  ): string {
    return buildFilePreviewUrl(absPath, options);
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

  listProjects(): Promise<Project[]> {
    return request<Project[]>('/projects');
  },

  createProject(body: { path: string; name?: string }): Promise<Project> {
    return request<Project>('/projects', {
      method: 'POST',
      body: JSON.stringify(body),
    });
  },

  updateProject(id: string, body: { name: string }): Promise<Project> {
    return request<Project>(`/projects/${encodeURIComponent(id)}`, {
      method: 'PATCH',
      body: JSON.stringify(body),
    });
  },

  deleteProject(id: string): Promise<{ ok: boolean }> {
    return request<{ ok: boolean }>(`/projects/${encodeURIComponent(id)}`, {
      method: 'DELETE',
    });
  },

  pickProjectFolder(): Promise<{ path: string | null }> {
    return request<{ path: string | null }>('/projects/pick-folder', {
      method: 'POST',
    });
  },

  openRulesFolder(): Promise<{ ok: boolean }> {
    return request<{ ok: boolean }>('/open-rules-folder', {
      method: 'POST',
    });
  },

  listTerminals(chatId?: string): Promise<TerminalSummary[]> {
    const query = chatId ? `?chat_id=${encodeURIComponent(chatId)}` : '';
    return request<TerminalSummary[]>(`/terminals${query}`);
  },

  killOrDismissTerminal(id: string): Promise<{ ok: boolean }> {
    return request<{ ok: boolean }>(`/terminals/${encodeURIComponent(id)}`, {
      method: 'DELETE',
    });
  },

  sendTerminalStdin(id: string, input: string): Promise<{ ok: boolean }> {
    return request<{ ok: boolean }>(`/terminals/${encodeURIComponent(id)}/stdin`, {
      method: 'POST',
      body: JSON.stringify({ input }),
    });
  },

  listChats(): Promise<ChatSummary[]> {
    return request<ChatSummary[]>('/chats');
  },

  listSideChats(): Promise<ChatSummary[]> {
    return request<ChatSummary[]>('/side-chats');
  },

  createChat(body?: CreateChatRequest): Promise<ChatSummary> {
    return request<ChatSummary>('/chats', {
      method: 'POST',
      body: body ? JSON.stringify(body) : undefined,
    });
  },

  getChat(chatId: string, options?: { compactTools?: boolean }): Promise<ChatDetailResponse> {
    const query = options?.compactTools !== false ? '?compact_tools=1' : '';
    return request<ChatDetailResponse>(`/chats/${encodeURIComponent(chatId)}${query}`);
  },

  getChatSubagents(
    chatId: string,
    options?: { compact?: boolean },
  ): Promise<SubagentSwarmResponse> {
    const query = options?.compact !== false ? '?compact=1' : '';
    return request<SubagentSwarmResponse>(
      `/chats/${encodeURIComponent(chatId)}/subagents${query}`,
    );
  },

  async listChatTasks(chatId: string): Promise<ChatTask[]> {
    try {
      return await request<ChatTask[]>(`/chats/${encodeURIComponent(chatId)}/tasks`);
    } catch (err) {
      if ((err as { status?: number })?.status === 404) {
        return [];
      }
      throw err;
    }
  },

  async getChatTaskState(chatId: string): Promise<ChatTaskState | null> {
    try {
      return await request<ChatTaskState | null>(
        `/chats/${encodeURIComponent(chatId)}/tasks/state`,
      );
    } catch (err) {
      if ((err as { status?: number })?.status === 404) {
        return null;
      }
      throw err;
    }
  },

  createChatTask(chatId: string, content: string): Promise<ChatTask> {
    return request<ChatTask>(`/chats/${encodeURIComponent(chatId)}/tasks`, {
      method: 'POST',
      body: JSON.stringify({ content }),
    });
  },

  updateChatTask(
    chatId: string,
    taskId: string,
    patch: { content?: string; completed?: boolean },
  ): Promise<ChatTask> {
    return request<ChatTask>(
      `/chats/${encodeURIComponent(chatId)}/tasks/${encodeURIComponent(taskId)}`,
      {
        method: 'PATCH',
        body: JSON.stringify(patch),
      },
    );
  },

  deleteChatTask(chatId: string, taskId: string): Promise<{ deleted: boolean }> {
    return request<{ deleted: boolean }>(
      `/chats/${encodeURIComponent(chatId)}/tasks/${encodeURIComponent(taskId)}`,
      {
        method: 'DELETE',
      },
    );
  },

  clearCompletedChatTasks(chatId: string): Promise<{ removed: number }> {
    return request<{ removed: number }>(
      `/chats/${encodeURIComponent(chatId)}/tasks/clear-completed`,
      {
        method: 'POST',
      },
    );
  },

  getToolCallDetail(
    chatId: string,
    messageId: string,
    toolCallId: string,
  ): Promise<ToolCallDetailResponse> {
    return request<ToolCallDetailResponse>(
      `/chats/${encodeURIComponent(chatId)}/messages/${encodeURIComponent(messageId)}/tool-calls/${encodeURIComponent(toolCallId)}`,
    );
  },

  updateEventsWatch(
    subscriberId: string,
    chatIds: string[],
  ): Promise<{ live_turns: LiveTurnSnapshot[] }> {
    return request<{ live_turns: LiveTurnSnapshot[] }>('/events/watch', {
      method: 'PUT',
      body: JSON.stringify({ subscriber_id: subscriberId, chat_ids: chatIds }),
    });
  },

  createSideChat(
    id: string,
    body?: CreateSideChatRequest,
  ): Promise<ChatSummary> {
    return request<ChatSummary>(`/chats/${encodeURIComponent(id)}/side-chats`, {
      method: 'POST',
      body: JSON.stringify(body ?? {}),
    });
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

  rewindChat(id: string, message_seq: number, tool_call_id?: string): Promise<RewindResponse> {
    return request<RewindResponse>(`/chats/${encodeURIComponent(id)}/rewind`, {
      method: 'POST',
      body: JSON.stringify({ message_seq, ...(tool_call_id ? { tool_call_id } : {}) }),
    });
  },

  stopChat(id: string): Promise<{ stopped: boolean; stopped_count?: number }> {
    return request<{ stopped: boolean; stopped_count?: number }>(
      `/chats/${encodeURIComponent(id)}/stop`,
      {
        method: 'POST',
      },
    );
  },

  waitChatTitle(id: string): Promise<SseTitleUpdatedPayload> {
    return request<SseTitleUpdatedPayload>(`/chats/${encodeURIComponent(id)}/title/wait`);
  },

  submitChatChoice(
    chatId: string,
    toolCallId: string,
    selection: string,
  ): Promise<{ ok: boolean; selection: string }> {
    return request<{ ok: boolean; selection: string }>(
      `/chats/${encodeURIComponent(chatId)}/choice`,
      {
        method: 'POST',
        body: JSON.stringify({ tool_call_id: toolCallId, selection }),
      },
    );
  },

  submitToolApproval(
    chatId: string,
    toolCallId: string,
    decision: ApprovalDecision,
  ): Promise<{ ok: boolean; decision: ApprovalDecision }> {
    return request<{ ok: boolean; decision: ApprovalDecision }>(
      `/chats/${encodeURIComponent(chatId)}/tool-approval`,
      {
        method: 'POST',
        body: JSON.stringify({ tool_call_id: toolCallId, decision }),
      },
    );
  },

  listMcpServers(): Promise<McpServerDto[]> {
    return request<McpServerDto[]>('/mcp-servers');
  },

  listLocalPorts(): Promise<LocalPortInfo[]> {
    return request<LocalPortInfo[]>('/browser/ports');
  },

  createMcpServer(input: SaveMcpServerInput): Promise<McpServerDto> {
    return request<McpServerDto>('/mcp-servers', {
      method: 'POST',
      body: JSON.stringify(input),
    });
  },

  updateMcpServer(id: string, input: Partial<SaveMcpServerInput>): Promise<McpServerDto> {
    return request<McpServerDto>(`/mcp-servers/${encodeURIComponent(id)}`, {
      method: 'PATCH',
      body: JSON.stringify(input),
    });
  },

  deleteMcpServer(id: string): Promise<{ ok: boolean }> {
    return request<{ ok: boolean }>(`/mcp-servers/${encodeURIComponent(id)}`, {
      method: 'DELETE',
    });
  },

  reconnectMcpServer(id: string): Promise<McpServerDto> {
    return request<McpServerDto>(`/mcp-servers/${encodeURIComponent(id)}/reconnect`, {
      method: 'POST',
    });
  },

  getSttStatus(): Promise<SttStatusResponse> {
    return request<SttStatusResponse>('/stt/status');
  },

  startSttRecording(ownerKey?: string): Promise<SttStartResponse> {
    return request<SttStartResponse>('/stt/start', {
      method: 'POST',
      body: ownerKey ? JSON.stringify({ owner_key: ownerKey }) : undefined,
    });
  },

  stopSttRecording(): Promise<SttStopResponse> {
    return request<SttStopResponse>('/stt/stop', {
      method: 'POST',
    });
  },

  cancelSttRecording(): Promise<SttCancelResponse> {
    return request<SttCancelResponse>('/stt/cancel', {
      method: 'POST',
    });
  },

  async sendChatStream(
    chatId: string,
    body: SendMessageRequest,
    handlers: ChatStreamHandlers,
    signal?: AbortSignal,
  ): Promise<void> {
    const response = await fetch(`${API_BASE}/chats/${encodeURIComponent(chatId)}/send`, {
      method: 'POST',
      credentials: 'include',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
      signal,
    });

    if (!response.ok) {
      if (response.status === 401) {
        notifyRemoteUnauthorized();
      }
      const rawText = await response.text();
      const parsed = parseJsonSafe(rawText);
      throw new Error(extractErrorMessage(response.status, response.statusText, rawText, parsed));
    }

    if (!response.body) {
      throw new Error('Streaming response body is unavailable');
    }

    handlers.onStreamOpen?.();

    await readSseStream(
      response.body,
      (eventName, rawData, eventId) => dispatchSseEvent(eventName, rawData, handlers, eventId),
      signal,
    );
  },

  async streamPrompter(
    body: PrompterStreamRequest,
    handlers: PrompterStreamHandlers,
    signal?: AbortSignal,
  ): Promise<void> {
    const response = await fetch(`${API_BASE}/prompter/stream`, {
      method: 'POST',
      credentials: 'include',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
      signal,
    });

    if (response.status === 401) {
      notifyRemoteUnauthorized();
    }

    if (!response.ok) {
      const rawText = await response.text();
      const parsed = parseJsonSafe(rawText);
      if (response.status === 423) {
        const lockedStatus =
          isObjectRecord(parsed) && isObjectRecord(parsed.status)
            ? (parsed.status as unknown as UsageGuardStatus)
            : null;
        notifyUsageLocked(lockedStatus);
      }
      throw new Error(extractErrorMessage(response.status, response.statusText, rawText, parsed));
    }

    if (!response.body) {
      throw new Error('Empty response body from prompter stream');
    }

    await readSseStream(
      response.body,
      (eventName, rawData) => {
        let data: unknown;
        try {
          data = JSON.parse(rawData) as unknown;
        } catch {
          return;
        }
        if (!isObjectRecord(data)) return;

        switch (eventName) {
          case 'thinking_delta': {
            if (typeof data.delta === 'string') {
              handlers.onThinkingDelta?.(data.delta);
            }
            return;
          }
          case 'content_delta': {
            if (typeof data.delta === 'string') {
              handlers.onContentDelta?.(data.delta);
            }
            return;
          }
          case 'done': {
            handlers.onDone?.(Boolean(data.stopped));
            return;
          }
          case 'error': {
            const msg =
              typeof data.message === 'string' && data.message
                ? data.message
                : 'Prompter stream error';
            handlers.onError?.(msg);
            return;
          }
          default:
            return;
        }
      },
      signal,
    );
  },

  async compactChat(
    chatId: string,
    focus: string,
    onEvent: (ev: StreamEvent, meta?: SseEventMeta) => void,
    signal?: AbortSignal,
    onStreamOpen?: () => void,
  ): Promise<void> {
    const response = await fetch(`${API_BASE}/chats/${encodeURIComponent(chatId)}/compact`, {
      method: 'POST',
      credentials: 'include',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ focus }),
      signal,
    });

    if (!response.ok) {
      if (response.status === 401) {
        notifyRemoteUnauthorized();
      }
      const rawText = await response.text();
      const parsed = parseJsonSafe(rawText);
      throw new Error(extractErrorMessage(response.status, response.statusText, rawText, parsed));
    }

    if (!response.body) {
      throw new Error('Streaming response body is unavailable');
    }

    onStreamOpen?.();

    await readSseStream(
      response.body,
      (eventName, rawData, eventId) => {
        const parsed = parseJsonSafe(rawData);
        const meta = parseSseEventId(eventId);
        switch (eventName) {
          case 'user_saved': {
            if (!isObjectRecord(parsed)) return;
            const message =
              'message' in parsed ? (parsed.message as Message) : (parsed as unknown as Message);
            onEvent({ event: 'user_saved', data: { message } as SseUserSavedPayload }, meta);
            return;
          }
          case 'stage': {
            if (!isObjectRecord(parsed)) return;
            onEvent({ event: 'stage', data: parsed as unknown as SseStagePayload }, meta);
            return;
          }
          case 'thinking': {
            if (!isObjectRecord(parsed) || typeof parsed.delta !== 'string' || !parsed.delta) return;
            onEvent({ event: 'thinking', data: { delta: parsed.delta } as SseDeltaPayload }, meta);
            return;
          }
          case 'content': {
            if (!isObjectRecord(parsed) || typeof parsed.delta !== 'string' || !parsed.delta) return;
            onEvent({ event: 'content', data: { delta: parsed.delta } as SseDeltaPayload }, meta);
            return;
          }
          case 'step_reset': {
            if (!isObjectRecord(parsed)) return;
            const payload: SseStepResetPayload = {
              thinking: typeof parsed.thinking === 'string' ? parsed.thinking : '',
              content: typeof parsed.content === 'string' ? parsed.content : '',
              blocks: Array.isArray(parsed.blocks) ? (parsed.blocks as TurnBlock[]) : [],
              ...(typeof parsed.attempt === 'number' ? { attempt: parsed.attempt } : {}),
              ...(typeof parsed.max_attempts === 'number' ? { max_attempts: parsed.max_attempts } : {}),
              ...(typeof parsed.delay_ms === 'number' ? { delay_ms: parsed.delay_ms } : {}),
              ...(typeof parsed.reason === 'string' ? { reason: parsed.reason } : {}),
              ...(typeof parsed.detail === 'string' ? { detail: parsed.detail } : {}),
            };
            onEvent({ event: 'step_reset', data: payload }, meta);
            return;
          }
          case 'tool_call_start': {
            if (!isObjectRecord(parsed)) return;
            onEvent(
              {
                event: 'tool_call_start',
                data: parsed as unknown as SseToolCallStartPayload,
              },
              meta,
            );
            return;
          }
          case 'tool_call_result': {
            if (!isObjectRecord(parsed)) return;
            onEvent(
              {
                event: 'tool_call_result',
                data: parsed as unknown as SseToolCallResultPayload,
              },
              meta,
            );
            return;
          }
          case 'wakeup_block': {
            if (!isObjectRecord(parsed)) return;
            onEvent(
              {
                event: 'wakeup_block',
                data: parsed as unknown as SseWakeupBlockPayload,
              },
              meta,
            );
            return;
          }
          case 'title_updated': {
            if (!isObjectRecord(parsed)) return;
            onEvent(
              {
                event: 'title_updated',
                data: parsed as unknown as SseTitleUpdatedPayload,
              },
              meta,
            );
            return;
          }
          case 'context_usage': {
            if (!isObjectRecord(parsed)) return;
            onEvent(
              {
                event: 'context_usage',
                data: parsed as unknown as SseContextUsagePayload,
              },
              meta,
            );
            return;
          }
          case 'compacted': {
            if (!isObjectRecord(parsed)) return;
            onEvent(
              {
                event: 'compacted',
                data: parsed as unknown as SseCompactedPayload,
              },
              meta,
            );
            return;
          }
          case 'done': {
            if (!isObjectRecord(parsed)) return;
            onEvent({ event: 'done', data: parsed as unknown as SseDonePayload }, meta);
            return;
          }
          case 'error': {
            if (isObjectRecord(parsed) && typeof parsed.message === 'string') {
              onEvent({ event: 'error', data: parsed as unknown as SseErrorPayload }, meta);
              return;
            }
            onEvent({ event: 'error', data: { message: rawData || 'Stream error' } }, meta);
            return;
          }
          default:
            return;
        }
      },
      signal,
    );
  },

  getSystemUpdateStatus(signal?: AbortSignal): Promise<SystemUpdateStatus> {
    return request<SystemUpdateStatus>('/system/update-status', signal ? { signal } : undefined);
  },

  requestSystemRestart(body: SystemRestartRequest): Promise<SystemUpdateStatus> {
    return request<SystemUpdateStatus>('/system/restart', {
      method: 'POST',
      body: JSON.stringify(body),
    });
  },

  getSystemActivity(): Promise<SystemActivityResponse> {
    return request<SystemActivityResponse>('/system/activity');
  },

  getSystemSettings(signal?: AbortSignal): Promise<SystemSettings> {
    return request<SystemSettings>('/system/settings', signal ? { signal } : undefined);
  },

  updateSystemSettings(body: UpdateSystemSettingsRequest): Promise<SystemSettings> {
    return request<SystemSettings>('/system/settings', {
      method: 'PUT',
      body: JSON.stringify(body),
    });
  },

  testCompletionNotification(): Promise<TestNotificationResponse> {
    return request<TestNotificationResponse>('/system/notifications/test', {
      method: 'POST',
    });
  },

  async uploadNotificationSound(file: File): Promise<SystemSettings> {
    const res = await fetch(`${API_BASE}/system/notifications/sound`, {
      method: 'POST',
      credentials: 'same-origin',
      headers: {
        'X-Filename': encodeURIComponent(file.name),
      },
      body: file,
    });
    if (res.status === 401) {
      notifyRemoteUnauthorized();
    }
    if (!res.ok) {
      let msg = `${res.status} ${res.statusText}`;
      try {
        const parsed = (await res.json()) as { error?: string };
        if (parsed?.error) msg = parsed.error;
      } catch {
        // Keep status text when body is not JSON.
      }
      throw new Error(msg);
    }
    return (await res.json()) as SystemSettings;
  },

  deleteNotificationSound(): Promise<SystemSettings> {
    return request<SystemSettings>('/system/notifications/sound', {
      method: 'DELETE',
    });
  },

  async subscribeGlobalEvents(
    handlers: GlobalEventHandlers,
    signal?: AbortSignal,
    options?: { selective?: boolean; getInitialWatchIds?: () => string[] },
  ): Promise<void> {
    const SSE_CONNECT_TIMEOUT_MS = 10_000;
    const SSE_IDLE_TIMEOUT_MS = 45_000;
    let backoffMs = 500;

    while (!signal?.aborted) {
      let connected = false;
      const attemptController = new AbortController();
      const onParentAbort = (): void => attemptController.abort();
      signal?.addEventListener('abort', onParentAbort, { once: true });
      const connectTimer = setTimeout(() => attemptController.abort(), SSE_CONNECT_TIMEOUT_MS);

      try {
        let eventsPath = '/events';
        if (options?.selective) {
          const params = new URLSearchParams({ selective: '1' });
          const watchIds = (options.getInitialWatchIds?.() ?? []).filter(Boolean);
          if (watchIds.length > 0) {
            params.set('watch', watchIds.join(','));
          }
          eventsPath = `/events?${params.toString()}`;
        }

        const response = await fetch(`${API_BASE}${eventsPath}`, {
          credentials: 'include',
          headers: { Accept: 'text/event-stream' },
          signal: attemptController.signal,
        });
        clearTimeout(connectTimer);

        if (response.status === 401) {
          notifyRemoteUnauthorized();
          return;
        }

        if (!response.ok || !response.body) {
          throw new Error(`Global events connection failed (${response.status})`);
        }

        connected = true;
        backoffMs = 500;
        handlers.onConnect?.();
        await readSseStream(
          response.body,
          (eventName, rawData) => dispatchGlobalEvent(eventName, rawData, handlers),
          attemptController.signal,
          SSE_IDLE_TIMEOUT_MS,
        );
      } catch (err) {
        if (signal?.aborted) {
          if (connected) {
            handlers.onDisconnect?.();
          }
          return;
        }
        // Per-attempt connect/idle aborts fall through to reconnect cleanly.
        void err;
      } finally {
        clearTimeout(connectTimer);
        signal?.removeEventListener('abort', onParentAbort);
      }

      if (connected) {
        handlers.onDisconnect?.();
      }

      if (signal?.aborted) {
        return;
      }

      await waitWithAbort(backoffMs, signal);
      backoffMs = Math.min(backoffMs * 2, 5000);
    }
  },

  getRulesCatalog(params?: {
    profile?: string | null;
    project_id?: string | null;
  }): Promise<RulesCatalogResponse> {
    const query = new URLSearchParams();
    if (params?.profile) query.set('profile', params.profile);
    if (params?.project_id) query.set('project_id', params.project_id);
    const qs = query.toString();
    return request<RulesCatalogResponse>(`/rules/catalog${qs ? `?${qs}` : ''}`);
  },

  pickRuleFile(): Promise<{ path: string | null }> {
    return request<{ path: string | null }>('/rules/pick-file', {
      method: 'POST',
    });
  },

  getUsageStatus(): Promise<UsageGuardStatus> {
    return request<UsageGuardStatus>('/usage/status');
  },

  postUsageHeartbeat(clientId: string, visible: boolean): Promise<UsageGuardStatus> {
    return request<UsageGuardStatus>('/usage/heartbeat', {
      method: 'POST',
      body: JSON.stringify({ client_id: clientId, visible }),
    });
  },

  sendUsageHeartbeatBeacon(clientId: string, visible: boolean): void {
    const payload = JSON.stringify({ client_id: clientId, visible });
    try {
      if (typeof navigator !== 'undefined' && typeof navigator.sendBeacon === 'function') {
        const blob = new Blob([payload], { type: 'application/json' });
        if (navigator.sendBeacon(`${API_BASE}/usage/heartbeat`, blob)) {
          return;
        }
      }
    } catch {
      // Fall back to keepalive fetch below.
    }
    try {
      void fetch(`${API_BASE}/usage/heartbeat`, {
        method: 'POST',
        credentials: 'include',
        headers: { 'Content-Type': 'application/json' },
        body: payload,
        keepalive: true,
      });
    } catch {
      // Ignore unload fetch failures.
    }
  },

  claimUrgentAlert(alertId: string): Promise<ClaimUrgentResponse> {
    return request<ClaimUrgentResponse>(
      `/usage/urgent/${encodeURIComponent(alertId)}/claim`,
      { method: 'POST' },
    );
  },

  dismissUrgentSession(): Promise<UsageGuardStatus> {
    return request<UsageGuardStatus>('/usage/urgent/dismiss', {
      method: 'POST',
    });
  },
};
