export const CONTEXT_WINDOW_LIMIT_TOKENS = 256_000;

export type ReasoningLevel = 'off' | 'low' | 'medium' | 'high';

export type AccessMode = 'all' | 'read_only';

export type ApprovalDecision = 'approve' | 'deny';

export interface PendingApprovalInfo {
  chat_id: string;
  tool_call_id: string;
  tool_name: string;
  action:
    | 'powershell'
    | 'powershell_detached'
    | 'background_terminal'
    | 'terminal_stdin'
    | 'terminal_kill'
    | string;
  command: string;
  cwd?: string | null;
  terminal_id?: string | null;
  input?: string | null;
  detached?: boolean;
  wake_on_exit?: boolean;
}

export interface ToolApprovalResolvedPayload {
  chat_id: string;
  tool_call_id: string;
  decision: 'approve' | 'deny' | 'cancelled' | string;
}

export type StageName =
  | 'building_prompt'
  | 'sending_request'
  | 'waiting_response'
  | 'compacting'
  | 'thinking'
  | 'running_tool'
  | 'streaming';

export interface Compaction {
  id: string;
  chat_id: string;
  after_seq: number;
  after_block_idx?: number | null;
  focus?: string;
  summary: string;
  tokens_before: number;
  tokens_after: number;
  created_at: string;
}

export interface StageTiming {
  stage: StageName;
  label: string;
  duration_ms: number;
}

export interface TurnTimings {
  stages: StageTiming[];
  total_ms: number;
}

export type TurnBlock =
  | { type: 'thinking'; content: string }
  | { type: 'content'; content: string }
  | {
      type: 'tool_call';
      id: string;
      name: string;
      summary: string;
      arguments: string;
      result?: string | null;
      is_error: boolean;
      duration_ms?: number | null;
      image?: MessageImage | null;
      images?: MessageImage[];
      truncated?: boolean;
    }
  | {
      type: 'wakeup';
      wakeup_source: string;
      content: string;
    }
  | {
      type: 'retry';
      attempt: number;
      max_attempts?: number | null;
      delay_ms: number;
      reason: string;
      detail?: string | null;
    };

export interface Project {
  id: string;
  name: string;
  path: string;
  created_at: string;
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

export interface RuleOverrides {
  add?: string[];
  exclude?: string[];
}

export interface RuleProfileInfo {
  name: string;
  mode: 'merge' | 'replace';
  exclude: string[];
  rule_count: number;
}

export interface RuleCatalogItem {
  name: string;
  path: string;
  trigger: 'always_on' | 'model_decision';
  description: string;
  source: 'base' | 'project' | 'profile';
}

export interface RulesCatalogResponse {
  profiles: RuleProfileInfo[];
  rules: RuleCatalogItem[];
}

export interface ChatSummary {
  id: string;
  title: string;
  project_id: string | null;
  provider_id: string | null;
  model: string;
  reasoning: ReasoningLevel;
  access_mode?: AccessMode;
  status: 'idle' | 'generating';
  root_chat_id?: string | null;
  parent_chat_id?: string | null;
  agent_name?: string | null;
  agent_role?: string;
  read_only?: boolean;
  can_spawn?: boolean;
  can_create_chat?: boolean;
  include_rules?: boolean;
  rule_profile?: string | null;
  rule_overrides?: RuleOverrides | null;
  allowed_tools?: string[] | null;
  denied_tools?: string[] | null;
  enabled_mcp_servers?: string[];
  spawned_on_root_seq?: number | null;
  is_side_chat?: boolean;
  auto_delete_on_finish?: boolean;
  context_tokens?: number;
  pinned_at?: string | null;
  created_at: string;
  updated_at: string;
}

export interface AgentMessage {
  id: string;
  root_chat_id: string;
  sender_chat_id: string;
  sender_name: string;
  recipient_chat_id: string;
  recipient_name: string;
  content: string;
  origin_root_seq?: number | null;
  created_at: string;
}

export interface SubagentSwarmResponse {
  root_chat_id: string;
  subagents: ChatSummary[];
  side_chats?: ChatSummary[];
  messages: AgentMessage[];
}

export type RightPanelView = 'home' | 'subagents';

export type TaskAutopilotPhase =
  | 'ready'
  | 'working'
  | 'verifying'
  | 'reopened'
  | 'waiting'
  | 'retrying'
  | 'stopped'
  | 'paused'
  | 'verified';

export type TaskVerifyStatus =
  | 'pending'
  | 'running'
  | 'reopened'
  | 'passed'
  | 'blocked';

export interface ChatTask {
  id: string;
  chat_id: string;
  content: string;
  completed: boolean;
  reopened?: boolean;
  reopen_note?: string | null;
  position: number;
  created_at: string;
  updated_at: string;
}

export interface ChatTaskState {
  chat_id: string;
  phase: TaskAutopilotPhase;
  detail: string | null;
  verify_status: TaskVerifyStatus;
  verify_pass_count: number;
  verify_note: string | null;
  waiting_reason: string | null;
  waiting_until: string | null;
  retry_attempt: number;
  retry_at: string | null;
  retry_error: string | null;
  no_progress_wakeups: number;
  updated_at: string;
}

export interface FileChange {
  path: string;
  change_kind: 'created' | 'modified' | 'deleted' | string;
  added_lines: number;
  removed_lines: number;
  is_binary: boolean;
}

export interface FileReadResponse {
  path: string;
  file_name: string;
  directory: string;
  status: 'ok' | 'deleted' | 'binary' | 'too_large' | 'directory' | 'error';
  content?: string | null;
  size_bytes: number;
  line_count: number;
  language: string;
  is_markdown: boolean;
  is_html?: boolean;
  error?: string | null;
}

export interface OpenFileRequest {
  path: string;
  lineStart?: number | null;
  lineEnd?: number | null;
}

export interface SseTurnFileChangesUpdatedPayload {
  chat_id: string;
  turn_seq: number;
  file_changes: FileChange[];
  touched_paths: string[];
}

export interface SseFilesChangedPayload {
  paths: string[];
}

export interface SseChatWorkCompletedPayload {
  chat_id: string;
  root_chat_id?: string | null;
  is_side_chat: boolean;
  title: string;
  preview: string;
  is_error: boolean;
  notify: boolean;
  play_sound: boolean;
  sound_volume: number;
}

export interface SseChatFocusRequestedPayload {
  chat_id: string;
  root_chat_id?: string | null;
  is_side_chat: boolean;
  urgent_alert_id?: string | null;
}

export type UsageGuardMode = 'normal' | 'locked' | 'urgent';

export type UsageLockReason = 'daily_limit' | 'night_curfew' | 'daily_and_night';

export interface UrgentSessionInfo {
  alert_id: string;
  chat_id: string;
  root_chat_id?: string | null;
  is_side_chat: boolean;
  chat_title: string;
  reason: string;
  duration_secs: number;
  claimed_at: string;
  expires_at: string;
  remaining_secs: number;
}

export interface UsageGuardStatus {
  enabled: boolean;
  mode: UsageGuardMode;
  lock_reason: UsageLockReason | null;
  daily_limit_secs: number;
  window_duration_secs: number;
  used_secs: number;
  remaining_secs: number;
  window_started_at: string | null;
  window_resets_at: string | null;
  night_lock_active: boolean;
  night_start_hour: number;
  night_end_hour: number;
  unlocks_at: string | null;
  server_now: string;
  urgent_session: UrgentSessionInfo | null;
}

export interface ClaimUrgentResponse {
  status: UsageGuardStatus;
  opened_in_normal_mode: boolean;
  chat_id: string;
  root_chat_id?: string | null;
  is_side_chat: boolean;
  chat_title: string;
  reason: string;
  duration_secs: number;
}

export interface SseUrgentOwnerAlertPayload {
  alert_id: string;
  chat_id: string;
  root_chat_id?: string | null;
  is_side_chat: boolean;
  chat_title: string;
  reason: string;
  duration_secs: number;
  sound_volume: number;
  created_at: string;
}

export interface LocalPortInfo {
  port: number;
  host: string;
  url: string;
  pid: number;
  process_name: string;
}

export type RightPanelTab =
  | { id: 'graph'; kind: 'graph' }
  | { id: 'tasks'; kind: 'tasks' }
  | { id: string; kind: 'side_chat'; chatId: string }
  | { id: string; kind: 'subagent'; chatId: string }
  | {
      id: string;
      kind: 'file';
      path: string;
      lineStart?: number | null;
      lineEnd?: number | null;
      focusSeq?: number;
    }
  | {
      id: string;
      kind: 'browser';
      url: string;
      viewport?: 'desktop' | 'mobile';
    };

export interface CreateSideChatRequest {
  provider_id?: string | null;
  model?: string;
  reasoning?: ReasoningLevel;
  access_mode?: AccessMode;
}

export interface CreateChatRequest {
  project_id?: string | null;
  provider_id?: string | null;
  model?: string;
  reasoning?: ReasoningLevel;
  access_mode?: AccessMode;
  rule_profile?: string | null;
  rule_overrides?: RuleOverrides | null;
}

export interface UpdateChatRequest {
  title?: string;
  project_id?: string | null;
  provider_id?: string | null;
  model?: string;
  reasoning?: ReasoningLevel;
  access_mode?: AccessMode;
  pinned?: boolean;
  rule_profile?: string | null;
  rule_overrides?: RuleOverrides | null;
}

export interface MessageImage {
  id: string;
  filename: string;
  mime_type: string;
  url: string;
}

export interface ComposerImage {
  id: string;
  filename: string;
  mimeType: string;
  dataBase64: string;
  previewUrl: string;
}

export interface SendMessageImageRequest {
  filename: string;
  mime_type: string;
  data_base64: string;
}

export interface RestoredImage {
  filename: string;
  mime_type: string;
  data_base64: string;
}

export interface LightboxImage {
  src: string;
  alt: string;
  mimeType?: string;
}

export type MessageSegment =
  | { type: 'text'; text: string }
  | { type: 'quote'; text: string };

export type ComposerSegment =
  | { type: 'text'; text: string }
  | { type: 'quote'; id: string; text: string };

export interface QueuedSteerMessage {
  id: string;
  segments: ComposerSegment[];
  images: ComposerImage[];
}

export interface Message {
  id: string;
  chat_id: string;
  seq: number;
  role: 'user' | 'assistant';
  thinking: string;
  content: string;
  segments?: MessageSegment[];
  images?: MessageImage[];
  blocks: TurnBlock[];
  file_changes?: FileChange[];
  wakeup_source?: string | null;
  timings: TurnTimings | null;
  stopped: boolean;
  created_at: string;
}

export interface LiveTurnSnapshot {
  chat_id: string;
  run_id: string;
  last_seq: number;
  active_stage: StageName;
  completed_stages: StageTiming[];
  stage_elapsed_ms: number;
  total_elapsed_ms: number;
  thinking: string;
  content: string;
  blocks: TurnBlock[];
  file_changes?: FileChange[];
  context_tokens?: number;
  pending_approvals?: PendingApprovalInfo[];
}

export interface ChatDetailResponse {
  chat: ChatSummary;
  messages: Message[];
  compactions?: Compaction[];
  live_turn?: LiveTurnSnapshot | null;
}

export interface ToolCallDetailResponse {
  id: string;
  arguments: string;
  result: string | null;
}

export interface SendMessageRequest {
  content: string;
  segments?: MessageSegment[];
  images?: SendMessageImageRequest[];
  provider_id?: string | null;
  model?: string;
  reasoning?: ReasoningLevel;
}

export interface RewindResponse {
  restored_text: string;
  restored_segments?: MessageSegment[];
  restored_images?: RestoredImage[];
  messages: Message[];
  compactions?: Compaction[];
  context_tokens?: number;
}

export type TerminalStatus = 'running' | 'exited' | 'killed';

export interface TerminalSummary {
  id: string;
  chat_id: string;
  command: string;
  cwd: string;
  pid: number;
  status: TerminalStatus;
  exit_code: number | null;
  wake_on_exit: boolean;
  output_tail: string;
  started_at: string;
  duration_ms: number | null;
}

export type LiveTurnBlock =
  | { type: 'thinking'; targetContent: string; displayedContent: string }
  | { type: 'content'; targetContent: string; displayedContent: string }
  | {
      type: 'tool_call';
      id: string;
      name: string;
      summary: string;
      arguments: string;
      result: string | null;
      is_error: boolean;
      duration_ms: number | null;
      image?: MessageImage | null;
      images?: MessageImage[];
      truncated?: boolean;
    }
  | {
      type: 'wakeup';
      wakeup_source: string;
      content: string;
    }
  | {
      type: 'retry';
      attempt: number;
      max_attempts?: number | null;
      delay_ms: number;
      reason: string;
      detail?: string | null;
    };

export interface LiveStreamState {
  activeStage: StageName | null;
  stageStartedAtMs: number;
  totalStartedAtMs: number;
  completedStages: StageTiming[];
  targetThinking: string;
  displayedThinking: string;
  targetContent: string;
  displayedContent: string;
  blocks: LiveTurnBlock[];
  fileChanges: FileChange[];
  isFinishing: boolean;
  pending_approvals?: PendingApprovalInfo[];
}

export interface SseUserSavedPayload {
  message: Message | null;
  unwatched?: boolean;
}

export interface SseStagePayload {
  stage: StageName;
  completed: StageTiming[];
  elapsed_total_ms: number;
}

export interface SseDeltaPayload {
  delta: string;
}

export interface SseToolCallStartPayload {
  id: string;
  name: string;
  summary: string;
  arguments: string;
}

export interface SseToolCallResultPayload {
  id: string;
  result: string;
  is_error: boolean;
  duration_ms: number;
  image?: MessageImage | null;
  images?: MessageImage[];
}

export interface SseWakeupBlockPayload {
  wakeup_source: string;
  content: string;
}

export interface SseTitleUpdatedPayload {
  chat_id: string;
  title: string;
}

export interface SseContextUsagePayload {
  context_tokens: number;
  context_window: number;
}

export interface SseCompactedPayload {
  compaction: Compaction;
  context_tokens: number;
  context_window: number;
}

export interface SseDonePayload {
  message: Message | null;
  timings: TurnTimings;
  stopped: boolean;
  title_pending?: boolean;
  unwatched?: boolean;
}

export interface SseErrorPayload {
  message: string;
  timings?: TurnTimings;
}

export interface SseScopedTurnEventPayload {
  chat_id: string;
  run_id: string;
  seq?: number;
  event: string;
  data: unknown;
}

export type SseWakeupTurnEventPayload = SseScopedTurnEventPayload;
export type SseTurnEventPayload = SseScopedTurnEventPayload;

export interface SseActiveTurnsSyncPayload {
  turns: LiveTurnSnapshot[];
  resync_required?: boolean;
  subscriber_id?: string;
}

export type SseEvent =
  | { event: 'user_saved'; data: SseUserSavedPayload }
  | { event: 'stage'; data: SseStagePayload }
  | { event: 'thinking'; data: SseDeltaPayload }
  | { event: 'content'; data: SseDeltaPayload }
  | { event: 'tool_call_start'; data: SseToolCallStartPayload }
  | { event: 'tool_call_result'; data: SseToolCallResultPayload }
  | { event: 'wakeup_block'; data: SseWakeupBlockPayload }
  | { event: 'title_updated'; data: SseTitleUpdatedPayload }
  | { event: 'context_usage'; data: SseContextUsagePayload }
  | { event: 'compacted'; data: SseCompactedPayload }
  | { event: 'done'; data: SseDonePayload }
  | { event: 'error'; data: SseErrorPayload };

export type McpTransport = 'stdio' | 'http';
export type McpServerStatus = 'connected' | 'connecting' | 'disabled' | 'error' | 'disconnected';

export interface McpToolDto {
  qualified_name: string;
  original_name: string;
  description: string;
  read_only_hint: boolean;
}

export interface McpServerDto {
  id: string;
  name: string;
  transport: McpTransport;
  enabled: boolean;
  command: string;
  args: string[];
  env: Record<string, string>;
  cwd: string;
  url: string;
  headers: Record<string, string>;
  status: McpServerStatus;
  error: string | null;
  tools: McpToolDto[];
  created_at: string;
  updated_at: string;
}

export interface SaveMcpServerInput {
  name: string;
  transport: McpTransport;
  enabled: boolean;
  command: string;
  args: string[];
  env: Record<string, string>;
  cwd: string;
  url: string;
  headers: Record<string, string>;
}

export interface SttStatusResponse {
  available: boolean;
  model_loaded: boolean;
  recording: boolean;
  recording_ms: number;
  owner_key?: string | null;
  transcribing?: boolean;
  error?: string | null;
}

export interface SttStartResponse {
  recording: boolean;
}

export interface SttStopResponse {
  text: string;
  duration_ms: number;
  rms: number;
}

export interface SttCancelResponse {
  cancelled: boolean;
}

export interface SystemUpdateStatus {
  staged_available: boolean;
  staged_modified_at: string | null;
  running_modified_at: string | null;
  active_generating_chats: number;
  stt_recording?: boolean;
  restart_pending: boolean;
  restarting?: boolean;
  auto_restart_when_idle: boolean;
}

export interface SystemRestartRequest {
  mode?: 'when_idle' | 'now' | 'cancel';
  auto_restart_when_idle?: boolean;
}

export interface AgentActivityEntry {
  chat_id: string;
  silent_secs: number;
  last_activity_at_ms: number;
  queued: boolean;
}

export interface SystemActivityResponse {
  generating: AgentActivityEntry[];
}

export interface SystemSettings {
  max_concurrent_subagents: number;
  default_max_concurrent_subagents: number;
  min_concurrent_subagents: number;
  max_concurrent_subagents_limit: number;
  completion_notifications_enabled: boolean;
  completion_sound_enabled: boolean;
  completion_sound_volume: number;
  completion_sound_name?: string | null;
  usage_guard_enabled: boolean;
  settings_path: string;
}

export interface UpdateSystemSettingsRequest {
  max_concurrent_subagents?: number;
  completion_notifications_enabled?: boolean;
  completion_sound_enabled?: boolean;
  completion_sound_volume?: number;
  usage_guard_enabled?: boolean;
}

export interface TestNotificationResponse {
  notified: boolean;
  sound_played: boolean;
  suppressed: boolean;
}

export interface PrompterModelConfig {
  providerId: string | null;
  model: string;
  reasoning: ReasoningLevel;
}

export interface PrompterMessage {
  id: string;
  role: 'user' | 'assistant';
  content: string;
  thinking?: string;
  images?: SendMessageImageRequest[];
  isStreaming?: boolean;
  error?: string | null;
}

export interface PrompterSessionState {
  messages: PrompterMessage[];
  isGenerating: boolean;
  error: string | null;
  editingPrompt: string | null;
}

export interface PrompterMessageInput {
  role: 'user' | 'assistant';
  content: string;
  images?: SendMessageImageRequest[];
}

export interface PrompterStreamRequest {
  chat_id: string | null;
  provider_id: string;
  model: string;
  reasoning: ReasoningLevel;
  messages: PrompterMessageInput[];
  attachment_names?: string[];
}
