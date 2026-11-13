export type ReasoningLevel = 'off' | 'low' | 'medium' | 'high';

export type StageName =
  | 'building_prompt'
  | 'sending_request'
  | 'waiting_response'
  | 'thinking'
  | 'streaming';

export interface StageTiming {
  stage: StageName;
  label: string;
  duration_ms: number;
}

export interface TurnTimings {
  stages: StageTiming[];
  total_ms: number;
}

export interface Provider {
  id: string;
  name: string;
  base_url: string;
  api_key_masked: string;
  has_api_key: boolean;
  selected_models: string[];
  created_at: string;
}

export interface CreateProviderRequest {
  name: string;
  base_url: string;
  api_key: string;
}

export interface UpdateProviderRequest {
  name?: string;
  base_url?: string;
  api_key?: string;
}

export interface ChatSummary {
  id: string;
  title: string;
  provider_id: string | null;
  model: string;
  reasoning: ReasoningLevel;
  status: 'idle' | 'generating';
  created_at: string;
  updated_at: string;
}

export interface CreateChatRequest {
  provider_id?: string | null;
  model?: string;
  reasoning?: ReasoningLevel;
}

export interface UpdateChatRequest {
  title?: string;
  provider_id?: string | null;
  model?: string;
  reasoning?: ReasoningLevel;
}

export interface Message {
  id: string;
  chat_id: string;
  seq: number;
  role: 'user' | 'assistant';
  thinking: string;
  content: string;
  timings: TurnTimings | null;
  stopped: boolean;
  created_at: string;
}

export interface ChatDetailResponse {
  chat: ChatSummary;
  messages: Message[];
}

export interface SendMessageRequest {
  content: string;
  provider_id?: string | null;
  model?: string;
  reasoning?: ReasoningLevel;
}

export interface RewindResponse {
  restored_text: string;
  messages: Message[];
}

export interface LiveStreamState {
  activeStage: StageName | null;
  stageStartedAtMs: number;
  totalStartedAtMs: number;
  completedStages: StageTiming[];
  targetThinking: string;
  displayedThinking: string;
  targetContent: string;
  displayedContent: string;
  isFinishing: boolean;
}

export interface SseUserSavedPayload {
  message: Message;
}

export interface SseStagePayload {
  stage: StageName;
  completed: StageTiming[];
  elapsed_total_ms: number;
}

export interface SseDeltaPayload {
  delta: string;
}

export interface SseTitleUpdatedPayload {
  chat_id: string;
  title: string;
}

export interface SseDonePayload {
  message: Message | null;
  timings: TurnTimings;
  stopped: boolean;
  title_pending?: boolean;
}

export interface SseErrorPayload {
  message: string;
  timings?: TurnTimings;
}

export type SseEvent =
  | { event: 'user_saved'; data: SseUserSavedPayload }
  | { event: 'stage'; data: SseStagePayload }
  | { event: 'thinking'; data: SseDeltaPayload }
  | { event: 'content'; data: SseDeltaPayload }
  | { event: 'title_updated'; data: SseTitleUpdatedPayload }
  | { event: 'done'; data: SseDonePayload }
  | { event: 'error'; data: SseErrorPayload };
