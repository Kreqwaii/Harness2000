// Shared API models (mirror backend/src/db/models.rs).

export interface Provider {
  id: string;
  name: string;
  base_url: string;
  api_key: string;
  created_at: string;
}

export interface Project {
  id: string;
  name: string;
  memory_path: string | null;
  created_at: string;
}

export type Reasoning = 'low' | 'medium' | 'high';

export type ToolsMode = 'standard' | 'omni';

export interface Agent {
  id: string;
  project_id: string | null;
  provider_id: string;
  model: string;
  reasoning: Reasoning;
  tools_mode: ToolsMode;
  name: string;
  status: string;
  created_at: string;
}

export interface Message {
  id: string;
  agent_id: string;
  role: string;
  content: string;
  thinking: string | null;
  tool_calls?: string | null;
  timestamp: string;
}

export interface PluginInfo {
  name: string;
  version: string;
  routes: [string, string][];
}

export interface Layout {
  id: string;
  name: string;
  config_json: string;
  created_at: string;
}

export type HarnessEvent =
  | { type: 'agent_status'; agent_id: string; status: string }
  | { type: 'agent_created'; agent_id: string; name: string }
  | { type: 'agent_deleted'; agent_id: string }
  | { type: 'agent_renamed'; agent_id: string; name: string }
  | { type: 'message_saved'; agent_id: string; role: string; message_id: string }
  | { type: 'provider_changed'; provider_id: string }
  | { type: 'conversation_rewound'; agent_id: string; message_id: string }
  | { type: 'tool_call'; agent_id: string; call_id: string; tool: string; arguments: string }
  | { type: 'tool_result'; agent_id: string; call_id: string; tool: string; is_error: boolean; result_summary: string }
  | { type: 'projects_changed' };
