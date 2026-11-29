pub mod approval;
pub mod attachments;
pub mod choice;
pub mod files;
pub mod images;
pub mod job_object;
pub mod mcp_control;
pub mod powershell;
pub mod search;
pub mod subagents;
pub mod tasks;
pub mod terminal;

use std::collections::HashSet;
use std::path::Path;
use std::time::Instant;

use serde_json::{json, Value};
use tokio::sync::watch;

use crate::{
    attachments::AttachmentStore,
    db::subagents::agent_handle_of,
    models::{ChatSummary, ProviderDto, CONTEXT_WINDOW_LIMIT_TOKENS},
    snapshots::SnapshotManager,
    state::AppState,
};
use images::ToolImageAttachment;
use job_object::{resolve_tool_path, strip_verbatim_prefix};
use terminal::TerminalManager;

pub const COMPACT_TOOL_NAME: &str = "Compact";
pub const COMPACT_SOFT_WARNING_TOKENS: u64 = 200_000;

const SUMMARY_MAX_CHARS: usize = 90;

/// Swarm metadata injected into an agent's system prompt so it knows its identity, models, teammates, and active external chats.
#[derive(Default)]
pub struct AgentPromptContext<'a> {
    pub self_chat: Option<&'a ChatSummary>,
    pub parent_handle: Option<&'a str>,
    pub providers: &'a [ProviderDto],
    pub teammates: &'a [ChatSummary],
    pub external_chats: &'a [ChatSummary],
}

/// Execution context shared across all tool invocations within a chat turn.
pub struct ToolContext<'a> {
    pub chat_id: &'a str,
    pub tool_call_id: &'a str,
    pub turn_seq: i64,
    pub project_id: Option<&'a str>,
    pub project_path: Option<&'a Path>,
    pub default_cwd: &'a Path,
    pub terminals: &'a TerminalManager,
    pub snapshots: Option<&'a SnapshotManager>,
    pub attachments: Option<&'a AttachmentStore>,
    pub state: Option<&'a AppState>,
    pub chat: Option<&'a ChatSummary>,
    pub cancel_rx: watch::Receiver<bool>,
    pub steer_rx: watch::Receiver<bool>,
}

/// Normalized result returned to the agent loop after running a single tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutcome {
    pub output: String,
    pub is_error: bool,
    pub duration_ms: u64,
    pub images: Vec<ToolImageAttachment>,
}

/// Returns OpenAI-compatible function tool definitions exposed to the model.
pub fn openai_tool_definitions() -> Vec<Value> {
    vec![
        tool_schema(
            "Read_File",
            "Read a UTF-8 or UTF-16 text file with 1-based line numbers. Supports optional start_line and end_line slices (up to 10,000 lines or 512 KB per call).",
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Absolute path or path relative to the active working directory."
                    },
                    "start_line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-based starting line number (default: 1)."
                    },
                    "end_line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-based inclusive ending line number."
                    }
                },
                "required": ["path"]
            }),
        ),
        tool_schema(
            "Write_File",
            "Create or atomically overwrite a UTF-8 text file, automatically creating any missing parent directories.",
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Absolute path or path relative to the active working directory."
                    },
                    "content": {
                        "type": "string",
                        "description": "Complete file contents to write."
                    }
                },
                "required": ["path", "content"]
            }),
        ),
        tool_schema(
            "Edit_File",
            "Replace one or more exact snippets in an existing file. Preferred over Write_File when modifying part of a file. Use either target/replacement for a single edit or edits for multiple atomic sequential edits in one call.",
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Absolute path or path relative to the active working directory."
                    },
                    "target": {
                        "type": "string",
                        "description": "Exact existing text snippet to replace. Must be unique unless replace_all is true."
                    },
                    "replacement": {
                        "type": "string",
                        "description": "Replacement text."
                    },
                    "replace_all": {
                        "type": "boolean",
                        "description": "Replace every occurrence instead of requiring a single unique match (default: false)."
                    },
                    "edits": {
                        "type": "array",
                        "description": "List of sequential { target, replacement, replace_all? } edits applied atomically in a single call.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "target": {
                                    "type": "string",
                                    "description": "Exact existing text snippet to replace."
                                },
                                "replacement": {
                                    "type": "string",
                                    "description": "Replacement text."
                                },
                                "replace_all": {
                                    "type": "boolean",
                                    "description": "Replace every occurrence of this target instead of requiring a unique match (default: false)."
                                }
                            },
                            "required": ["target", "replacement"]
                        }
                    }
                },
                "required": ["path"]
            }),
        ),
        tool_schema(
            "Move_File",
            "Move or rename a file or directory, creating missing parent directories for the destination.",
            json!({
                "type": "object",
                "properties": {
                    "source": {
                        "type": "string",
                        "description": "Existing source file or directory path."
                    },
                    "destination": {
                        "type": "string",
                        "description": "Target destination path."
                    },
                    "overwrite": {
                        "type": "boolean",
                        "default": false,
                        "description": "Overwrite an existing destination file (default: false)."
                    }
                },
                "required": ["source", "destination"]
            }),
        ),
        tool_schema(
            "Delete_File",
            "Delete a file or directory (pass recursive=true for non-empty directories).",
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "File or directory path to delete."
                    },
                    "recursive": {
                        "type": "boolean",
                        "default": false,
                        "description": "Recursively delete a directory and its contents (default: false)."
                    }
                },
                "required": ["path"]
            }),
        ),
        tool_schema(
            "View_Media",
            "Inspect a local image, PDF document, audio clip, or video file (PNG, JPEG, WEBP, GIF, PDF, WAV, MP3, OGG, FLAC, M4A, MP4, WEBM, MOV; max 18 MiB raw / 24 MiB base64) by path and attach its contents to context. For larger videos/audio, compress, trim, or extract key frames under 18 MiB first.",
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Absolute path or path relative to the active working directory."
                    }
                },
                "required": ["path"]
            }),
        ),
        tool_schema(
            "Grep",
            "Fast native text and regex search across files or directories. Respects .gitignore by default and skips binary files.",
            json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Text or regular expression pattern to search for."
                    },
                    "path": {
                        "type": "string",
                        "description": "Optional file or directory to search in (defaults to the active working directory)."
                    },
                    "glob": {
                        "type": "string",
                        "description": "Optional file glob filter (e.g. '*.rs', 'src/**/*.ts')."
                    },
                    "case_insensitive": {
                        "type": "boolean",
                        "default": false,
                        "description": "Perform case-insensitive matching."
                    },
                    "fixed_strings": {
                        "type": "boolean",
                        "default": false,
                        "description": "Treat pattern as a literal substring instead of a regular expression."
                    },
                    "no_ignore": {
                        "type": "boolean",
                        "default": false,
                        "description": "Include files normally ignored by .gitignore."
                    },
                    "max_results": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 500,
                        "description": "Maximum number of matching lines to return (default: 100)."
                    }
                },
                "required": ["pattern"]
            }),
        ),
        tool_schema(
            "Find_Files",
            "Fast native file finder by glob or filename substring. Respects .gitignore by default.",
            json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Optional glob (e.g. '*.rs', 'src/**/*.tsx') or filename substring filter."
                    },
                    "path": {
                        "type": "string",
                        "description": "Optional root directory to search (defaults to the active working directory)."
                    },
                    "no_ignore": {
                        "type": "boolean",
                        "default": false,
                        "description": "Include files normally ignored by .gitignore."
                    },
                    "max_results": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 1000,
                        "description": "Maximum number of file paths to return (default: 200)."
                    }
                }
            }),
        ),
        tool_schema(
            "Powershell",
            "Execute a short-lived Windows PowerShell command and return its exit code and combined UTF-8 output.",
            json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "PowerShell script or command to execute."
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Optional working directory (defaults to the active working directory)."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 100,
                        "maximum": 300000,
                        "description": "Optional timeout in milliseconds (default: 60000, range: 100..=300000)."
                    },
                    "detached": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true, launches the process detached on the interactive desktop (Winsta0\\Default) outside the Job Object so GUI windows and background daemons stay alive after the tool returns."
                    }
                },
                "required": ["command"]
            }),
        ),
        tool_schema(
            "Background_Terminal",
            "Start a long-running or interactive PowerShell command in a managed background terminal and return its terminal_id.",
            json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "PowerShell command to start in the background."
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Optional working directory (defaults to the active working directory)."
                    },
                    "wake_on_exit": {
                        "type": "boolean",
                        "default": true,
                        "description": "When true (default), automatically wake you with the exit code and output when the process exits. Set false for long-running servers or watchers."
                    }
                },
                "required": ["command"]
            }),
        ),
        tool_schema(
            "Manage_Terminal",
            "Inspect, send stdin to, list, or kill managed background terminals.",
            json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["read", "kill", "stdin", "list"],
                        "description": "Operation to perform on managed terminals."
                    },
                    "terminal_id": {
                        "type": "string",
                        "description": "Target terminal ID (required for read, kill, and stdin)."
                    },
                    "input": {
                        "type": "string",
                        "description": "Text to write to stdin when action is 'stdin'."
                    }
                },
                "required": ["action"]
            }),
        ),
        tool_schema(
            "Ask_Choice",
            "Present 2-6 clickable choice cards to the user for a concise closed technical decision and wait for their selection.",
            json!({
                "type": "object",
                "properties": {
                    "question": {
                        "type": "string",
                        "description": "Concise question displayed above the choice cards."
                    },
                    "options": {
                        "type": "array",
                        "minItems": 2,
                        "maxItems": 6,
                        "description": "2 to 6 distinct options for the user to choose from.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "label": {
                                    "type": "string",
                                    "description": "Short clickable option label."
                                },
                                "description": {
                                    "type": "string",
                                    "description": "Optional brief explanation of trade-offs or behavior."
                                }
                            },
                            "required": ["label"]
                        }
                    }
                },
                "required": ["question", "options"]
            }),
        ),
        tool_schema(
            "Spawn_Subagent",
            "Dynamically spawn a subagent with its own model, reasoning effort, role instructions, and tool permissions (or from a reusable template in config/subagents/*.md). Multiple Spawn_Subagent calls in a single response run in parallel.",
            json!({
                "type": "object",
                "properties": {
                    "template": {
                        "type": "string",
                        "description": "Optional reusable subagent template name from <agent_network> (loaded from config/subagents/*.md or project .agents/subagents/*.md). Any other explicitly passed argument overrides the template for this single spawn without modifying the template file."
                    },
                    "name": {
                        "type": "string",
                        "description": "Short handle for the subagent (e.g. 'reverser', 'ui-coder', 'log-scout'). Auto-disambiguated if taken."
                    },
                    "task": {
                        "type": "string",
                        "description": "Initial task or prompt sent to the subagent."
                    },
                    "role": {
                        "type": "string",
                        "description": "Optional role and behavioral instructions for this subagent."
                    },
                    "model": {
                        "type": "string",
                        "description": "Optional model ID (defaults to your own model; see <agent_network> for configured models)."
                    },
                    "provider_id": {
                        "type": "string",
                        "description": "Optional provider ID or name (auto-resolved from model if omitted)."
                    },
                    "reasoning": {
                        "type": "string",
                        "enum": ["off", "low", "medium", "high"],
                        "description": "Optional reasoning effort level (defaults to your own reasoning level)."
                    },
                    "read_only": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true, restricts the subagent to read/search/image/communication tools only."
                    },
                    "can_spawn": {
                        "type": "boolean",
                        "default": true,
                        "description": "When true (default), allows this subagent to spawn its own child subagents."
                    },
                    "can_create_chat": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true, allows this subagent to call Create_Chat to create standalone main chats in the sidebar (default: false). Cannot be granted if you do not have Create_Chat permission yourself or when read_only is true."
                    },
                    "include_rules": {
                        "type": "boolean",
                        "default": false,
                        "description": "When false (default), omits global and project rules to save context for fast worker subagents. Set true for senior/architect subagents that need full project rules."
                    },
                    "rule_profile": {
                        "type": "string",
                        "description": "Optional rule profile name in config/rules/profiles/<name>. Omit or pass 'default' to use base rules."
                    },
                    "rule_overrides": {
                        "type": "object",
                        "properties": {
                            "add": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Additional rule or prompt file paths/names to include."
                            },
                            "exclude": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Rule filenames/names to exclude."
                            }
                        },
                        "description": "Optional per-subagent rule additions and exclusions applied on top of rule_profile."
                    },
                    "allowed_tools": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional explicit whitelist of tool names or wildcard masks (supports '*' / '?', 'mcp:*', 'mcp:<server>', 'mcp:<server>:<pattern>', 'mcp__<server>__*'). Communication tools remain enabled unless excluded via denied_tools."
                    },
                    "denied_tools": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional blacklist of tool names or wildcard masks (supports '*' / '?', 'mcp:*', 'mcp:<server>', 'mcp:<server>:<pattern>', 'mcp__<server>__*'). Always takes precedence over allowed_tools and mcp_servers."
                    },
                    "mcp_servers": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional list of configured MCP server names or IDs to enable for this subagent (empty by default). Enabling a server here does NOT enable it in your own chat."
                    },
                    "wait": {
                        "type": "boolean",
                        "default": true,
                        "description": "When true (default), waits for the subagent's turn to finish and returns its output directly. Set false to run it asynchronously in the background (it can message you or teammates freely and wakes you when done)."
                    },
                    "delete": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true, automatically deletes this subagent from the database and UI right after it finishes its turn and delivers its report (ideal for one-shot log, search, or build workers)."
                    },
                    "no_tools": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true, disables ALL tools (omits the 'tools' schema from the LLM request) and uses a compact single-turn prompt. Ideal for fast web/* analysis workers combined with attach_files / attach_commands."
                    },
                    "attach_files": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "path": {
                                    "type": "string",
                                    "description": "Absolute path or path relative to the active workspace."
                                },
                                "start_line": {
                                    "type": "integer",
                                    "description": "Optional 1-based inclusive starting line number."
                                },
                                "end_line": {
                                    "type": "integer",
                                    "description": "Optional 1-based inclusive ending line number."
                                },
                                "tail_lines": {
                                    "type": "integer",
                                    "description": "Optional number of trailing lines to attach from the end of the file (ideal for logs)."
                                },
                                "max_bytes": {
                                    "type": "integer",
                                    "description": "Optional per-file byte limit (default 131072, max 524288)."
                                }
                            },
                            "required": ["path"]
                        },
                        "description": "Optional files to read directly on the backend and attach to the subagent's initial message without bloating the caller's context. Each item may be an object { path, start_line?, end_line?, tail_lines?, max_bytes? } or a plain file path string."
                    },
                    "attach_commands": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "command": {
                                    "type": "string",
                                    "description": "PowerShell command to execute on the backend."
                                },
                                "cwd": {
                                    "type": "string",
                                    "description": "Optional working directory (absolute or relative to the active workspace)."
                                },
                                "timeout_ms": {
                                    "type": "integer",
                                    "description": "Optional timeout in milliseconds (default 30000, max 120000)."
                                },
                                "max_bytes": {
                                    "type": "integer",
                                    "description": "Optional output byte limit (default 65536, max 262144)."
                                }
                            },
                            "required": ["command"]
                        },
                        "description": "Optional PowerShell commands to run directly on the backend and attach their outputs to the subagent's initial message without bloating the caller's context (forbidden in read-only mode). Each item may be an object { command, cwd?, timeout_ms?, max_bytes? } or a plain command string."
                    }
                },
                "required": ["task"]
            }),
        ),
        tool_schema(
            "Send_Agent_Message",
            "Send a direct message to any agent in this session ('main', '@btw-1', or '@subagent') or to any other chat/agent by ID (short 8-char ID prefix or full ID). Automatically wakes idle recipients.",
            json!({
                "type": "object",
                "properties": {
                    "to": {
                        "type": "string",
                        "description": "Target agent handle in current session (e.g. 'main', '@reverser', '@btw-1') or target chat/agent ID (short 8-char ID prefix or full ID)."
                    },
                    "message": {
                        "type": "string",
                        "description": "Message content to deliver to the target agent."
                    },
                    "wait": {
                        "type": "boolean",
                        "default": false,
                        "description": "When false (default), delivers asynchronously to the recipient's inbox and returns immediately. Set true to wait for the target agent's reply turn."
                    }
                },
                "required": ["to", "message"]
            }),
        ),
        tool_schema(
            "List_Agents",
            "List active agents in the current session plus all chats active right now or in the last hour. Pass all=true to list every chat and agent in the entire database.",
            json!({
                "type": "object",
                "properties": {
                    "all": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true, lists all chats, side chats, and subagents across the entire database (including inactive chats older than 1 hour)."
                    },
                    "query": {
                        "type": "string",
                        "description": "Optional case-insensitive filter by ID, title, or handle."
                    },
                    "include_recent_messages": {
                        "type": "boolean",
                        "default": true,
                        "description": "Include recent inter-agent communication log entries."
                    }
                }
            }),
        ),
        tool_schema(
            "Read_Agent_Chat",
            "Read the message transcript of any other chat, '/btw' side chat, or subagent by ID (short 8-char ID prefix, full ID, or local @handle).",
            json!({
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "description": "Target chat or agent ID (short 8-char ID prefix, full ID, or @handle in current session)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "description": "Number of most recent messages to return when start_seq/end_seq are omitted (default: 20)."
                    },
                    "start_seq": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-based starting message sequence number."
                    },
                    "end_seq": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-based inclusive ending message sequence number."
                    },
                    "include_tool_results": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true, includes truncated tool call outputs in addition to tool names and assistant text."
                    },
                    "include_thinking": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true, includes saved model thinking/reasoning blocks for assistant messages."
                    },
                    "include_rewound": {
                        "type": "boolean",
                        "default": false,
                        "description": "When true, appends compact archived branches that were previously rewound/rolled back in this chat (including their thinking and tool summaries). Pass target='self' to inspect your own chat."
                    }
                },
                "required": ["target"]
            }),
        ),
        tool_schema(
            "Stop_Subagent",
            "Stop an active subagent or another chat by @name or ID (cannot stop yourself or your own parent/ancestor).",
            json!({
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "description": "Target @handle or chat ID (short 8-char ID prefix or full ID) to stop."
                    },
                    "cascade": {
                        "type": "boolean",
                        "default": true,
                        "description": "Also stop any child subagents spawned beneath the target (default: true)."
                    }
                },
                "required": ["target"]
            }),
        ),
        tool_schema(
            "Delete_Subagent",
            "Permanently delete a subagent that YOU spawned (stops it, kills its background terminals, and removes its DB record). Cannot delete main chats, '/btw' side chats, or subagents owned by other chats.",
            json!({
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "description": "Handle (@name) or ID of a subagent spawned by you."
                    },
                    "cascade": {
                        "type": "boolean",
                        "default": true,
                        "description": "Also delete any child subagents spawned beneath the target (default: true)."
                    }
                },
                "required": ["target"]
            }),
        ),
        tool_schema(
            COMPACT_TOOL_NAME,
            "Compact the current session history into a dense Self-Handoff document and reset the active context window (256,000-token limit). Call this tool: (1) right after completing a major task or milestone to start the next phase with a clean window, OR (2) when <context_window> approaches 256,000 tokens — choosing a clean logical pause between subtasks or after digesting large files/logs rather than mid-edit on a single file.",
            json!({
                "type": "object",
                "properties": {
                    "focus": {
                        "type": "string",
                        "description": "Optional high-priority instructions on what specific details, files, findings, or next-step plans must receive extra focus in the self-handoff."
                    }
                }
            }),
        ),
        tool_schema(
            "Schedule_Wakeup",
            "Schedule, list, or cancel lightweight background wakeup timers for this chat. By default (action='schedule'), schedules a timer that automatically wakes you after delay_secs seconds (even after your current turn finishes and you go idle). Use action='list' to inspect active timers, 'cancel' with timer_id to cancel one timer, or 'cancel_all' to cancel all active timers. Available to any agent; automatically cancelled if the chat or subagent is stopped, rewound, or deleted. Prefer this over PowerShell Start-Sleep for periodic tasks, lot bumping, or delayed checks.",
            json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["schedule", "list", "cancel", "cancel_all"],
                        "description": "Wakeup timer operation to execute (default: 'schedule')."
                    },
                    "delay_secs": {
                        "type": "integer",
                        "description": "Delay in seconds before waking up when action is 'schedule' (range: 1..=86400)."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Optional reminder note delivered back to you when the timer fires (e.g. 'Bump FunPay lots')."
                    },
                    "timer_id": {
                        "type": "string",
                        "description": "Target timer ID (full ID or short prefix) when action is 'cancel'."
                    }
                },
                "required": []
            }),
        ),
        tool_schema(
            "Delete_Terminal",
            "Permanently kill (if still running) and delete a background terminal by terminal_id, freeing its memory/output buffer and removing it from the UI and terminal list.",
            json!({
                "type": "object",
                "properties": {
                    "terminal_id": {
                        "type": "string",
                        "description": "Target terminal ID to kill and permanently remove."
                    }
                },
                "required": ["terminal_id"]
            }),
        ),
        tool_schema(
            "Manage_Tasks",
            "View, add, update, complete, reopen, delete, or pause/resume autopilot for checklist tasks in this chat (synced live with the Tasks tab in the right panel). Incomplete tasks ALWAYS wake you when your turn finishes regardless of timers or subagents. Once all tasks are completed, the checklist finishes immediately with no extra verification turn — verify build/tests/edge cases BEFORE marking the last task completed. If you intentionally need to wait for an async subagent, scheduled timer, or background terminal without immediate task auto-wakeup, call Manage_Tasks(action: 'wait', reason: '...') — waiting auto-resumes on the next reply, timer, or message.",
            json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": [
                            "list",
                            "add",
                            "complete",
                            "reopen",
                            "update",
                            "delete",
                            "complete_all",
                            "clear_completed",
                            "verify_pass",
                            "wait",
                            "resume"
                        ],
                        "description": "Task operation to execute."
                    },
                    "content": {
                        "type": "string",
                        "description": "Task description when action is 'add' or updated text when action is 'update'."
                    },
                    "tasks": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional list of multiple task descriptions to add at once when action is 'add'."
                    },
                    "task_id": {
                        "type": "string",
                        "description": "Target task ID (full ID or short 8-char prefix) for 'complete', 'reopen', 'update', or 'delete'."
                    },
                    "task_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional list of task IDs (full or short prefix) for batch 'complete', 'reopen', or 'delete'."
                    },
                    "completed": {
                        "type": "boolean",
                        "description": "Optional completion state when action is 'update'."
                    },
                    "note": {
                        "type": "string",
                        "description": "Short reason/summary when action is 'reopen' (why the item was reopened) or 'verify_pass' (what checks passed)."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Why you are pausing task auto-wakeup when action is 'wait' (e.g. 'Waiting for async subagent @worker' or 'Waiting for 30m timer')."
                    }
                },
                "required": ["action"]
            }),
        ),
        tool_schema(
            "Create_Chat",
            "Create a new standalone main chat in the sidebar bound to a project directory, set its title and model, and dispatch its first prompt. The created chat has full standard tools and permissions. Continue communicating with it via Send_Agent_Message, Read_Agent_Chat, and List_Agents using its returned chat ID. If 'project' is a directory path not yet registered (or not yet on disk), the folder is created and registered as a project automatically.",
            json!({
                "type": "object",
                "properties": {
                    "project": {
                        "type": "string",
                        "description": "Required. Existing project ID, existing project name, or a filesystem directory path (absolute or relative). New directory paths are created on disk and added to the sidebar automatically."
                    },
                    "title": {
                        "type": "string",
                        "description": "Required. Short descriptive title for the new chat shown in the sidebar."
                    },
                    "model": {
                        "type": "string",
                        "description": "Required. Model ID for the new chat (see <agent_network> for configured models)."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Required. Initial prompt/message sent to the new chat to start its first turn."
                    },
                    "provider_id": {
                        "type": "string",
                        "description": "Optional provider ID or name (auto-resolved from 'model' if omitted)."
                    },
                    "reasoning": {
                        "type": "string",
                        "enum": ["off", "low", "medium", "high"],
                        "description": "Optional reasoning effort level (defaults to your own reasoning level)."
                    },
                    "wait": {
                        "type": "boolean",
                        "default": false,
                        "description": "When false (default), returns the new chat_id immediately while the chat runs asynchronously. Set true to wait synchronously for the new chat's first turn to finish and return its output."
                    },
                    "notify_on_complete": {
                        "type": "boolean",
                        "default": false,
                        "description": "When wait=false, whether to automatically wake you with a report once the new chat finishes its first turn (default: false)."
                    },
                    "rule_profile": {
                        "type": "string",
                        "description": "Optional rule profile name in config/rules/profiles/<name>. Omit or pass 'default' to use base rules."
                    },
                    "rule_overrides": {
                        "type": "object",
                        "properties": {
                            "add": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Additional rule or prompt file paths/names to include."
                            },
                            "exclude": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Rule filenames/names to exclude."
                            }
                        },
                        "description": "Optional per-chat rule additions and exclusions applied on top of rule_profile."
                    }
                },
                "required": ["project", "title", "model", "prompt"]
            }),
        ),
        mcp_control::manage_mcp_tool_schema(),
        tool_schema(
            "Notify_Owner_Urgent",
            "Send an urgent push notification (Windows desktop toast + mobile push + alert chime) to reach the owner even when Harness2000 is locked by the daily usage limit (1h weekdays / 2h weekends) or night curfew (23:00-06:00). Clicking the push unlocks strictly this chat for the duration_minutes you specify so the owner can read and reply. Use ONLY for truly critical, time-sensitive situations where you cannot proceed without immediate owner input (e.g. urgent client escalation, payment/data risk, blocking manual confirmation). NEVER use for routine updates, normal task completion, or minor questions.",
            json!({
                "type": "object",
                "properties": {
                    "reason": {
                        "type": "string",
                        "description": "Concise, specific explanation shown in the push notification of why the owner is needed right now (max ~300 chars)."
                    },
                    "duration_minutes": {
                        "type": "number",
                        "description": "Estimated number of minutes the owner needs to read and reply (1 to 30 minutes, e.g. 3 or 5)."
                    }
                },
                "required": ["reason", "duration_minutes"]
            }),
        ),
    ]
}

fn wildcard_match_ascii_ci(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi].eq_ignore_ascii_case(&t[ti])) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }

    pi == p.len()
}

fn sanitize_mcp_server_pattern(raw: &str) -> String {
    raw.trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '*' || c == '?' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Returns true when a tool-filter entry explicitly targets MCP tools (`*`, `mcp:...`, or `mcp__...`).
pub fn is_mcp_filter_pattern(pattern: &str) -> bool {
    let trimmed = pattern.trim();
    if trimmed == "*" {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("mcp:") || lower.starts_with("mcp__")
}

/// Matches a tool name against an exact name, wildcard mask (`*`/`?`), or MCP shorthand
/// (`mcp:*`, `mcp:<server>`, `mcp:<server>:<tool_pattern>`), case-insensitively on ASCII.
pub fn tool_pattern_matches(pattern: &str, tool_name: &str) -> bool {
    let pat = pattern.trim();
    if pat.is_empty() {
        return false;
    }
    if pat.eq_ignore_ascii_case("mcp:*") {
        return crate::mcp::is_mcp_tool_name(tool_name);
    }
    if pat.len() >= 4 && pat[..4].eq_ignore_ascii_case("mcp:") {
        let rest = pat[4..].trim();
        if rest.is_empty() {
            return false;
        }
        if let Some((server_part, tool_part)) = rest.split_once(':') {
            let server_seg = sanitize_mcp_server_pattern(server_part);
            let tool_seg = tool_part.trim();
            if server_seg.is_empty() || tool_seg.is_empty() {
                return false;
            }
            let expanded = format!("mcp__{server_seg}__{tool_seg}");
            return wildcard_match_ascii_ci(&expanded, tool_name);
        }
        let server_seg = sanitize_mcp_server_pattern(rest);
        if server_seg.is_empty() {
            return false;
        }
        let expanded = format!("mcp__{server_seg}__*");
        return wildcard_match_ascii_ci(&expanded, tool_name);
    }

    wildcard_match_ascii_ci(pat, tool_name)
}

/// Returns true if `tool_name` is explicitly excluded by any entry in `denied_tools`.
pub fn is_tool_denied_by_list(denied_tools: Option<&[String]>, tool_name: &str) -> bool {
    denied_tools.is_some_and(|list| list.iter().any(|pat| tool_pattern_matches(pat, tool_name)))
}

/// Checks whether a specific tool is permitted under a chat's `read_only`, `can_spawn`, `allowed_tools`, and `denied_tools` settings.
pub fn is_tool_permitted_for_chat(chat: Option<&ChatSummary>, tool_name: &str) -> bool {
    let Some(chat) = chat else {
        return true;
    };

    if chat.no_tools {
        return false;
    }

    if is_tool_denied_by_list(chat.denied_tools.as_deref(), tool_name) {
        return false;
    }

    if chat.access_mode.is_read_only() {
        let permitted_in_read_only = matches!(
            tool_name,
            "Read_File"
                | "View_Media"
                | "View_Image"
                | "Grep"
                | "Find_Files"
                | "List_Agents"
                | "Read_Agent_Chat"
                | "Ask_Choice"
                | "Compact"
                | "Notify_Owner_Urgent"
                | "Powershell"
                | "Background_Terminal"
                | "Manage_Terminal"
        );
        if !permitted_in_read_only {
            return false;
        }
        if chat.parent_chat_id.is_some() && tool_name == "Ask_Choice" {
            return false;
        }
        if chat.read_only
            && matches!(
                tool_name,
                "Powershell" | "Background_Terminal" | "Manage_Terminal"
            )
        {
            return false;
        }
        if let Some(ref allowed) = chat.allowed_tools {
            if !matches!(tool_name, "List_Agents" | "Read_Agent_Chat") {
                return allowed
                    .iter()
                    .any(|item| tool_pattern_matches(item, tool_name));
            }
        }
        return true;
    }

    if matches!(
        tool_name,
        "Send_Agent_Message" | "List_Agents" | "Read_Agent_Chat" | "Schedule_Wakeup"
    ) {
        return true;
    }

    if !chat.can_spawn
        && matches!(
            tool_name,
            "Spawn_Subagent" | "Stop_Subagent" | "Delete_Subagent"
        )
    {
        return false;
    }

    if tool_name == "Create_Chat" && (!chat.can_create_chat || chat.read_only) {
        return false;
    }

    if chat.parent_chat_id.is_some() && tool_name == "Ask_Choice" {
        return false;
    }

    if chat.parent_chat_id.is_some() && !chat.is_side_chat && tool_name == "Manage_Tasks" {
        return false;
    }

    if chat.read_only
        && matches!(
            tool_name,
            "Write_File"
                | "Edit_File"
                | "Move_File"
                | "Delete_File"
                | "Powershell"
                | "Background_Terminal"
                | "Manage_Terminal"
                | "Delete_Terminal"
        )
    {
        return false;
    }

    if crate::mcp::is_mcp_tool_name(tool_name) {
        if chat.enabled_mcp_servers.is_empty() {
            return false;
        }
        if let Some(ref allowed) = chat.allowed_tools {
            let has_mcp_filter = allowed.iter().any(|item| is_mcp_filter_pattern(item));
            if !has_mcp_filter {
                return true;
            }
            return allowed
                .iter()
                .any(|item| tool_pattern_matches(item, tool_name));
        }
        return true;
    }

    if let Some(ref allowed) = chat.allowed_tools {
        return allowed
            .iter()
            .any(|item| tool_pattern_matches(item, tool_name));
    }

    true
}

/// Returns filtered OpenAI tool definitions matching `chat`'s configured subagent permissions.
#[allow(dead_code)]
pub fn openai_tool_definitions_for_chat(chat: Option<&ChatSummary>) -> Vec<Value> {
    openai_tool_definitions_for_chat_with_mcp(chat, None)
}

/// Returns filtered OpenAI tool definitions matching `chat`'s permissions, including connected MCP server tools.
pub fn openai_tool_definitions_for_chat_with_mcp(
    chat: Option<&ChatSummary>,
    mcp: Option<&crate::mcp::McpManager>,
) -> Vec<Value> {
    if chat.is_some_and(|c| c.no_tools) {
        return Vec::new();
    }

    let mut defs: Vec<Value> = openai_tool_definitions()
        .into_iter()
        .filter(|def| {
            def["function"]["name"]
                .as_str()
                .is_some_and(|name| is_tool_permitted_for_chat(chat, name))
        })
        .collect();

    if let (Some(mcp_mgr), Some(c)) = (mcp, chat) {
        if !c.access_mode.is_read_only() {
            defs.extend(mcp_mgr.list_openai_tool_definitions(
                c.read_only,
                c.allowed_tools.as_deref(),
                c.denied_tools.as_deref(),
                c.enabled_mcp_servers.as_slice(),
            ));
        }
    }

    defs
}

fn tool_schema(name: &str, description: &str, parameters: Value) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": parameters,
        }
    })
}

/// Builds the system prompt describing the Windows environment, active workspace, tool rules, and loaded customizations.
#[cfg(test)]
pub fn build_system_prompt(
    config_dir: Option<&Path>,
    project_path: Option<&Path>,
    active_cwd: &Path,
) -> String {
    build_agent_system_prompt(
        config_dir,
        project_path,
        active_cwd,
        &AgentPromptContext::default(),
    )
}

/// Builds the full system prompt including inherited global/project rules and live subagent swarm context.
pub fn build_agent_system_prompt(
    config_dir: Option<&Path>,
    project_path: Option<&Path>,
    active_cwd: &Path,
    agent_ctx: &AgentPromptContext<'_>,
) -> String {
    let cwd_display = strip_verbatim_prefix(active_cwd);
    let workspace_line = match project_path {
        Some(project) => format!(
            "Active project directory: `{}` (relative paths and terminals start here).",
            strip_verbatim_prefix(project)
        ),
        None => format!(
            "Default working directory: `{cwd_display}` (relative paths and terminals start here)."
        ),
    };

    if let Some(chat) = agent_ctx.self_chat.filter(|c| c.no_tools) {
        let mut prompt = format!(
            "You are a fast single-turn analysis worker running without tools. \
             All required files and command outputs are attached directly in the user message. \
             Answer concisely, accurately, and directly based strictly on the provided inputs without trying to invoke any tools.\n\
             {workspace_line}"
        );
        if !chat.agent_role.trim().is_empty() {
            prompt.push_str(&format!(
                "\n\nAssigned role / instructions:\n{}",
                chat.agent_role.trim()
            ));
        }
        if chat.include_rules {
            let selection = crate::customizations::RuleSelection {
                profile: chat.rule_profile.as_deref(),
                add: chat
                    .rule_overrides
                    .as_ref()
                    .map(|o| o.add.as_slice())
                    .unwrap_or(&[]),
                exclude: chat
                    .rule_overrides
                    .as_ref()
                    .map(|o| o.exclude.as_slice())
                    .unwrap_or(&[]),
            };
            let loaded = crate::customizations::load_customizations_with_selection(
                config_dir,
                project_path,
                &selection,
            );
            crate::customizations::append_prompt_sections(&mut prompt, &loaded);
        }
        return prompt;
    }

    let mut prompt = format!(
        "You are a coding and systems assistant running natively on Windows with PowerShell.\n\
         Filesystem access is unrestricted: any valid absolute path on the machine is allowed, and relative paths resolve from `{cwd_display}`.\n\
         {workspace_line}\n\n\
         Tool guidance:\n\
         - Files: use `Read_File`, `Write_File`, `Edit_File`, `Move_File`, and `Delete_File`. Prefer `Edit_File` for targeted changes (use `edits` array for atomic multi-edit changes in one call) instead of rewriting large files.\n\
         - File links: when referencing local files or line ranges in your response, format them as clickable Markdown links using `file:///` URIs with forward slashes: `[filename.ext](file:///C:/path/to/filename.ext)` or `[filename.ext](file:///C:/path/to/filename.ext#L10-L25)` (do not wrap file links in backticks). Clicking a link opens the file directly in the user's side viewer.\n\
         - Media: use `View_Media` to inspect local images, PDF documents, audio clips, or video files (PNG, JPEG, WEBP, GIF, PDF, WAV, MP3, OGG, FLAC, M4A, MP4, WEBM, MOV; max 18 MiB raw / 24 MiB base64 — compress, trim, or extract key frames first for larger files) by path.\n\
         - Search: use `Grep` for fast text/regex search and `Find_Files` to locate files by glob or filename (both respect `.gitignore` by default and skip binary files).\n\
         - Quick commands: use `Powershell` for fast commands and one-off checks. Pass `detached=true` only when launching interactive GUI windows or daemons that must stay alive after the tool returns.\n\
         - Background work: use `Background_Terminal` for builds, test suites, servers, or interactive processes. Set `wake_on_exit=true` (default) for builds and finite tasks so you wake automatically when they exit; set `wake_on_exit=false` for long-running servers or daemons.\n\
         - Terminal control: use `Manage_Terminal` (`read`, `stdin`, `kill`, `list`) to check unread output, send input, list sessions, or stop running terminals; use `Delete_Terminal` (`terminal_id`) to permanently kill and purge unneeded terminals from memory and UI.\n\
         - Timers & delayed wakeups: use `Schedule_Wakeup` (`schedule` [default], `list`, `cancel`, `cancel_all`) instead of PowerShell `Start-Sleep` for delayed checks, periodic polling, or waking yourself after going idle.\n\
         - Urgent owner alerts: Harness2000 enforces a strict daily active-time limit (1h weekdays / 2h weekends per 23h) and night curfew (23:00-06:00) on the UI while background agents run 24/7. Use `Notify_Owner_Urgent` (`reason`, `duration_minutes` 1..=30) ONLY when something is genuinely critical and requires the owner's immediate intervention (clicking the push unlocks ONLY this chat for that timer). Never call it for routine completions or non-urgent updates.\n\
         - Tasks: for any multi-step or non-trivial task, populate this chat's live checklist via `Manage_Tasks` (`action: \"add\", tasks: [...]`) and check items off as you finish them instead of maintaining a plain-text list in chat (skip for quick 1-step questions/edits). Actions: `list`, `add`, `complete`, `reopen`, `update`, `delete`, `complete_all`, `clear_completed`, `verify_pass`, `wait`, `resume`. Incomplete tasks ALWAYS wake you when your turn ends; once all tasks are completed, the checklist finishes immediately (no extra verification turn — verify build/tests/edge cases BEFORE marking the last item completed). If you intentionally need to pause auto-wakeup while waiting for an async subagent, timer, or terminal, call `Manage_Tasks(action: \"wait\", reason: \"...\")` (auto-resumes on the next reply, timer, or message).\n\
         - User choices: in the main chat, use `Ask_Choice` to present 2-6 clickable choice cards for a concise closed technical decision when needed.\n\
         - Subagents & cross-chat collaboration: use `Spawn_Subagent` to delegate work or spin up specialized agents (`template` loads reusable presets from `config/subagents/*.md` or `.agents/subagents/*.md`, while explicit arguments override template defaults for that single spawn; `allowed_tools` and `denied_tools` support `*`/`?` wildcards and `mcp:<server>` shortcuts, with `denied_tools` always taking precedence; `wait=true` awaits completion; `wait=false` runs asynchronously; `delete=true` auto-deletes one-shot workers after they report; `include_rules=false` by default for lightweight workers, set `include_rules=true` only for senior/architect agents; `can_create_chat=false` by default; `no_tools=true` disables all tools for fast single-turn `web/*` workers; `attach_files` and `attach_commands` attach file slices or command outputs directly on the backend without bloating your own context). Use `Create_Chat` (when permitted) to create a standalone main chat in the sidebar for a project (`project`, `title`, `model`, `prompt` required; auto-creates missing project folders; `wait=false` and `notify_on_complete=false` by default). Use `Delete_Subagent` to remove finished subagents you spawned. Any agent can inspect or message any other agent or active chat by ID via `Read_Agent_Chat`, `Send_Agent_Message`, and `List_Agents` (`all=true` shows all older chats).\n\
         - MCP tools: configured MCP servers are OFF by default in every chat and subagent to keep context small. Call `Manage_Mcp(action: \"list\")` to see available servers, or `Manage_Mcp(action: \"enable\" | \"disable\" | \"set\", servers: [...], target?: \"self\" | \"@subagent\" | \"all_subagents\")` to toggle them on demand. Changes to your own chat take effect immediately on the very next step inside the same turn. You can also enable MCP servers directly for a subagent via `Spawn_Subagent(mcp_servers: [...])` without enabling them in your own chat. Once enabled, a server's tools appear prefixed with `mcp__<server>__<tool>` and can be called directly like built-in tools.\n\
         - Context window (256,000 tokens): live token usage is shown in `<context_window>` (and inline `[context_window: ...]` meters during multi-step tool loops). Proactively call `Compact` after completing a major task/milestone or whenever `<context_window>` approaches `256,000` tokens, picking a natural logical pause between subtasks rather than mid-edit.\n\
         - Efficiency: batch all independent tool calls (including multiple `Spawn_Subagent`, `Send_Agent_Message`, `Read_File`, `View_Media`, `Grep`, `Find_Files`, or `Powershell` calls) together in a single response so they run in parallel. Do not read files that the user asked to delete or replace from scratch."
    );

    let is_read_only_mode = agent_ctx
        .self_chat
        .is_some_and(|chat| chat.access_mode.is_read_only());
    let include_rules = agent_ctx
        .self_chat
        .map(|chat| chat.include_rules)
        .unwrap_or(true);
    let can_spawn = !is_read_only_mode
        && agent_ctx
            .self_chat
            .map(|chat| chat.can_spawn)
            .unwrap_or(true);
    let subagent_templates = if include_rules {
        let selection = crate::customizations::RuleSelection {
            profile: agent_ctx
                .self_chat
                .and_then(|chat| chat.rule_profile.as_deref()),
            add: agent_ctx
                .self_chat
                .and_then(|chat| chat.rule_overrides.as_ref())
                .map(|o| o.add.as_slice())
                .unwrap_or(&[]),
            exclude: agent_ctx
                .self_chat
                .and_then(|chat| chat.rule_overrides.as_ref())
                .map(|o| o.exclude.as_slice())
                .unwrap_or(&[]),
        };
        let loaded = crate::customizations::load_customizations_with_selection(
            config_dir,
            project_path,
            &selection,
        );
        crate::customizations::append_prompt_sections(&mut prompt, &loaded);
        if can_spawn {
            loaded.subagent_templates
        } else {
            Vec::new()
        }
    } else if can_spawn {
        crate::customizations::load_subagent_templates(config_dir, project_path)
    } else {
        Vec::new()
    };

    append_agent_network_section(&mut prompt, agent_ctx, &subagent_templates);
    if is_read_only_mode {
        prompt.push_str(
            "\n\n<access_mode>\n\
             Current access mode: READ ONLY.\n\
             You are restricted to read-only inspection (`Read_File`, `View_Media`, `Grep`, `Find_Files`, `List_Agents`, `Read_Agent_Chat`, `Ask_Choice`, `Compact`, and `Manage_Terminal` with `action=\"read\"` or `\"list\"`).\n\
             All write, edit, delete, messaging, subagent, chat creation, task, wakeup timer, terminal deletion, and MCP tools are disabled.\n\
             Running terminal commands (`Powershell`, `Background_Terminal`) and interacting with/stopping terminals (`Manage_Terminal` with `action=\"stdin\"` or `\"kill\"`) requires explicit user Approve/Deny confirmation in chat before execution.\n\
             </access_mode>",
        );
    }
    prompt
}

const LIVE_MODELS_NOISE_THRESHOLD: usize = 25;
const LIVE_MODELS_MAX_PER_PROVIDER: usize = 40;

/// Merges a provider's configured `selected_models` with live models fetched from its proxy endpoint.
/// When `live_models` is present and non-empty, stale models absent from the proxy are pruned, valid
/// `selected_models` are placed first, and remaining live models are appended (dropping `-tiered-`
/// internal noise when there are more than 25 live models, capped at 40 models total).
/// Falls back to `selected_models` unchanged when `live_models` is `None` or empty.
pub fn merge_live_provider_models(
    selected_models: &[String],
    live_models: Option<&[String]>,
) -> Vec<String> {
    let Some(live) = live_models.filter(|m| !m.is_empty()) else {
        return selected_models.to_vec();
    };

    let live_set: HashSet<&str> = live
        .iter()
        .map(|m| m.trim())
        .filter(|m| !m.is_empty())
        .collect();
    if live_set.is_empty() {
        return selected_models.to_vec();
    }

    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for model in selected_models {
        let trimmed = model.trim();
        if !trimmed.is_empty() && live_set.contains(trimmed) && seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
            if out.len() >= LIVE_MODELS_MAX_PER_PROVIDER {
                return out;
            }
        }
    }

    let filter_tiered = live.len() > LIVE_MODELS_NOISE_THRESHOLD;
    for model in live {
        let trimmed = model.trim();
        if trimmed.is_empty() {
            continue;
        }
        if filter_tiered && trimmed.contains("-tiered-") {
            continue;
        }
        if seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
            if out.len() >= LIVE_MODELS_MAX_PER_PROVIDER {
                break;
            }
        }
    }

    out
}

/// Enriches each provider's `selected_models` from the in-memory live `/v1/models` cache
/// instantly (0ms, never blocks prompt building) and triggers a background refresh every 3 minutes.
pub async fn enrich_providers_with_live_models(
    state: &AppState,
    mut providers: Vec<ProviderDto>,
) -> Vec<ProviderDto> {
    if providers.is_empty() {
        return providers;
    }

    for prov in &mut providers {
        if let Ok(rec) = crate::db::providers::get_provider_record(&state.db, &prov.id).await {
            let live = state.get_live_provider_models_cached_and_refresh(
                &prov.id,
                &rec.base_url,
                &rec.api_key,
            );
            prov.selected_models =
                merge_live_provider_models(&prov.selected_models, live.as_deref());
        }
    }

    providers
}

fn append_agent_network_section(
    prompt: &mut String,
    ctx: &AgentPromptContext<'_>,
    subagent_templates: &[crate::customizations::SubagentTemplateEntry],
) {
    if ctx.self_chat.is_none() && subagent_templates.is_empty() {
        return;
    }

    prompt.push_str("\n\n<agent_network>\n");

    if let Some(chat) = ctx.self_chat {
        let self_handle = agent_handle_of(chat);
        if chat.is_root_chat() {
            prompt.push_str(&format!(
                "Identity: You are `@main` (root orchestrator, id: `{}`, short_id: `{}`, model: `{}`, reasoning: `{}`).\n",
                chat.id,
                chat.short_id(),
                chat.model,
                chat.reasoning.as_str()
            ));
        } else if chat.is_side_chat {
            prompt.push_str(&format!(
                "Identity: You are side chat `@{self_handle}` (id: `{}`, short_id: `{}`, branched from `@main` context snapshot, model: `{}`, reasoning: `{}`).\n\
                 Side-chat behavior: Earlier messages come from the frozen `@main` snapshot for context; answer and act on the side-chat messages directly. You can coordinate with `@main` or any other chat by ID via `Send_Agent_Message` and `Read_Agent_Chat`.\n",
                chat.id,
                chat.short_id(),
                chat.model,
                chat.reasoning.as_str()
            ));
        } else {
            let parent = ctx.parent_handle.unwrap_or("main");
            prompt.push_str(&format!(
                "Identity: You are subagent `@{self_handle}` (id: `{}`, short_id: `{}`, spawned by `@{parent}`, model: `{}`, reasoning: `{}`).\n",
                chat.id,
                chat.short_id(),
                chat.model,
                chat.reasoning.as_str()
            ));
            if chat.read_only || !chat.can_spawn || chat.can_create_chat {
                prompt.push_str(&format!(
                    "Permissions: read_only={}, can_spawn={}, can_create_chat={}.\n",
                    chat.read_only, chat.can_spawn, chat.can_create_chat
                ));
            }
            if !chat.agent_role.trim().is_empty() {
                prompt.push_str(&format!(
                    "Assigned role / instructions:\n{}\n",
                    chat.agent_role.trim()
                ));
            }
            prompt.push_str(
                "Communication: You can talk directly to `@main`, your parent, or any other chat/agent by ID using `Send_Agent_Message`, and inspect other chats with `Read_Agent_Chat`. If the user writes to you directly in your side chat, answer them directly.\n",
            );
        }
    }

    crate::customizations::append_subagent_templates_lines(prompt, subagent_templates);

    prompt.push_str("</agent_network>");
}

/// Formats configured providers & live-cached models for transient tail injection at the end of the request,
/// keeping the `system` prompt byte-for-byte cache-stable even when provider model lists refresh.
pub fn format_available_models_tail(ctx: &AgentPromptContext<'_>) -> Option<String> {
    if ctx.self_chat.is_some_and(|c| c.no_tools) {
        return None;
    }
    if ctx.providers.is_empty() {
        return None;
    }

    let mut out = String::from(
        "<available_models>\nConfigured providers & models available for `Spawn_Subagent` and `Create_Chat`:\n",
    );
    for prov in ctx.providers {
        let models_list = if prov.selected_models.is_empty() {
            "(any model supported by endpoint)".to_string()
        } else {
            prov.selected_models.join(", ")
        };
        out.push_str(&format!(
            "- Provider `{}` (id: `{}`): {}\n",
            prov.name, prov.id, models_list
        ));
    }
    out.push_str("</available_models>");
    Some(out)
}

/// Formats the live session agent roster plus globally active/recent chats for transient injection at the tail of the request,
/// keeping the system prompt and historical messages byte-for-byte cache-stable across turns.
pub fn format_active_agents_tail(ctx: &AgentPromptContext<'_>) -> Option<String> {
    if ctx.self_chat.is_some_and(|c| c.no_tools) {
        return None;
    }
    if ctx.teammates.is_empty() && ctx.external_chats.is_empty() {
        return None;
    }

    let mut out = String::from("<active_agents>\n");
    if !ctx.teammates.is_empty() {
        out.push_str("Active agents in this session:\n");
        for mate in ctx.teammates {
            let handle = agent_handle_of(mate);
            let is_self = ctx.self_chat.is_some_and(|s| s.id == mate.id);
            let role_preview = if mate.is_root_chat() {
                "root orchestrator".to_string()
            } else if mate.is_side_chat {
                if mate.title.trim().is_empty() {
                    "side chat".to_string()
                } else {
                    let t: String = mate.title.trim().chars().take(60).collect();
                    format!("side chat \"{t}\"")
                }
            } else if mate.agent_role.trim().is_empty() {
                "subagent".to_string()
            } else {
                mate.agent_role.trim().chars().take(72).collect()
            };
            out.push_str(&format!(
                "- `@{handle}` (id: `{}`, model: `{}`, status: `{}`, role: {}){}\n",
                mate.id,
                mate.model,
                mate.status,
                role_preview,
                if is_self { " [YOU]" } else { "" }
            ));
        }
    }

    if !ctx.external_chats.is_empty() {
        if !ctx.teammates.is_empty() {
            out.push('\n');
        }
        out.push_str("Other active/recent chats (last 1h — address by ID via Send_Agent_Message / Read_Agent_Chat):\n");
        for ext in ctx.external_chats {
            let kind = if ext.is_root_chat() {
                "main chat".to_string()
            } else if ext.is_side_chat {
                format!("side chat @{}", agent_handle_of(ext))
            } else {
                format!("subagent @{}", agent_handle_of(ext))
            };
            let title_label: String = if ext.title.trim().is_empty() {
                "(untitled)".to_string()
            } else {
                ext.title.trim().chars().take(72).collect()
            };
            out.push_str(&format!(
                "- id: `{}` (full_id: `{}`, kind: {}, title: \"{}\", model: `{}`, status: `{}`, updated: `{}`)\n",
                ext.short_id(),
                ext.id,
                kind,
                title_label,
                ext.model,
                ext.status,
                ext.updated_at
            ));
        }
    }

    out.push_str("</active_agents>");
    Some(out)
}

fn format_tokens_grouped(n: u64) -> String {
    let digits = n.to_string();
    let len = digits.len();
    let mut out = String::with_capacity(len + len / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Formats a transient `<context_window>` tail block reporting current token usage against the 256,000-token limit.
pub fn format_context_window_tail(context_tokens: u64) -> String {
    let pct = (context_tokens as f64 / CONTEXT_WINDOW_LIMIT_TOKENS as f64) * 100.0;
    let used = format_tokens_grouped(context_tokens);
    let limit = format_tokens_grouped(CONTEXT_WINDOW_LIMIT_TOKENS);

    if context_tokens >= COMPACT_SOFT_WARNING_TOKENS {
        format!(
            "<context_window>\nCurrent context window: {used} / {limit} tokens ({pct:.1}%). Context usage is approaching the {limit}-token limit — choose a convenient logical boundary soon and call `{COMPACT_TOOL_NAME}` to reset your window via self-handoff.\n</context_window>"
        )
    } else {
        format!(
            "<context_window>\nCurrent context window: {used} / {limit} tokens ({pct:.1}%).\n</context_window>"
        )
    }
}

/// Formats a compact single-line `[context_window: ...]` meter for appending to the latest tool result
/// inside a multi-step agent turn without mutating earlier messages or invalidating prefix caches.
pub fn format_inline_context_meter(context_tokens: u64) -> String {
    let pct = (context_tokens as f64 / CONTEXT_WINDOW_LIMIT_TOKENS as f64) * 100.0;
    let used = format_tokens_grouped(context_tokens);
    let limit = format_tokens_grouped(CONTEXT_WINDOW_LIMIT_TOKENS);

    if context_tokens >= COMPACT_SOFT_WARNING_TOKENS {
        format!(
            "[context_window: {used} / {limit} tokens ({pct:.1}%) — high usage, call {COMPACT_TOOL_NAME} at next clean pause]"
        )
    } else {
        format!("[context_window: {used} / {limit} tokens ({pct:.1}%)]")
    }
}

fn format_display_path(cwd: &Path, raw_path: &str) -> String {
    let resolved = resolve_tool_path(cwd, raw_path);
    let clean_resolved = strip_verbatim_prefix(&resolved);
    let clean_cwd = strip_verbatim_prefix(cwd);
    if let Ok(rel) = Path::new(&clean_resolved).strip_prefix(Path::new(&clean_cwd)) {
        let rel_str = rel.to_string_lossy();
        if rel_str.is_empty() {
            return ".".to_string();
        }
        return rel_str.into_owned();
    }
    clean_resolved
}

/// Extracts a concise single-line label (path, search query, command, or terminal action) for the UI tool header.
pub fn summarize_tool_call(name: &str, arguments_json: &str, cwd: &Path) -> String {
    let Ok(args) = parse_arguments(arguments_json, name) else {
        return String::new();
    };

    match name {
        "Read_File" | "Write_File" | "Edit_File" | "Delete_File" | "View_Media"
        | "View_Image" => {
            let Some(raw_path) = args
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return String::new();
            };

            format_display_path(cwd, raw_path)
        }
        "Move_File" => {
            let src = args
                .get("source")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|p| format_display_path(cwd, p));
            let dst = args
                .get("destination")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|p| format_display_path(cwd, p));
            match (src, dst) {
                (Some(s), Some(d)) => truncate_chars(&format!("{s} -> {d}"), SUMMARY_MAX_CHARS),
                (Some(s), None) => truncate_chars(&s, SUMMARY_MAX_CHARS),
                (None, Some(d)) => truncate_chars(&d, SUMMARY_MAX_CHARS),
                (None, None) => String::new(),
            }
        }
        "Grep" => {
            let pat = args
                .get("pattern")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|p| format_display_path(cwd, p));
            match (pat, path) {
                (Some(p), Some(dir)) => truncate_chars(&format!("{p} in {dir}"), SUMMARY_MAX_CHARS),
                (Some(p), None) => truncate_chars(p, SUMMARY_MAX_CHARS),
                (None, Some(dir)) => dir,
                (None, None) => String::new(),
            }
        }
        "Find_Files" => {
            let pat = args
                .get("pattern")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|p| format_display_path(cwd, p));
            match (pat, path) {
                (Some(p), Some(dir)) => truncate_chars(&format!("{p} in {dir}"), SUMMARY_MAX_CHARS),
                (Some(p), None) => truncate_chars(p, SUMMARY_MAX_CHARS),
                (None, Some(dir)) => dir,
                (None, None) => ".".to_string(),
            }
        }
        "Powershell" => {
            let Some(cmd) = args.get("command").and_then(Value::as_str) else {
                return String::new();
            };
            let collapsed = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
            let detached = args
                .get("detached")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if detached {
                truncate_chars(&format!("[detached] {collapsed}"), SUMMARY_MAX_CHARS)
            } else {
                truncate_chars(&collapsed, SUMMARY_MAX_CHARS)
            }
        }
        "Background_Terminal" => {
            let Some(cmd) = args.get("command").and_then(Value::as_str) else {
                return String::new();
            };
            let collapsed = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
            truncate_chars(&collapsed, SUMMARY_MAX_CHARS)
        }
        "Manage_Terminal" => {
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let terminal_id = args
                .get("terminal_id")
                .or_else(|| args.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");

            match (action.is_empty(), terminal_id.is_empty()) {
                (false, false) => format!("{action} {terminal_id}"),
                (false, true) => action.to_string(),
                (true, false) => terminal_id.to_string(),
                (true, true) => String::new(),
            }
        }
        "Ask_Choice" => {
            let Some(question) = args
                .get("question")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return String::new();
            };
            truncate_chars(question, SUMMARY_MAX_CHARS)
        }
        COMPACT_TOOL_NAME => {
            let Some(focus) = args
                .get("focus")
                .and_then(Value::as_str)
                .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
                .filter(|s| !s.is_empty())
            else {
                return "compact context".to_string();
            };
            truncate_chars(&focus, SUMMARY_MAX_CHARS)
        }
        "Schedule_Wakeup" => {
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("schedule");
            match action {
                "list" => "list".to_string(),
                "cancel_all" => "cancel all".to_string(),
                "cancel" => match args
                    .get("timer_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(id) => truncate_chars(&format!("cancel {id}"), SUMMARY_MAX_CHARS),
                    None => "cancel".to_string(),
                },
                _ => {
                    let delay = args.get("delay_secs").and_then(Value::as_u64);
                    let reason = args
                        .get("reason")
                        .and_then(Value::as_str)
                        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
                        .filter(|s| !s.is_empty());
                    match (delay, reason) {
                        (Some(s), Some(r)) => {
                            truncate_chars(&format!("in {s}s · {r}"), SUMMARY_MAX_CHARS)
                        }
                        (Some(s), None) => format!("in {s}s"),
                        (None, Some(r)) => truncate_chars(&r, SUMMARY_MAX_CHARS),
                        (None, None) => "schedule wakeup".to_string(),
                    }
                }
            }
        }
        "Delete_Terminal" => args
            .get("terminal_id")
            .or_else(|| args.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string(),
        "Notify_Owner_Urgent" => {
            let mins = args
                .get("duration_minutes")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0);
            let reason = args
                .get("reason")
                .and_then(Value::as_str)
                .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
                .filter(|s| !s.is_empty());
            match (mins, reason) {
                (Some(m), Some(r)) => truncate_chars(
                    &format!("{}m · {r}", (m.round() as i64).max(1)),
                    SUMMARY_MAX_CHARS,
                ),
                (Some(m), None) => format!("{}m urgent alert", (m.round() as i64).max(1)),
                (None, Some(r)) => truncate_chars(&r, SUMMARY_MAX_CHARS),
                (None, None) => "urgent owner alert".to_string(),
            }
        }
        "Manage_Tasks" => {
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("tasks");
            let detail = args
                .get("content")
                .and_then(Value::as_str)
                .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    args.get("tasks")
                        .and_then(Value::as_array)
                        .filter(|a| !a.is_empty())
                        .map(|a| format!("{} item(s)", a.len()))
                })
                .or_else(|| {
                    args.get("task_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                })
                .or_else(|| {
                    args.get("task_ids")
                        .and_then(Value::as_array)
                        .filter(|a| !a.is_empty())
                        .map(|a| format!("{} task(s)", a.len()))
                })
                .or_else(|| {
                    args.get("reason")
                        .and_then(Value::as_str)
                        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
                        .filter(|s| !s.is_empty())
                });
            match detail {
                Some(d) => truncate_chars(&format!("{action} · {d}"), SUMMARY_MAX_CHARS),
                None => action.to_string(),
            }
        }
        "Spawn_Subagent" => {
            let handle = args
                .get("name")
                .and_then(Value::as_str)
                .map(|s| s.trim().trim_start_matches('@').trim())
                .filter(|s| !s.is_empty());
            let model = args
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let wait = args.get("wait").and_then(Value::as_bool).unwrap_or(true);
            let mode = if wait { "" } else { " (async)" };
            match (handle, model) {
                (Some(h), Some(m)) => truncate_chars(&format!("@{h} · {m}{mode}"), SUMMARY_MAX_CHARS),
                (Some(h), None) => truncate_chars(&format!("@{h}{mode}"), SUMMARY_MAX_CHARS),
                (None, Some(m)) => truncate_chars(&format!("{m}{mode}"), SUMMARY_MAX_CHARS),
                (None, None) => {
                    let task = args
                        .get("task")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                    truncate_chars(&task, SUMMARY_MAX_CHARS)
                }
            }
        }
        "Create_Chat" => {
            let title = args
                .get("title")
                .and_then(Value::as_str)
                .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
                .filter(|s| !s.is_empty());
            let model = args
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let wait = args.get("wait").and_then(Value::as_bool).unwrap_or(false);
            let mode = if wait { " (wait)" } else { "" };
            match (title, model) {
                (Some(t), Some(m)) => truncate_chars(&format!("\"{t}\" · {m}{mode}"), SUMMARY_MAX_CHARS),
                (Some(t), None) => truncate_chars(&format!("\"{t}\"{mode}"), SUMMARY_MAX_CHARS),
                (None, Some(m)) => truncate_chars(&format!("{m}{mode}"), SUMMARY_MAX_CHARS),
                (None, None) => String::new(),
            }
        }
        "Send_Agent_Message" => {
            let to = args
                .get("to")
                .or_else(|| args.get("target"))
                .and_then(Value::as_str)
                .map(|s| s.trim().trim_start_matches('@').trim())
                .filter(|s| !s.is_empty())
                .unwrap_or("agent");
            let preview = args
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if preview.is_empty() {
                format!("-> @{to}")
            } else {
                truncate_chars(&format!("-> @{to}: {preview}"), SUMMARY_MAX_CHARS)
            }
        }
        "List_Agents" => {
            if args.get("all").and_then(Value::as_bool) == Some(true) {
                "all chats".to_string()
            } else {
                "active network".to_string()
            }
        }
        "Read_Agent_Chat" => {
            let target = args
                .get("target")
                .and_then(Value::as_str)
                .map(|s| s.trim().trim_start_matches('@').trim())
                .filter(|s| !s.is_empty())
                .unwrap_or("");
            if target.is_empty() {
                String::new()
            } else {
                format!("chat {target}")
            }
        }
        "Stop_Subagent" | "Delete_Subagent" => {
            let target = args
                .get("target")
                .and_then(Value::as_str)
                .map(|s| s.trim().trim_start_matches('@').trim())
                .filter(|s| !s.is_empty())
                .unwrap_or("");
            if target.is_empty() {
                String::new()
            } else {
                format!("@{target}")
            }
        }
        "Manage_Mcp" => {
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("list");
            let target = args
                .get("target")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("self"));
            let mut servers: Vec<&str> = Vec::new();
            if let Some(s) = args
                .get("server")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                servers.push(s);
            }
            if let Some(arr) = args.get("servers").and_then(Value::as_array) {
                for item in arr {
                    if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        servers.push(s);
                    }
                }
            }
            let mut label = action.to_string();
            if !servers.is_empty() {
                label.push(' ');
                label.push_str(&servers.join(", "));
            }
            if let Some(t) = target {
                label.push_str(" (");
                label.push_str(t);
                label.push(')');
            }
            truncate_chars(&label, SUMMARY_MAX_CHARS)
        }
        mcp_name if crate::mcp::is_mcp_tool_name(mcp_name) => {
            let label = mcp_name
                .strip_prefix("mcp__")
                .and_then(|rest| rest.split_once("__"))
                .map(|(srv, tool)| format!("{srv}/{tool}"))
                .unwrap_or_else(|| mcp_name.to_string());
            truncate_chars(&label, SUMMARY_MAX_CHARS)
        }
        _ => String::new(),
    }
}

/// Extracts a concise single-line label for a tool call, delegating MCP tool summaries to `McpManager` when available.
pub fn summarize_tool_call_with_mcp(
    name: &str,
    arguments_json: &str,
    cwd: &Path,
    mcp: Option<&crate::mcp::McpManager>,
) -> String {
    if crate::mcp::is_mcp_tool_name(name) {
        if let Some(mcp_mgr) = mcp {
            let args = parse_arguments(arguments_json, name).unwrap_or_else(|_| json!({}));
            return mcp_mgr.summarize_mcp_call(name, &args);
        }
    }
    summarize_tool_call(name, arguments_json, cwd)
}

async fn require_terminal_approval_if_read_only(
    ctx: &ToolContext<'_>,
    effective_chat: Option<&ChatSummary>,
    tool_name: &str,
    args: &Value,
) -> Result<(), String> {
    if !effective_chat.is_some_and(|c| c.access_mode.is_read_only())
        || !matches!(
            tool_name,
            "Powershell" | "Background_Terminal" | "Manage_Terminal"
        )
    {
        return Ok(());
    }

    let Some(info) = approval::build_terminal_approval_info(
        ctx.chat_id,
        ctx.tool_call_id,
        tool_name,
        args,
        ctx.default_cwd,
        ctx.terminals,
    )?
    else {
        return Ok(());
    };

    let Some(app_state) = ctx.state else {
        return Err("Terminal approval state is unavailable in Read Only mode.".to_string());
    };

    match approval::await_terminal_approval(
        app_state,
        info,
        ctx.cancel_rx.clone(),
        ctx.steer_rx.clone(),
    )
    .await?
    {
        crate::models::ApprovalDecision::Approve => Ok(()),
        crate::models::ApprovalDecision::Deny => Err("[Command denied by user]".to_string()),
    }
}

/// Parses JSON arguments, executes the requested tool, and captures output, error state, and duration.
pub async fn execute_tool(ctx: &ToolContext<'_>, name: &str, arguments_json: &str) -> ToolOutcome {
    let started = Instant::now();

    let args = match parse_arguments(arguments_json, name) {
        Ok(val) => val,
        Err(err) => {
            return ToolOutcome {
                output: err,
                is_error: true,
                duration_ms: started.elapsed().as_millis() as u64,
                images: Vec::new(),
            };
        }
    };

    let effective_chat: Option<ChatSummary> = match (ctx.chat, ctx.state) {
        (Some(c), Some(app_state)) => {
            let mut cloned = c.clone();
            if let Ok(live_mode) =
                crate::db::chats::get_chat_access_mode(&app_state.db, ctx.chat_id).await
            {
                cloned.access_mode = live_mode;
            }
            Some(cloned)
        }
        (Some(c), None) => Some(c.clone()),
        (None, _) => None,
    };

    if !is_tool_permitted_for_chat(effective_chat.as_ref(), name) {
        let explicitly_denied = effective_chat
            .as_ref()
            .is_some_and(|chat| is_tool_denied_by_list(chat.denied_tools.as_deref(), name));
        let output = if explicitly_denied {
            format!("Tool '{name}' is denied by this chat's denied_tools policy")
        } else if effective_chat
            .as_ref()
            .is_some_and(|chat| chat.access_mode.is_read_only())
        {
            format!("Tool '{name}' is disabled in Read Only access mode.")
        } else if crate::mcp::is_mcp_tool_name(name) {
            format!(
                "Tool '{name}' is not enabled or not permitted for this chat. Call Manage_Mcp(action: \"enable\", servers: [\"<server>\"]) to enable the MCP server first."
            )
        } else {
            format!("Tool '{name}' is not permitted for this subagent")
        };
        return ToolOutcome {
            output,
            is_error: true,
            duration_ms: started.elapsed().as_millis() as u64,
            images: Vec::new(),
        };
    }

    if let Err(err) =
        require_terminal_approval_if_read_only(ctx, effective_chat.as_ref(), name, &args).await
    {
        return ToolOutcome {
            output: err,
            is_error: true,
            duration_ms: started.elapsed().as_millis() as u64,
            images: Vec::new(),
        };
    }

    let backup_ref = ctx
        .snapshots
        .map(|s| (s, ctx.chat_id, ctx.turn_seq, Some(ctx.tool_call_id)));
    let mut images: Vec<ToolImageAttachment> = Vec::new();
    let (output, is_error) = match name {
        "Read_File" => result_to_outcome(files::exec_read_file(ctx.default_cwd, &args).await),
        "Write_File" => {
            let mut deltas = Vec::new();
            let res = files::exec_write_file_tracked(
                ctx.default_cwd,
                &args,
                backup_ref,
                Some(&mut deltas),
            )
            .await;
            if res.is_ok() {
                if let Some(snapshots) = ctx.snapshots {
                    snapshots.invalidate_project_tree_cache(ctx.project_id);
                }
            }
            if res.is_ok() && !deltas.is_empty() {
                if let Some(state) = ctx.state {
                    crate::db::file_changes::record_tool_file_deltas(
                        state,
                        ctx.chat,
                        ctx.chat_id,
                        ctx.turn_seq,
                        &deltas,
                    )
                    .await;
                }
            }
            result_to_outcome(res)
        }
        "Edit_File" => {
            let mut deltas = Vec::new();
            let res = files::exec_edit_file_tracked(
                ctx.default_cwd,
                &args,
                backup_ref,
                Some(&mut deltas),
            )
            .await;
            if res.is_ok() {
                if let Some(snapshots) = ctx.snapshots {
                    snapshots.invalidate_project_tree_cache(ctx.project_id);
                }
            }
            if res.is_ok() && !deltas.is_empty() {
                if let Some(state) = ctx.state {
                    crate::db::file_changes::record_tool_file_deltas(
                        state,
                        ctx.chat,
                        ctx.chat_id,
                        ctx.turn_seq,
                        &deltas,
                    )
                    .await;
                }
            }
            result_to_outcome(res)
        }
        "Move_File" => {
            let mut deltas = Vec::new();
            let res = files::exec_move_file_tracked(
                ctx.default_cwd,
                &args,
                backup_ref,
                Some(&mut deltas),
            )
            .await;
            if res.is_ok() {
                if let Some(snapshots) = ctx.snapshots {
                    snapshots.invalidate_project_tree_cache(ctx.project_id);
                }
            }
            if res.is_ok() && !deltas.is_empty() {
                if let Some(state) = ctx.state {
                    crate::db::file_changes::record_tool_file_deltas(
                        state,
                        ctx.chat,
                        ctx.chat_id,
                        ctx.turn_seq,
                        &deltas,
                    )
                    .await;
                }
            }
            result_to_outcome(res)
        }
        "Delete_File" => {
            let mut deltas = Vec::new();
            let res = files::exec_delete_file_tracked(
                ctx.default_cwd,
                &args,
                backup_ref,
                Some(&mut deltas),
            )
            .await;
            if res.is_ok() {
                if let Some(snapshots) = ctx.snapshots {
                    snapshots.invalidate_project_tree_cache(ctx.project_id);
                }
            }
            if res.is_ok() && !deltas.is_empty() {
                if let Some(state) = ctx.state {
                    crate::db::file_changes::record_tool_file_deltas(
                        state,
                        ctx.chat,
                        ctx.chat_id,
                        ctx.turn_seq,
                        &deltas,
                    )
                    .await;
                }
            }
            result_to_outcome(res)
        }
        "View_Media" | "View_Image" => {
            match images::exec_view_media(ctx.default_cwd, &args, ctx.chat_id, ctx.attachments)
                .await
            {
                Ok(res) => {
                    images.push(res.attachment);
                    (res.output, false)
                }
                Err(err) => (err, true),
            }
        }
        "Grep" => {
            result_to_outcome(search::exec_grep(ctx.default_cwd, &args, ctx.cancel_rx.clone()).await)
        }
        "Find_Files" => result_to_outcome(
            search::exec_find_files(ctx.default_cwd, &args, ctx.cancel_rx.clone()).await,
        ),
        "Powershell" => {
            let detached = args.get("detached").and_then(Value::as_bool) == Some(true);
            let is_readonly_cmd = args
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(powershell::is_definitely_readonly_shell_command);
            let track_snapshot = !detached && !is_readonly_cmd;
            if track_snapshot {
                if let Some(snapshots) = ctx.snapshots {
                    snapshots
                        .begin_shell_tool_snapshot(
                            ctx.chat_id,
                            ctx.turn_seq,
                            ctx.tool_call_id,
                            ctx.project_id,
                            ctx.project_path,
                        )
                        .await;
                }
            }
            let outcome = match powershell::exec_powershell_with_pool(
                ctx.default_cwd,
                &args,
                ctx.cancel_rx.clone(),
                ctx.state.map(|s| &s.ps_pool),
            )
            .await
            {
                Ok((output, is_error)) => (output, is_error),
                Err(err) => (err, true),
            };
            if track_snapshot {
                if let Some(snapshots) = ctx.snapshots {
                    snapshots
                        .finalize_tool_snapshot(ctx.chat_id, ctx.tool_call_id)
                        .await;
                }
            }
            outcome
        }
        "Background_Terminal" => {
            if let Some(snapshots) = ctx.snapshots {
                snapshots
                    .begin_shell_tool_snapshot(
                        ctx.chat_id,
                        ctx.turn_seq,
                        ctx.tool_call_id,
                        ctx.project_id,
                        ctx.project_path,
                    )
                    .await;
            }
            let res = ctx.terminals.start_terminal_with_tool_call(
                ctx.chat_id,
                ctx.turn_seq,
                Some(ctx.tool_call_id),
                ctx.default_cwd,
                &args,
            );
            if res.is_ok() {
                if let Some(snapshots) = ctx.snapshots {
                    snapshots.invalidate_project_tree_cache(ctx.project_id);
                }
            }
            match res {
                Ok((_summary, message)) => (message, false),
                Err(err) => (err, true),
            }
        }
        "Manage_Terminal" => {
            let is_stdin = args
                .get("action")
                .and_then(Value::as_str)
                .is_some_and(|a| a.eq_ignore_ascii_case("stdin"));
            if is_stdin {
                if let Some(snapshots) = ctx.snapshots {
                    snapshots
                        .begin_shell_tool_snapshot(
                            ctx.chat_id,
                            ctx.turn_seq,
                            ctx.tool_call_id,
                            ctx.project_id,
                            ctx.project_path,
                        )
                        .await;
                }
            }
            let outcome = result_to_outcome(ctx.terminals.manage_terminal(ctx.chat_id, &args));
            if is_stdin {
                if let Some(snapshots) = ctx.snapshots {
                    snapshots
                        .finalize_tool_snapshot(ctx.chat_id, ctx.tool_call_id)
                        .await;
                }
            }
            outcome
        }
        "Delete_Terminal" => match ctx.terminals.delete_terminal_from_tool(&args) {
            Ok((term_id, msg)) => {
                if let Some(state) = ctx.state {
                    state.remove_pending_terminal_wakeup(&term_id);
                    state.broadcast_event(crate::models::GlobalEvent::TerminalRemoved {
                        id: term_id,
                    });
                }
                (msg, false)
            }
            Err(err) => (err, true),
        },
        "Ask_Choice" => match ctx.state {
            Some(app_state) => match choice::exec_ask_choice(
                &app_state.choices,
                ctx.chat_id,
                ctx.tool_call_id,
                &args,
                ctx.cancel_rx.clone(),
                ctx.steer_rx.clone(),
            )
            .await
            {
                Ok((out, is_err)) => (out, is_err),
                Err(err) => (err, true),
            },
            None => ("Choice registry state is unavailable".to_string(), true),
        },
        COMPACT_TOOL_NAME => {
            if let Some(raw_focus) = args.get("focus") {
                if !raw_focus.is_null() && !raw_focus.is_string() {
                    (
                        "Optional parameter 'focus' for tool 'Compact' must be a string"
                            .to_string(),
                        true,
                    )
                } else {
                    (
                        "Context compaction is handled directly by the active chat stream loop and cannot run standalone".to_string(),
                        true,
                    )
                }
            } else {
                (
                    "Context compaction is handled directly by the active chat stream loop and cannot run standalone".to_string(),
                    true,
                )
            }
        }
        "Spawn_Subagent" => match ctx.state {
            Some(app_state) => match subagents::exec_spawn_subagent_with_tool_call(
                app_state,
                ctx.chat_id,
                Some(ctx.tool_call_id),
                Some(ctx.default_cwd),
                &args,
                ctx.cancel_rx.clone(),
                ctx.steer_rx.clone(),
            )
            .await
            {
                Ok((out, is_err)) => (out, is_err),
                Err(err) => (err, true),
            },
            None => ("Subagent runtime state is unavailable".to_string(), true),
        },
        "Create_Chat" => match ctx.state {
            Some(app_state) => match subagents::exec_create_chat(
                app_state,
                ctx.chat_id,
                ctx.default_cwd,
                &args,
                ctx.cancel_rx.clone(),
                ctx.steer_rx.clone(),
            )
            .await
            {
                Ok((out, is_err)) => (out, is_err),
                Err(err) => (err, true),
            },
            None => ("Chat creation runtime state is unavailable".to_string(), true),
        },
        "Send_Agent_Message" => match ctx.state {
            Some(app_state) => match subagents::exec_send_agent_message(
                app_state,
                ctx.chat_id,
                &args,
                ctx.cancel_rx.clone(),
                ctx.steer_rx.clone(),
            )
            .await
            {
                Ok((out, is_err)) => (out, is_err),
                Err(err) => (err, true),
            },
            None => ("Subagent runtime state is unavailable".to_string(), true),
        },
        "List_Agents" => match ctx.state {
            Some(app_state) => {
                result_to_outcome(subagents::exec_list_agents(app_state, ctx.chat_id, &args).await)
            }
            None => ("Subagent runtime state is unavailable".to_string(), true),
        },
        "Read_Agent_Chat" => match ctx.state {
            Some(app_state) => result_to_outcome(
                subagents::exec_read_agent_chat(app_state, ctx.chat_id, &args).await,
            ),
            None => ("Subagent runtime state is unavailable".to_string(), true),
        },
        "Stop_Subagent" => match ctx.state {
            Some(app_state) => {
                result_to_outcome(subagents::exec_stop_subagent(app_state, ctx.chat_id, &args).await)
            }
            None => ("Subagent runtime state is unavailable".to_string(), true),
        },
        "Delete_Subagent" => match ctx.state {
            Some(app_state) => result_to_outcome(
                subagents::exec_delete_subagent(app_state, ctx.chat_id, &args).await,
            ),
            None => ("Subagent runtime state is unavailable".to_string(), true),
        },
        "Schedule_Wakeup" => {
            let action_res = match args.get("action") {
                None | Some(Value::Null) => Ok("schedule"),
                Some(Value::String(s)) => {
                    let trimmed = s.trim();
                    if trimmed.is_empty() {
                        Ok("schedule")
                    } else {
                        Ok(trimmed)
                    }
                }
                Some(_) => Err(
                    "Optional parameter 'action' for tool 'Schedule_Wakeup' must be a string"
                        .to_string(),
                ),
            };
            match action_res {
                Err(err) => (err, true),
                Ok("list") => match ctx.state {
                    Some(state) => {
                        let timers = state.list_scheduled_wakeups(ctx.chat_id);
                        if timers.is_empty() {
                            ("No active scheduled wakeups for this chat.".to_string(), false)
                        } else {
                            let mut out = format!("Active scheduled wakeups ({}):\n", timers.len());
                            for timer in timers {
                                let reason_str = timer
                                    .reason
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|r| !r.is_empty())
                                    .unwrap_or("Scheduled timer elapsed");
                                out.push_str(&format!(
                                    "- [{}] remaining: {}s (initial: {}s) — {}\n",
                                    timer.id, timer.remaining_secs, timer.delay_secs, reason_str
                                ));
                            }
                            (out.trim_end().to_string(), false)
                        }
                    }
                    None => (
                        "AppState unavailable for Schedule_Wakeup".to_string(),
                        true,
                    ),
                },
                Ok("cancel") => {
                    let timer_id = args
                        .get("timer_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    match (timer_id, ctx.state) {
                        (None, _) => (
                            "Missing required string parameter 'timer_id' for Schedule_Wakeup action 'cancel'"
                                .to_string(),
                            true,
                        ),
                        (Some(_), None) => (
                            "AppState unavailable for Schedule_Wakeup".to_string(),
                            true,
                        ),
                        (Some(timer_id), Some(state)) => {
                            if state.cancel_scheduled_wakeup(ctx.chat_id, timer_id) {
                                if state.task_waiting_reason(ctx.chat_id).is_some() {
                                    let _ = crate::api::tasks::broadcast_tasks_snapshot(
                                        state,
                                        ctx.chat_id,
                                    )
                                    .await;
                                }
                                (format!("Cancelled scheduled wakeup '{timer_id}'."), false)
                            } else {
                                (
                                    format!(
                                        "Scheduled wakeup '{timer_id}' not found for this chat."
                                    ),
                                    true,
                                )
                            }
                        }
                    }
                }
                Ok("cancel_all") => match ctx.state {
                    Some(state) => {
                        let count = state.cancel_all_scheduled_wakeups(ctx.chat_id);
                        if count > 0 && state.task_waiting_reason(ctx.chat_id).is_some() {
                            let _ = crate::api::tasks::broadcast_tasks_snapshot(state, ctx.chat_id)
                                .await;
                        }
                        if count == 0 {
                            (
                                "No active scheduled wakeups to cancel for this chat.".to_string(),
                                false,
                            )
                        } else {
                            (
                                format!("Cancelled {count} scheduled wakeup(s) for this chat."),
                                false,
                            )
                        }
                    }
                    None => (
                        "AppState unavailable for Schedule_Wakeup".to_string(),
                        true,
                    ),
                },
                Ok("schedule") => {
                    let delay_secs = match args.get("delay_secs").and_then(Value::as_u64) {
                        Some(secs) if (1..=86_400).contains(&secs) => Ok(secs),
                        Some(_) => Err(
                            "Parameter 'delay_secs' for tool 'Schedule_Wakeup' must be between 1 and 86400 seconds"
                                .to_string(),
                        ),
                        None => match args.get("delay_secs").and_then(Value::as_i64) {
                            Some(_) => Err(
                                "Parameter 'delay_secs' for tool 'Schedule_Wakeup' must be between 1 and 86400 seconds"
                                    .to_string(),
                            ),
                            None => Err(
                                "Missing required integer parameter 'delay_secs' for tool 'Schedule_Wakeup'"
                                    .to_string(),
                            ),
                        },
                    };
                    let reason_res = match args.get("reason") {
                        None | Some(Value::Null) => Ok("Scheduled timer elapsed".to_string()),
                        Some(Value::String(s)) => {
                            let trimmed = s.trim();
                            if trimmed.is_empty() {
                                Ok("Scheduled timer elapsed".to_string())
                            } else {
                                Ok(trimmed.to_string())
                            }
                        }
                        Some(_) => Err(
                            "Optional parameter 'reason' for tool 'Schedule_Wakeup' must be a string"
                                .to_string(),
                        ),
                    };
                    match (delay_secs, reason_res) {
                        (Err(err), _) | (_, Err(err)) => (err, true),
                        (Ok(delay_secs), Ok(reason)) => match ctx.state {
                            Some(state) => {
                                let timer_id = state.schedule_wakeup(
                                    ctx.chat_id,
                                    ctx.turn_seq,
                                    delay_secs,
                                    reason.clone(),
                                );
                                if state.task_waiting_reason(ctx.chat_id).is_some() {
                                    let _ = crate::api::tasks::broadcast_tasks_snapshot(
                                        state,
                                        ctx.chat_id,
                                    )
                                    .await;
                                }
                                (
                                    format!(
                                        "Scheduled wakeup '{timer_id}' in {delay_secs}s (reason: {reason}). You can finish your turn now; you will be woken automatically when the timer elapses."
                                    ),
                                    false,
                                )
                            }
                            None => (
                                "AppState unavailable for Schedule_Wakeup".to_string(),
                                true,
                            ),
                        },
                    }
                }
                Ok(other) => (
                    format!(
                        "Unsupported Schedule_Wakeup action '{other}'. Expected one of: schedule, list, cancel, cancel_all"
                    ),
                    true,
                ),
            }
        }
        "Manage_Tasks" => match ctx.state {
            Some(app_state) => {
                result_to_outcome(tasks::exec_manage_tasks(app_state, ctx.chat_id, &args).await)
            }
            None => ("AppState unavailable for Manage_Tasks".to_string(), true),
        },
        "Manage_Mcp" => match ctx.state {
            Some(app_state) => {
                match mcp_control::exec_manage_mcp(app_state, ctx.chat_id, &args).await {
                    Ok((out, is_err)) => (out, is_err),
                    Err(err) => (err, true),
                }
            }
            None => ("AppState unavailable for Manage_Mcp".to_string(), true),
        },
        "Notify_Owner_Urgent" => {
            let reason = args
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let mins = args
                .get("duration_minutes")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0 && *v <= 30.0);
            match (reason, mins, ctx.state) {
                (None, _, _) => (
                    "Missing required non-empty string parameter 'reason' for tool 'Notify_Owner_Urgent'".to_string(),
                    true,
                ),
                (_, None, _) => (
                    "Parameter 'duration_minutes' for tool 'Notify_Owner_Urgent' must be a positive number between 1 and 30".to_string(),
                    true,
                ),
                (_, _, None) => (
                    "AppState unavailable for Notify_Owner_Urgent".to_string(),
                    true,
                ),
                (Some(reason), Some(mins), Some(app_state)) => {
                    let allow_short = app_state.usage_guard.config().allow_short_urgent;
                    if !allow_short && !(1.0..=30.0).contains(&mins) {
                        (
                            "Parameter 'duration_minutes' for tool 'Notify_Owner_Urgent' must be between 1 and 30".to_string(),
                            true,
                        )
                    } else if allow_short && (mins <= 0.0 || mins > 30.0) {
                        (
                            "Parameter 'duration_minutes' for tool 'Notify_Owner_Urgent' must be between 0.01 and 30".to_string(),
                            true,
                        )
                    } else {
                        let duration_secs = (mins * 60.0).round() as i64;
                        match crate::db::chats::get_chat(&app_state.db, ctx.chat_id).await {
                            Ok(chat) => match app_state
                                .notify_owner_urgent(&chat, reason, duration_secs)
                                .await
                            {
                                Ok(record) => (
                                    format!(
                                        "Urgent push alert '{}' sent to owner (PC + mobile) for chat '{}'. When clicked, strictly this chat will unlock for {}s. Reason: {}",
                                        record.id, record.chat_title, record.duration_secs, record.reason
                                    ),
                                    false,
                                ),
                                Err(err) => (
                                    format!("Failed to send urgent owner alert: {err}"),
                                    true,
                                ),
                            },
                            Err(err) => (
                                format!("Failed to load chat metadata for Notify_Owner_Urgent: {err}"),
                                true,
                            ),
                        }
                    }
                }
            }
        }
        mcp_name if crate::mcp::is_mcp_tool_name(mcp_name) => match ctx.state {
            Some(app_state) => {
                let permitted = ctx.chat.is_some_and(|chat| {
                    app_state.mcp.is_tool_permitted(
                        mcp_name,
                        chat.read_only,
                        chat.allowed_tools.as_deref(),
                        chat.denied_tools.as_deref(),
                        chat.enabled_mcp_servers.as_slice(),
                    )
                });
                if !permitted {
                    (
                        format!(
                            "Tool '{mcp_name}' is not enabled or not permitted for this chat. Call Manage_Mcp(action: \"enable\", servers: [\"<server>\"]) to enable the MCP server first."
                        ),
                        true,
                    )
                } else {
                    match app_state
                        .mcp
                        .execute_mcp_tool(
                            ctx.chat_id,
                            mcp_name,
                            &args,
                            ctx.attachments,
                            ctx.cancel_rx.clone(),
                        )
                        .await
                    {
                        Ok((out, is_err, mcp_imgs)) => {
                            images = mcp_imgs;
                            (out, is_err)
                        }
                        Err(err) => (err, true),
                    }
                }
            }
            None => ("MCP manager state is unavailable".to_string(), true),
        },
        _ => (format!("Unknown tool: {name}"), true),
    };

    ToolOutcome {
        output,
        is_error,
        duration_ms: started.elapsed().as_millis() as u64,
        images,
    }
}

fn parse_arguments(arguments_json: &str, tool_name: &str) -> Result<Value, String> {
    let trimmed = arguments_json.trim();
    if trimmed.is_empty() {
        return Ok(json!({}));
    }

    let parsed: Value = serde_json::from_str(trimmed)
        .map_err(|err| format!("Invalid JSON arguments for tool '{tool_name}': {err}"))?;

    if !parsed.is_object() {
        return Err(format!(
            "Tool arguments for '{tool_name}' must be a JSON object"
        ));
    }

    Ok(parsed)
}

fn result_to_outcome(res: Result<String, String>) -> (String, bool) {
    match res {
        Ok(output) => (output, false),
        Err(err) => (err, true),
    }
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        return input.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = input.chars().take(keep).collect();
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ReasoningLevel;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn test_cwd() -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(r"C:\work\project")
        } else {
            PathBuf::from("/work/project")
        }
    }

    #[test]
    fn openai_tool_definitions_match_expected_schema() {
        let defs = openai_tool_definitions();
        assert_eq!(defs.len(), 25);

        let names: Vec<&str> = defs
            .iter()
            .filter_map(|d| d["function"]["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "Read_File",
                "Write_File",
                "Edit_File",
                "Move_File",
                "Delete_File",
                "View_Media",
                "Grep",
                "Find_Files",
                "Powershell",
                "Background_Terminal",
                "Manage_Terminal",
                "Ask_Choice",
                "Spawn_Subagent",
                "Send_Agent_Message",
                "List_Agents",
                "Read_Agent_Chat",
                "Stop_Subagent",
                "Delete_Subagent",
                "Compact",
                "Schedule_Wakeup",
                "Delete_Terminal",
                "Manage_Tasks",
                "Create_Chat",
                "Manage_Mcp",
                "Notify_Owner_Urgent",
            ]
        );

        for def in &defs {
            assert_eq!(def["type"], "function");
            assert!(def["function"]["description"].as_str().is_some_and(|s| !s.is_empty()));
            assert_eq!(def["function"]["parameters"]["type"], "object");
        }

        assert_eq!(defs[0]["function"]["parameters"]["required"], json!(["path"]));
        assert_eq!(
            defs[1]["function"]["parameters"]["required"],
            json!(["path", "content"])
        );
        assert_eq!(defs[2]["function"]["parameters"]["required"], json!(["path"]));
        assert_eq!(
            defs[2]["function"]["parameters"]["properties"]["edits"]["type"],
            json!("array")
        );
        assert_eq!(
            defs[3]["function"]["parameters"]["required"],
            json!(["source", "destination"])
        );
        assert_eq!(defs[4]["function"]["parameters"]["required"], json!(["path"]));
        assert_eq!(defs[5]["function"]["parameters"]["required"], json!(["path"]));
        assert_eq!(defs[6]["function"]["parameters"]["required"], json!(["pattern"]));
        assert!(defs[7]["function"]["parameters"].get("required").is_none());
        assert_eq!(defs[8]["function"]["parameters"]["required"], json!(["command"]));
        assert_eq!(
            defs[8]["function"]["parameters"]["properties"]["detached"]["default"],
            json!(false)
        );
        assert_eq!(defs[9]["function"]["parameters"]["required"], json!(["command"]));
        assert_eq!(
            defs[9]["function"]["parameters"]["properties"]["wake_on_exit"]["default"],
            json!(true)
        );
        assert_eq!(defs[10]["function"]["parameters"]["required"], json!(["action"]));
        assert_eq!(
            defs[10]["function"]["parameters"]["properties"]["action"]["enum"],
            json!(["read", "kill", "stdin", "list"])
        );
        assert_eq!(
            defs[11]["function"]["parameters"]["required"],
            json!(["question", "options"])
        );
        assert_eq!(defs[12]["function"]["parameters"]["required"], json!(["task"]));
        assert_eq!(
            defs[12]["function"]["parameters"]["properties"]["include_rules"]["default"],
            json!(false)
        );
        assert_eq!(
            defs[12]["function"]["parameters"]["properties"]["delete"]["default"],
            json!(false)
        );
        assert_eq!(
            defs[12]["function"]["parameters"]["properties"]["can_create_chat"]["default"],
            json!(false)
        );
        assert_eq!(
            defs[12]["function"]["parameters"]["properties"]["mcp_servers"]["type"],
            json!("array")
        );
        assert_eq!(
            defs[13]["function"]["parameters"]["required"],
            json!(["to", "message"])
        );
        assert!(defs[14]["function"]["parameters"].get("required").is_none());
        assert_eq!(defs[15]["function"]["parameters"]["required"], json!(["target"]));
        assert_eq!(defs[16]["function"]["parameters"]["required"], json!(["target"]));
        assert_eq!(defs[17]["function"]["parameters"]["required"], json!(["target"]));
        assert!(defs[18]["function"]["parameters"].get("required").is_none());
        assert_eq!(
            defs[18]["function"]["parameters"]["properties"]["focus"]["type"],
            json!("string")
        );
        assert_eq!(
            defs[19]["function"]["parameters"]["required"],
            json!([])
        );
        assert_eq!(
            defs[19]["function"]["parameters"]["properties"]["action"]["enum"],
            json!(["schedule", "list", "cancel", "cancel_all"])
        );
        assert_eq!(
            defs[19]["function"]["parameters"]["properties"]["delay_secs"]["type"],
            json!("integer")
        );
        assert_eq!(
            defs[19]["function"]["parameters"]["properties"]["reason"]["type"],
            json!("string")
        );
        assert_eq!(
            defs[19]["function"]["parameters"]["properties"]["timer_id"]["type"],
            json!("string")
        );
        assert_eq!(
            defs[20]["function"]["parameters"]["required"],
            json!(["terminal_id"])
        );
        assert_eq!(
            defs[21]["function"]["parameters"]["required"],
            json!(["action"])
        );
        assert_eq!(
            defs[22]["function"]["parameters"]["required"],
            json!(["project", "title", "model", "prompt"])
        );
        assert_eq!(
            defs[22]["function"]["parameters"]["properties"]["wait"]["default"],
            json!(false)
        );
        assert_eq!(
            defs[22]["function"]["parameters"]["properties"]["notify_on_complete"]["default"],
            json!(false)
        );
        assert_eq!(
            defs[23]["function"]["parameters"]["required"],
            json!(["action"])
        );
    }

    #[test]
    fn subagent_tool_permission_filtering_respects_flags_and_preserves_comms() {
        let restricted = ChatSummary {
            id: "sub-1".to_string(),
            title: "@scout".to_string(),
            project_id: None,
            provider_id: None,
            model: "gemini-3.5-flash-lite".to_string(),
            reasoning: ReasoningLevel::Off,
            status: "idle".to_string(),
            root_chat_id: Some("root-1".to_string()),
            parent_chat_id: Some("root-1".to_string()),
            agent_name: Some("scout".to_string()),
            agent_role: "Scout".to_string(),
            read_only: true,
            access_mode: crate::models::AccessMode::All,
            can_spawn: false,
            can_create_chat: false,
            include_rules: false,
            rule_profile: None,
            rule_overrides: None,
            allowed_tools: Some(vec![
                "Read_File".to_string(),
                "Write_File".to_string(),
                "Move_File".to_string(),
                "Delete_File".to_string(),
                "Ask_Choice".to_string(),
            ]),
            denied_tools: None,
            enabled_mcp_servers: Vec::new(),
            spawned_on_root_seq: Some(1),
            spawned_on_tool_call_id: None,
            is_side_chat: false,
            auto_delete_on_finish: false,
            no_tools: false,
            context_tokens: 0,
            pinned_at: None,
            created_at: String::new(),
            updated_at: String::new(),
        };

        let filtered = openai_tool_definitions_for_chat(Some(&restricted));
        let names: Vec<&str> = filtered
            .iter()
            .filter_map(|d| d["function"]["name"].as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "Read_File",
                "Send_Agent_Message",
                "List_Agents",
                "Read_Agent_Chat",
                "Schedule_Wakeup"
            ]
        );
        assert!(is_tool_permitted_for_chat(
            Some(&restricted),
            "Schedule_Wakeup"
        ));
        assert!(!is_tool_permitted_for_chat(
            Some(&restricted),
            "Delete_Subagent"
        ));
        assert!(!is_tool_permitted_for_chat(
            Some(&restricted),
            "Delete_Terminal"
        ));
        assert!(!is_tool_permitted_for_chat(Some(&restricted), "Move_File"));
        assert!(!is_tool_permitted_for_chat(Some(&restricted), "Delete_File"));
        assert!(!is_tool_permitted_for_chat(Some(&restricted), "Ask_Choice"));
        assert!(!is_tool_permitted_for_chat(
            Some(&restricted),
            "Manage_Tasks"
        ));
        assert!(!is_tool_permitted_for_chat(Some(&restricted), "Compact"));
        assert!(!is_tool_permitted_for_chat(
            Some(&restricted),
            "mcp__github__list_issues"
        ));

        let mut restricted_with_compact = restricted.clone();
        restricted_with_compact.allowed_tools =
            Some(vec!["Read_File".to_string(), "Compact".to_string()]);
        assert!(is_tool_permitted_for_chat(
            Some(&restricted_with_compact),
            "Compact"
        ));

        let mut read_only_worker =
            make_test_chat("sub-ro", Some("root-1"), Some("ro-scout"), false, "idle");
        read_only_worker.read_only = true;
        read_only_worker.can_spawn = false;
        assert!(is_tool_permitted_for_chat(Some(&read_only_worker), "Compact"));

        let mut side_chat =
            make_test_chat("side-1", Some("root-1"), Some("btw-1"), true, "idle");
        side_chat.is_side_chat = true;
        side_chat.can_create_chat = true;
        assert!(is_tool_permitted_for_chat(Some(&side_chat), "Compact"));
        assert!(!is_tool_permitted_for_chat(Some(&side_chat), "Ask_Choice"));
        assert!(is_tool_permitted_for_chat(Some(&side_chat), "Create_Chat"));

        let mut root_chat = make_test_chat("root-1", None, None, true, "idle");
        assert!(is_tool_permitted_for_chat(Some(&root_chat), "Ask_Choice"));
        assert!(is_tool_permitted_for_chat(Some(&root_chat), "Create_Chat"));
        assert!(is_tool_permitted_for_chat(Some(&root_chat), "Manage_Mcp"));
        assert!(is_tool_permitted_for_chat(Some(&root_chat), "Compact"));
        assert!(is_tool_permitted_for_chat(Some(&root_chat), "Move_File"));
        assert!(is_tool_permitted_for_chat(Some(&root_chat), "Delete_File"));
        // MCP tools are OFF by default when enabled_mcp_servers is empty.
        assert!(!is_tool_permitted_for_chat(
            Some(&root_chat),
            "mcp__github__list_issues"
        ));
        root_chat.enabled_mcp_servers = vec!["srv-github".to_string()];
        assert!(is_tool_permitted_for_chat(
            Some(&root_chat),
            "mcp__github__list_issues"
        ));

        let sub_default = make_test_chat("sub-def", Some("root-1"), Some("w"), false, "idle");
        assert!(!is_tool_permitted_for_chat(Some(&sub_default), "Create_Chat"));
        assert!(is_tool_permitted_for_chat(Some(&sub_default), "Manage_Mcp"));

        let mut sub_can_create = sub_default.clone();
        sub_can_create.can_create_chat = true;
        assert!(is_tool_permitted_for_chat(Some(&sub_can_create), "Create_Chat"));

        let mut sub_ro_create = sub_can_create.clone();
        sub_ro_create.read_only = true;
        assert!(!is_tool_permitted_for_chat(Some(&sub_ro_create), "Create_Chat"));

        let mut wildcard_mcp = make_test_chat("sub-mcp", Some("root-1"), Some("mcp"), false, "idle");
        wildcard_mcp.allowed_tools = Some(vec!["mcp:*".to_string()]);
        // Still disabled until at least one MCP server is enabled for the subagent.
        assert!(!is_tool_permitted_for_chat(
            Some(&wildcard_mcp),
            "mcp__github__list_issues"
        ));
        wildcard_mcp.enabled_mcp_servers = vec!["srv-github".to_string()];
        assert!(is_tool_permitted_for_chat(
            Some(&wildcard_mcp),
            "mcp__github__list_issues"
        ));
        assert!(!is_tool_permitted_for_chat(Some(&wildcard_mcp), "Ask_Choice"));

        // Subagent with explicit non-MCP allowed_tools + enabled_mcp_servers can still call its enabled MCP tools.
        let mut scoped_worker =
            make_test_chat("sub-scoped", Some("root-1"), Some("scoped"), false, "idle");
        scoped_worker.allowed_tools = Some(vec!["Read_File".to_string()]);
        scoped_worker.enabled_mcp_servers = vec!["srv-github".to_string()];
        assert!(is_tool_permitted_for_chat(
            Some(&scoped_worker),
            "mcp__github__list_issues"
        ));
        assert!(!is_tool_permitted_for_chat(
            Some(&scoped_worker),
            "Manage_Mcp"
        ));
    }

    #[test]
    fn summarize_tool_call_formats_paths_commands_and_terminals() {
        let cwd = test_cwd();

        assert_eq!(
            Path::new(&summarize_tool_call(
                "Read_File",
                r#"{"path":"src/main.rs"}"#,
                &cwd
            )),
            Path::new("src").join("main.rs")
        );

        let inside_abs = cwd.join("Cargo.toml");
        let inside_json = serde_json::json!({ "path": inside_abs.to_string_lossy() }).to_string();
        assert_eq!(summarize_tool_call("Edit_File", &inside_json, &cwd), "Cargo.toml");

        let outside_abs = if cfg!(windows) {
            r"D:\other\notes.txt"
        } else {
            "/other/notes.txt"
        };
        let outside_json = serde_json::json!({ "path": outside_abs }).to_string();
        assert_eq!(
            summarize_tool_call("Write_File", &outside_json, &cwd),
            outside_abs
        );

        let multiline_cmd = serde_json::json!({
            "command": "cargo   test\n  --workspace\n  --nocapture"
        })
        .to_string();
        assert_eq!(
            summarize_tool_call("Powershell", &multiline_cmd, &cwd),
            "cargo test --workspace --nocapture"
        );

        let long_cmd = "x".repeat(120);
        let long_json = serde_json::json!({ "command": long_cmd }).to_string();
        let summarized_long = summarize_tool_call("Background_Terminal", &long_json, &cwd);
        assert_eq!(summarized_long.chars().count(), 90);
        assert!(summarized_long.ends_with("..."));

        assert_eq!(
            summarize_tool_call(
                "Manage_Terminal",
                r#"{"action":"read","terminal_id":"term-1234"}"#,
                &cwd
            ),
            "read term-1234"
        );
        assert_eq!(
            summarize_tool_call("Manage_Terminal", r#"{"action":"list"}"#, &cwd),
            "list"
        );
        assert_eq!(
            Path::new(&summarize_tool_call(
                "View_Image",
                r#"{"path":"assets/shot.png"}"#,
                &cwd
            )),
            Path::new("assets").join("shot.png")
        );
        assert_eq!(
            summarize_tool_call("Grep", r#"{"pattern":"AppState","path":"src"}"#, &cwd),
            "AppState in src"
        );
        assert_eq!(
            summarize_tool_call("Find_Files", r#"{"pattern":"*.rs"}"#, &cwd),
            "*.rs"
        );
        assert_eq!(summarize_tool_call("Find_Files", r#"{}"#, &cwd), ".");
        assert_eq!(
            summarize_tool_call(
                "Spawn_Subagent",
                r#"{"name":"reverser","model":"gemini-4-argon-high","task":"inspect","wait":false}"#,
                &cwd
            ),
            "@reverser · gemini-4-argon-high (async)"
        );
        assert_eq!(
            summarize_tool_call(
                "Send_Agent_Message",
                r#"{"to":"@main","message":"Found root cause in parser"}"#,
                &cwd
            ),
            "-> @main: Found root cause in parser"
        );
        assert_eq!(
            summarize_tool_call("Compact", r#"{}"#, &cwd),
            "compact context"
        );
        assert_eq!(
            summarize_tool_call(
                "Compact",
                r#"{"focus":"  preserve   SSE   compaction\nevents  "}"#,
                &cwd
            ),
            "preserve SSE compaction events"
        );
        assert_eq!(summarize_tool_call("Read_File", "{invalid", &cwd), "");
    }

    #[test]
    fn build_system_prompt_includes_windows_and_active_directories() {
        let cwd = test_cwd();

        let with_project = build_system_prompt(None, Some(&cwd), &cwd);
        assert!(with_project.contains("Windows"));
        assert!(with_project.contains("PowerShell"));
        assert!(with_project.contains("unrestricted"));
        assert!(with_project.contains("Active project directory"));
        assert!(with_project.contains(&strip_verbatim_prefix(&cwd)));
        for name in [
            "Read_File",
            "Write_File",
            "Edit_File",
            "Move_File",
            "Delete_File",
            "View_Media",
            "Grep",
            "Find_Files",
            "Powershell",
            "Background_Terminal",
            "Manage_Terminal",
            "Ask_Choice",
            "Spawn_Subagent",
            "Send_Agent_Message",
            "List_Agents",
            "Compact",
            "Schedule_Wakeup",
            "Notify_Owner_Urgent",
        ] {
            assert!(with_project.contains(name));
        }
        assert!(with_project.contains("<context_window>"));

        let without_project = build_system_prompt(None, None, &cwd);
        assert!(without_project.contains("Default working directory"));
        assert!(without_project.contains(&strip_verbatim_prefix(&cwd)));
    }

    #[test]
    fn build_system_prompt_hot_reloads_rules_and_skills() {
        let root = std::env::temp_dir().join(format!("h2k_prompt_cfg_{}", uuid::Uuid::new_v4()));
        let cfg = root.join("config");
        let rules_dir = cfg.join("rules");
        let skill_dir = cfg.join("skills").join("demo-skill");
        std::fs::create_dir_all(&rules_dir).unwrap();
        std::fs::create_dir_all(&skill_dir).unwrap();

        let rule_path = rules_dir.join("rule1.md");
        std::fs::write(
            &rule_path,
            "---\ntrigger: always_on\ndescription: Rule v1\n---\nVERSION_ONE_RULE",
        )
        .unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo-skill\ndescription: Demo skill desc\n---\nSkill body",
        )
        .unwrap();

        let prompt_v1 = build_system_prompt(Some(&cfg), None, &root);
        assert!(prompt_v1.contains("VERSION_ONE_RULE"));
        assert!(prompt_v1.contains("demo-skill"));
        assert!(prompt_v1.contains("Demo skill desc"));

        std::fs::write(
            &rule_path,
            "---\ntrigger: always_on\ndescription: Rule v2\n---\nVERSION_TWO_RULE",
        )
        .unwrap();

        let prompt_v2 = build_system_prompt(Some(&cfg), None, &root);
        assert!(!prompt_v2.contains("VERSION_ONE_RULE"));
        assert!(prompt_v2.contains("VERSION_TWO_RULE"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn execute_tool_handles_unknown_tool_and_invalid_json() {
        let cwd = test_cwd();
        let terminals = TerminalManager::new(Arc::new(|_| {}), Arc::new(|_| {}), Arc::new(|_, _, _| {}));
        let (_tx, cancel_rx) = watch::channel(false);
        let (_steer_tx, steer_rx) = watch::channel(false);
        let ctx = ToolContext {
            chat_id: "chat-test",
            tool_call_id: "",
            turn_seq: 1,
            project_id: None,
            project_path: None,
            default_cwd: &cwd,
            terminals: &terminals,
            snapshots: None,
            attachments: None,
            state: None,
            chat: None,
            cancel_rx,
            steer_rx,
        };

        let unknown = execute_tool(&ctx, "Does_Not_Exist", "{}").await;
        assert!(unknown.is_error);
        assert!(unknown.output.contains("Unknown tool: Does_Not_Exist"));

        let invalid = execute_tool(&ctx, "Read_File", "{not valid json").await;
        assert!(invalid.is_error);
        assert!(invalid.output.contains("Invalid JSON arguments"));

        let non_object = execute_tool(&ctx, "Read_File", "[1, 2, 3]").await;
        assert!(non_object.is_error);
        assert!(non_object.output.contains("must be a JSON object"));

        let empty_args = execute_tool(&ctx, "Read_File", "{}").await;
        assert!(empty_args.is_error);
    }

    #[tokio::test]
    async fn execute_schedule_wakeup_validates_args_and_works_for_read_only_subagent() {
        let cwd = test_cwd();
        let terminals =
            TerminalManager::new(Arc::new(|_| {}), Arc::new(|_| {}), Arc::new(|_, _, _| {}));
        let (_tx, cancel_rx) = watch::channel(false);
        let (_steer_tx, steer_rx) = watch::channel(false);

        let mut ro_chat = make_test_chat("sub-ro", Some("root-1"), Some("ro-worker"), false, "idle");
        ro_chat.read_only = true;
        ro_chat.can_spawn = false;
        ro_chat.allowed_tools = Some(vec!["Read_File".to_string()]);

        assert!(is_tool_permitted_for_chat(Some(&ro_chat), "Schedule_Wakeup"));

        let ctx = ToolContext {
            chat_id: "sub-ro",
            tool_call_id: "call-1",
            turn_seq: 1,
            project_id: None,
            project_path: None,
            default_cwd: &cwd,
            terminals: &terminals,
            snapshots: None,
            attachments: None,
            state: None,
            chat: Some(&ro_chat),
            cancel_rx,
            steer_rx,
        };

        let missing_delay = execute_tool(&ctx, "Schedule_Wakeup", "{}").await;
        assert!(missing_delay.is_error);
        assert!(missing_delay.output.contains("delay_secs"));

        let zero_delay = execute_tool(&ctx, "Schedule_Wakeup", r#"{"delay_secs": 0}"#).await;
        assert!(zero_delay.is_error);
        assert!(zero_delay.output.contains("1 and 86400"));

        let huge_delay = execute_tool(&ctx, "Schedule_Wakeup", r#"{"delay_secs": 90000}"#).await;
        assert!(huge_delay.is_error);
        assert!(huge_delay.output.contains("1 and 86400"));

        let bad_reason =
            execute_tool(&ctx, "Schedule_Wakeup", r#"{"delay_secs": 10, "reason": 123}"#).await;
        assert!(bad_reason.is_error);
        assert!(bad_reason.output.contains("reason"));

        let no_state =
            execute_tool(&ctx, "Schedule_Wakeup", r#"{"delay_secs": 15, "reason": "Bump lots"}"#)
                .await;
        assert!(no_state.is_error);
        assert!(no_state
            .output
            .contains("AppState unavailable for Schedule_Wakeup"));
    }

    fn make_test_chat(
        id: &str,
        parent_chat_id: Option<&str>,
        agent_name: Option<&str>,
        include_rules: bool,
        status: &str,
    ) -> ChatSummary {
        ChatSummary {
            id: id.to_string(),
            title: agent_name
                .map(|n| format!("@{n}"))
                .unwrap_or_else(|| "Main".to_string()),
            project_id: None,
            provider_id: None,
            model: "gemini-4-argon-high".to_string(),
            reasoning: ReasoningLevel::Medium,
            status: status.to_string(),
            root_chat_id: Some("root-1".to_string()),
            parent_chat_id: parent_chat_id.map(str::to_string),
            agent_name: agent_name.map(str::to_string),
            agent_role: "Inspect backend".to_string(),
            read_only: false,
            access_mode: crate::models::AccessMode::All,
            can_spawn: true,
            can_create_chat: parent_chat_id.is_none(),
            include_rules,
            rule_profile: None,
            rule_overrides: None,
            allowed_tools: None,
            denied_tools: None,
            enabled_mcp_servers: Vec::new(),
            spawned_on_root_seq: parent_chat_id.map(|_| 1),
            spawned_on_tool_call_id: None,
            is_side_chat: false,
            auto_delete_on_finish: false,
            no_tools: false,
            context_tokens: 0,
            pinned_at: None,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn context_window_formatters_render_percentages_and_high_usage_nudges() {
        let normal_tail = format_context_window_tail(84_200);
        assert_eq!(
            normal_tail,
            "<context_window>\nCurrent context window: 84,200 / 256,000 tokens (32.9%).\n</context_window>"
        );
        assert_eq!(
            format_inline_context_meter(84_200),
            "[context_window: 84,200 / 256,000 tokens (32.9%)]"
        );

        let high_tail = format_context_window_tail(210_000);
        assert!(high_tail.starts_with(
            "<context_window>\nCurrent context window: 210,000 / 256,000 tokens (82.0%)."
        ));
        assert!(high_tail.contains("Compact"));
        assert!(high_tail.ends_with("</context_window>"));

        let high_inline = format_inline_context_meter(210_000);
        assert!(high_inline.starts_with("[context_window: 210,000 / 256,000 tokens (82.0%)"));
        assert!(high_inline.contains("Compact"));
        assert!(high_inline.ends_with(']'));
    }

    #[test]
    fn build_agent_system_prompt_places_rules_before_agent_network_and_moves_active_agents_to_tail() {
        let root = std::env::temp_dir().join(format!("h2k_prompt_order_{}", uuid::Uuid::new_v4()));
        let rules_dir = root.join("config").join("rules");
        std::fs::create_dir_all(&rules_dir).unwrap();
        std::fs::write(
            rules_dir.join("always.md"),
            "---\ntrigger: always_on\ndescription: Static rule\n---\nSTATIC_RULE_BODY",
        )
        .unwrap();

        let main_chat = make_test_chat("root-1", None, None, true, "generating");
        let worker_chat = make_test_chat("sub-1", Some("root-1"), Some("worker"), false, "idle");
        let teammates = vec![main_chat.clone(), worker_chat];
        let agent_ctx = AgentPromptContext {
            self_chat: Some(&main_chat),
            parent_handle: None,
            providers: &[],
            teammates: &teammates,
            external_chats: &[],
        };

        let prompt = build_agent_system_prompt(Some(&root.join("config")), None, &root, &agent_ctx);
        let rules_pos = prompt
            .find("<always_on_rules>")
            .expect("rules section should be present");
        let network_pos = prompt
            .find("<agent_network>")
            .expect("agent_network section should be present");
        assert!(
            rules_pos < network_pos,
            "<always_on_rules> must appear before <agent_network>"
        );
        assert!(
            !prompt.contains("Active agents in this session:"),
            "mutable active agents list must not appear in static system prompt"
        );

        let tail = format_active_agents_tail(&agent_ctx).expect("tail should be Some");
        assert!(tail.starts_with("<active_agents>\nActive agents in this session:\n"));
        assert!(tail.contains("`@main`"));
        assert!(tail.contains("`@worker`"));
        assert!(tail.contains("[YOU]"));
        assert!(tail.ends_with("</active_agents>"));

        let empty_tail = format_active_agents_tail(&AgentPromptContext::default());
        assert!(empty_tail.is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn build_agent_system_prompt_respects_subagent_include_rules_flag() {
        let root = std::env::temp_dir().join(format!("h2k_prompt_rules_{}", uuid::Uuid::new_v4()));
        let rules_dir = root.join("config").join("rules");
        std::fs::create_dir_all(&rules_dir).unwrap();
        std::fs::write(
            rules_dir.join("always.md"),
            "---\ntrigger: always_on\ndescription: Rule\n---\nINCLUDED_RULE_MARKER",
        )
        .unwrap();

        let sub_without_rules =
            make_test_chat("sub-fast", Some("root-1"), Some("fast"), false, "generating");
        let prompt_without = build_agent_system_prompt(
            Some(&root.join("config")),
            None,
            &root,
            &AgentPromptContext {
                self_chat: Some(&sub_without_rules),
                parent_handle: Some("main"),
                providers: &[],
                teammates: &[],
                external_chats: &[],
            },
        );
        assert!(!prompt_without.contains("<always_on_rules>"));
        assert!(!prompt_without.contains("INCLUDED_RULE_MARKER"));
        assert!(prompt_without.contains("<agent_network>"));

        let sub_with_rules =
            make_test_chat("sub-arch", Some("root-1"), Some("arch"), true, "generating");
        let prompt_with = build_agent_system_prompt(
            Some(&root.join("config")),
            None,
            &root,
            &AgentPromptContext {
                self_chat: Some(&sub_with_rules),
                parent_handle: Some("main"),
                providers: &[],
                teammates: &[],
                external_chats: &[],
            },
        );
        assert!(prompt_with.contains("<always_on_rules>"));
        assert!(prompt_with.contains("INCLUDED_RULE_MARKER"));
        assert!(prompt_with.contains("<agent_network>"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn build_agent_system_prompt_applies_rule_profile_and_overrides() {
        let root = std::env::temp_dir().join(format!(
            "h2k_prompt_profile_{}",
            uuid::Uuid::new_v4()
        ));
        let rules_dir = root.join("config").join("rules");
        let profile_dir = rules_dir.join("profiles").join("custom");
        std::fs::create_dir_all(&profile_dir).unwrap();
        std::fs::write(
            rules_dir.join("base.md"),
            "---\ntrigger: always_on\ndescription: Base\n---\nBASE_RULE_MARKER",
        )
        .unwrap();
        std::fs::write(
            rules_dir.join("excluded.md"),
            "---\ntrigger: always_on\ndescription: Excluded\n---\nEXCLUDED_RULE_MARKER",
        )
        .unwrap();
        std::fs::write(
            profile_dir.join("profile_only.md"),
            "---\ntrigger: always_on\ndescription: Profile\n---\nPROFILE_RULE_MARKER",
        )
        .unwrap();
        let extra_txt = root.join("extra_prompt.txt");
        std::fs::write(&extra_txt, "EXTRA_TXT_PROMPT_MARKER").unwrap();

        let mut chat = make_test_chat("chat-prof", None, None, true, "generating");
        chat.rule_profile = Some("custom".to_string());
        chat.rule_overrides = Some(crate::models::RuleOverrides {
            add: vec![extra_txt.to_string_lossy().to_string()],
            exclude: vec!["excluded.md".to_string()],
        });

        let prompt = build_agent_system_prompt(
            Some(&root.join("config")),
            None,
            &root,
            &AgentPromptContext {
                self_chat: Some(&chat),
                parent_handle: None,
                providers: &[],
                teammates: &[],
                external_chats: &[],
            },
        );

        assert!(prompt.contains("BASE_RULE_MARKER"));
        assert!(prompt.contains("PROFILE_RULE_MARKER"));
        assert!(prompt.contains("EXTRA_TXT_PROMPT_MARKER"));
        assert!(!prompt.contains("EXCLUDED_RULE_MARKER"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn merge_live_provider_models_prunes_dead_and_filters_tiered_noise() {
        let selected = vec![
            "dead-model".to_string(),
            "model-b".to_string(),
            "model-a".to_string(),
        ];

        // Fallback to selected_models when live list is unavailable or empty.
        assert_eq!(merge_live_provider_models(&selected, None), selected);
        assert_eq!(merge_live_provider_models(&selected, Some(&[])), selected);

        // Small live list (<= 25): keeps valid selected first, appends remaining live (including -tiered-).
        let small_live = vec![
            "model-a".to_string(),
            "model-c-tiered-1".to_string(),
            "model-b".to_string(),
        ];
        assert_eq!(
            merge_live_provider_models(&selected, Some(&small_live)),
            vec!["model-b", "model-a", "model-c-tiered-1"]
        );

        // Large live list (> 25): drops -tiered- noise and caps at 40 models.
        let mut large_live: Vec<String> = vec!["model-b".to_string(), "model-a".to_string()];
        for i in 0..50 {
            large_live.push(format!("live-{i:02}"));
            large_live.push(format!("live-{i:02}-tiered-high"));
        }
        let merged = merge_live_provider_models(&selected, Some(&large_live));
        assert_eq!(merged.len(), 40);
        assert_eq!(merged[0], "model-b");
        assert_eq!(merged[1], "model-a");
        assert!(!merged.iter().any(|m| m == "dead-model"));
        assert!(!merged.iter().any(|m| m.contains("-tiered-")));
    }

    #[tokio::test]
    async fn schedule_wakeup_validates_list_cancel_and_cancel_all_actions() {
        let terminals =
            TerminalManager::new(Arc::new(|_| {}), Arc::new(|_| {}), Arc::new(|_, _, _| {}));
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (_steer_tx, steer_rx) = watch::channel(false);
        let cwd = std::env::temp_dir();
        let ctx = ToolContext {
            chat_id: "chat-wakeup-actions",
            tool_call_id: "call-wakeup-actions",
            turn_seq: 1,
            project_id: None,
            project_path: None,
            default_cwd: &cwd,
            terminals: &terminals,
            snapshots: None,
            attachments: None,
            state: None,
            chat: None,
            cancel_rx,
            steer_rx,
        };

        let missing_timer_id =
            execute_tool(&ctx, "Schedule_Wakeup", r#"{"action": "cancel"}"#).await;
        assert!(missing_timer_id.is_error);
        assert!(missing_timer_id.output.contains("timer_id"));

        let bad_action =
            execute_tool(&ctx, "Schedule_Wakeup", r#"{"action": "bogus"}"#).await;
        assert!(bad_action.is_error);
        assert!(bad_action.output.contains("Unsupported Schedule_Wakeup action"));

        let list_no_state =
            execute_tool(&ctx, "Schedule_Wakeup", r#"{"action": "list"}"#).await;
        assert!(list_no_state.is_error);
        assert!(list_no_state.output.contains("AppState unavailable"));

        let cancel_all_no_state =
            execute_tool(&ctx, "Schedule_Wakeup", r#"{"action": "cancel_all"}"#).await;
        assert!(cancel_all_no_state.is_error);
        assert!(cancel_all_no_state.output.contains("AppState unavailable"));
    }

    #[test]
    fn tool_pattern_matches_supports_wildcards_and_mcp_shortcuts() {
        assert!(tool_pattern_matches("Read_File", "read_file"));
        assert!(tool_pattern_matches("*_File", "Read_File"));
        assert!(tool_pattern_matches("*_File", "Delete_File"));
        assert!(!tool_pattern_matches("*_File", "Powershell"));
        assert!(tool_pattern_matches("Read_?ile", "Read_File"));
        assert!(!tool_pattern_matches("Read_?ile", "Read_Files"));

        assert!(tool_pattern_matches(
            "mcp__roblox_studio__*",
            "mcp__roblox_studio__execute_luau"
        ));
        assert!(!tool_pattern_matches(
            "mcp__roblox_studio__*",
            "mcp__github__list_issues"
        ));
        assert!(tool_pattern_matches(
            "mcp:*",
            "mcp__roblox_studio__execute_luau"
        ));
        assert!(!tool_pattern_matches("mcp:*", "Read_File"));
        assert!(tool_pattern_matches(
            "mcp:roblox_studio",
            "mcp__roblox_studio__inspect_instance"
        ));
        assert!(tool_pattern_matches(
            "mcp:roblox_studio:execute_*",
            "mcp__roblox_studio__execute_luau"
        ));
        assert!(!tool_pattern_matches(
            "mcp:roblox_studio:execute_*",
            "mcp__roblox_studio__inspect_instance"
        ));
        assert!(tool_pattern_matches(
            "mcp:*:delete_*",
            "mcp__roblox_studio__delete_part"
        ));
    }

    #[test]
    fn denied_tools_overrides_allowed_tools_and_supports_single_tool_exclusions() {
        // 1. Allow full Roblox Studio MCP via wildcard, deny one specific tool.
        let mut rbx_worker =
            make_test_chat("sub-rbx", Some("root-1"), Some("rbx"), false, "idle");
        rbx_worker.enabled_mcp_servers = vec!["roblox_studio".to_string()];
        rbx_worker.allowed_tools = Some(vec![
            "Read_File".to_string(),
            "mcp__roblox_studio__*".to_string(),
        ]);
        rbx_worker.denied_tools = Some(vec!["mcp__roblox_studio__execute_luau".to_string()]);

        assert!(is_tool_permitted_for_chat(Some(&rbx_worker), "Read_File"));
        assert!(is_tool_permitted_for_chat(
            Some(&rbx_worker),
            "mcp__roblox_studio__inspect_instance"
        ));
        assert!(!is_tool_permitted_for_chat(
            Some(&rbx_worker),
            "mcp__roblox_studio__execute_luau"
        ));
        assert!(!is_tool_permitted_for_chat(
            Some(&rbx_worker),
            "mcp__github__list_issues"
        ));
        assert!(!is_tool_permitted_for_chat(Some(&rbx_worker), "Powershell"));

        // 2. No allowed_tools (everything allowed), deny one built-in and one wildcard family.
        let mut blacklist_only =
            make_test_chat("sub-bl", Some("root-1"), Some("bl"), false, "idle");
        blacklist_only.enabled_mcp_servers = vec!["roblox_studio".to_string()];
        blacklist_only.denied_tools = Some(vec![
            "Delete_File".to_string(),
            "mcp:roblox_studio:execute_*".to_string(),
            "Send_Agent_Message".to_string(),
        ]);
        assert!(is_tool_permitted_for_chat(Some(&blacklist_only), "Read_File"));
        assert!(is_tool_permitted_for_chat(Some(&blacklist_only), "Write_File"));
        assert!(!is_tool_permitted_for_chat(
            Some(&blacklist_only),
            "Delete_File"
        ));
        assert!(is_tool_permitted_for_chat(
            Some(&blacklist_only),
            "mcp__roblox_studio__inspect_instance"
        ));
        assert!(!is_tool_permitted_for_chat(
            Some(&blacklist_only),
            "mcp__roblox_studio__execute_luau"
        ));
        // denied_tools even takes precedence over built-in communication tools when explicitly listed.
        assert!(!is_tool_permitted_for_chat(
            Some(&blacklist_only),
            "Send_Agent_Message"
        ));
        assert!(is_tool_permitted_for_chat(
            Some(&blacklist_only),
            "List_Agents"
        ));
    }

    #[test]
    fn system_prompt_includes_subagent_templates_only_when_can_spawn() {
        let base = std::env::temp_dir().join(format!(
            "h2k_prompt_tpl_{}",
            uuid::Uuid::new_v4()
        ));
        let cfg = base.join("config");
        std::fs::create_dir_all(cfg.join("subagents")).unwrap();
        std::fs::write(
            cfg.join("subagents").join("scout.md"),
            "---\nname: scout\ndescription: Fast scout\nread_only: true\ndenied_tools: [Powershell]\n---\nInspect fast.\n",
        )
        .unwrap();

        let spawner = make_test_chat("root-1", None, None, false, "idle");
        let spawner_prompt = build_agent_system_prompt(
            Some(&cfg),
            None,
            &base,
            &AgentPromptContext {
                self_chat: Some(&spawner),
                ..Default::default()
            },
        );
        assert!(spawner_prompt.contains("Subagent templates"));
        assert!(spawner_prompt.contains("`scout`"));
        assert!(spawner_prompt.contains("denied_tools=[Powershell]"));

        let mut leaf = make_test_chat("sub-1", Some("root-1"), Some("leaf"), false, "idle");
        leaf.can_spawn = false;
        let leaf_prompt = build_agent_system_prompt(
            Some(&cfg),
            None,
            &base,
            &AgentPromptContext {
                self_chat: Some(&leaf),
                ..Default::default()
            },
        );
        assert!(!leaf_prompt.contains("Subagent templates"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn read_only_access_mode_permits_only_safe_tools_and_blocks_writes_comm_mcp() {
        let mut chat = make_test_chat("root-ro", None, None, true, "idle");
        chat.access_mode = crate::models::AccessMode::ReadOnly;
        chat.enabled_mcp_servers = vec!["srv".to_string()];

        let permitted = [
            "Read_File",
            "View_Media",
            "Grep",
            "Find_Files",
            "Powershell",
            "Background_Terminal",
            "Manage_Terminal",
            "Ask_Choice",
            "List_Agents",
            "Read_Agent_Chat",
            "Compact",
            "Notify_Owner_Urgent",
        ];
        let blocked = [
            "Write_File",
            "Edit_File",
            "Move_File",
            "Delete_File",
            "Spawn_Subagent",
            "Send_Agent_Message",
            "Stop_Subagent",
            "Delete_Subagent",
            "Schedule_Wakeup",
            "Delete_Terminal",
            "Manage_Tasks",
            "Create_Chat",
            "Manage_Mcp",
            "mcp__srv__tool",
        ];

        assert_eq!(permitted.len() + blocked.len() - 1, 25);

        for tool in permitted {
            assert!(
                is_tool_permitted_for_chat(Some(&chat), tool),
                "expected '{tool}' to be permitted in Read Only access mode"
            );
        }
        for tool in blocked {
            assert!(
                !is_tool_permitted_for_chat(Some(&chat), tool),
                "expected '{tool}' to be blocked in Read Only access mode"
            );
        }

        // Legacy View_Image alias is also permitted.
        assert!(is_tool_permitted_for_chat(Some(&chat), "View_Image"));

        // Filtered OpenAI definitions match the exact permitted set.
        let defs = openai_tool_definitions_for_chat(Some(&chat));
        let names: Vec<&str> = defs
            .iter()
            .filter_map(|d| d["function"]["name"].as_str())
            .collect();
        assert_eq!(names, permitted);

        // Subagent with ReadOnly access_mode cannot call Ask_Choice.
        let mut sub_ro = make_test_chat("sub-ro", Some("root-ro"), Some("sub"), false, "idle");
        sub_ro.access_mode = crate::models::AccessMode::ReadOnly;
        assert!(!is_tool_permitted_for_chat(Some(&sub_ro), "Ask_Choice"));
        assert!(is_tool_permitted_for_chat(Some(&sub_ro), "Powershell"));

        // Subagent with both chat.read_only=true and ReadOnly access_mode cannot run terminals.
        sub_ro.read_only = true;
        assert!(!is_tool_permitted_for_chat(Some(&sub_ro), "Powershell"));
        assert!(!is_tool_permitted_for_chat(
            Some(&sub_ro),
            "Background_Terminal"
        ));
        assert!(!is_tool_permitted_for_chat(
            Some(&sub_ro),
            "Manage_Terminal"
        ));
        assert!(is_tool_permitted_for_chat(Some(&sub_ro), "Read_File"));
    }

    #[test]
    fn read_only_access_mode_prompt_includes_access_mode_notice_and_hides_subagent_templates() {
        let base = std::env::temp_dir().join(format!(
            "h2k_prompt_ro_mode_{}",
            uuid::Uuid::new_v4()
        ));
        let cfg = base.join("config");
        std::fs::create_dir_all(cfg.join("subagents")).unwrap();
        std::fs::write(
            cfg.join("subagents").join("scout.md"),
            "---\nname: scout\ndescription: Fast scout\n---\nInspect fast.\n",
        )
        .unwrap();

        let mut ro_chat = make_test_chat("root-ro", None, None, false, "idle");
        ro_chat.access_mode = crate::models::AccessMode::ReadOnly;
        ro_chat.can_spawn = true;

        let prompt = build_agent_system_prompt(
            Some(&cfg),
            None,
            &base,
            &AgentPromptContext {
                self_chat: Some(&ro_chat),
                ..Default::default()
            },
        );

        assert!(prompt.contains("<access_mode>"));
        assert!(prompt.contains("Current access mode: READ ONLY."));
        assert!(prompt.contains("</access_mode>"));
        assert!(!prompt.contains("Subagent templates"));
        assert!(!prompt.contains("`scout`"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn execute_tool_blocks_write_and_comm_in_read_only_access_mode() {
        let cwd = test_cwd();
        let terminals =
            TerminalManager::new(Arc::new(|_| {}), Arc::new(|_| {}), Arc::new(|_, _, _| {}));
        let (_tx, cancel_rx) = watch::channel(false);
        let (_steer_tx, steer_rx) = watch::channel(false);

        let mut ro_chat = make_test_chat("root-ro", None, None, false, "idle");
        ro_chat.access_mode = crate::models::AccessMode::ReadOnly;
        ro_chat.enabled_mcp_servers = vec!["srv".to_string()];

        let ctx = ToolContext {
            chat_id: &ro_chat.id,
            tool_call_id: "call-1",
            turn_seq: 1,
            project_id: None,
            project_path: None,
            default_cwd: &cwd,
            terminals: &terminals,
            snapshots: None,
            attachments: None,
            state: None,
            chat: Some(&ro_chat),
            cancel_rx,
            steer_rx,
        };

        for (tool, args) in [
            ("Write_File", r#"{"path":"blocked.txt","content":"nope"}"#),
            ("Edit_File", r#"{"path":"blocked.txt","target":"a","replacement":"b"}"#),
            ("Delete_File", r#"{"path":"blocked.txt"}"#),
            ("Send_Agent_Message", r#"{"to":"main","message":"hi"}"#),
            ("Spawn_Subagent", r#"{"task":"do stuff"}"#),
            ("Schedule_Wakeup", r#"{"delay_secs":10}"#),
            ("Manage_Tasks", r#"{"action":"list"}"#),
            ("Manage_Mcp", r#"{"action":"list"}"#),
            ("mcp__srv__tool", r#"{}"#),
        ] {
            let outcome = execute_tool(&ctx, tool, args).await;
            assert!(outcome.is_error, "expected error for {tool}");
            assert_eq!(
                outcome.output,
                format!("Tool '{tool}' is disabled in Read Only access mode."),
                "unexpected message for {tool}"
            );
        }
    }

    #[tokio::test]
    async fn execute_tool_requires_approval_state_for_terminal_in_read_only_mode_but_allows_read_list()
    {
        let cwd = test_cwd();
        let terminals =
            TerminalManager::new(Arc::new(|_| {}), Arc::new(|_| {}), Arc::new(|_, _, _| {}));
        let (_tx, cancel_rx) = watch::channel(false);
        let (_steer_tx, steer_rx) = watch::channel(false);

        let mut ro_chat = make_test_chat("root-ro", None, None, false, "idle");
        ro_chat.access_mode = crate::models::AccessMode::ReadOnly;

        let ctx = ToolContext {
            chat_id: &ro_chat.id,
            tool_call_id: "call-term-1",
            turn_seq: 1,
            project_id: None,
            project_path: None,
            default_cwd: &cwd,
            terminals: &terminals,
            snapshots: None,
            attachments: None,
            state: None,
            chat: Some(&ro_chat),
            cancel_rx,
            steer_rx,
        };

        // Powershell, Background_Terminal, Manage_Terminal(stdin/kill) require approval state when state is None.
        for (tool, args) in [
            ("Powershell", r#"{"command":"echo hi"}"#),
            ("Background_Terminal", r#"{"command":"echo bg"}"#),
            (
                "Manage_Terminal",
                r#"{"action":"stdin","terminal_id":"term-1","input":"y\n"}"#,
            ),
            (
                "Manage_Terminal",
                r#"{"action":"kill","terminal_id":"term-1"}"#,
            ),
        ] {
            let outcome = execute_tool(&ctx, tool, args).await;
            assert!(outcome.is_error, "expected approval error for {tool}");
            assert_eq!(
                outcome.output,
                "Terminal approval state is unavailable in Read Only mode.",
                "unexpected output for {tool} with {args}"
            );
        }

        // Manage_Terminal(list) bypasses approval and executes directly.
        let list_outcome = execute_tool(&ctx, "Manage_Terminal", r#"{"action":"list"}"#).await;
        assert!(
            !list_outcome.is_error,
            "Manage_Terminal(list) should succeed without approval: {}",
            list_outcome.output
        );

        // Manage_Terminal(read) bypasses approval (reaches terminal manager lookup directly).
        let read_outcome = execute_tool(
            &ctx,
            "Manage_Terminal",
            r#"{"action":"read","terminal_id":"missing-term"}"#,
        )
        .await;
        assert!(read_outcome.is_error);
        assert!(
            !read_outcome.output.contains("approval"),
            "Manage_Terminal(read) must not trigger approval gate: {}",
            read_outcome.output
        );
    }

    #[test]
    fn no_tools_disables_all_tools_and_uses_compact_system_prompt() {
        let mut no_tools_chat = make_test_chat("sub-no-tools", Some("root"), Some("fast"), true, "idle");
        no_tools_chat.no_tools = true;
        no_tools_chat.can_spawn = false;
        no_tools_chat.can_create_chat = false;
        no_tools_chat.include_rules = false;
        no_tools_chat.agent_role = "Analyze logs and return root cause.".to_string();

        for tool in [
            "Read_File",
            "Write_File",
            "Powershell",
            "Send_Agent_Message",
            "List_Agents",
            "Read_Agent_Chat",
            "Schedule_Wakeup",
            "Compact",
            "Spawn_Subagent",
            "Manage_Mcp",
            "mcp__demo__ping",
        ] {
            assert!(
                !is_tool_permitted_for_chat(Some(&no_tools_chat), tool),
                "expected no_tools chat to deny '{tool}'"
            );
        }

        let defs = openai_tool_definitions_for_chat_with_mcp(Some(&no_tools_chat), None);
        assert!(defs.is_empty(), "expected empty tool schema for no_tools chat");

        let root_chat = make_test_chat("root", None, None, false, "idle");
        let teammates = vec![root_chat.clone(), no_tools_chat.clone()];
        let agent_ctx = AgentPromptContext {
            self_chat: Some(&no_tools_chat),
            parent_handle: Some("main"),
            teammates: &teammates,
            external_chats: &[],
            providers: &[],
        };

        let cwd = test_cwd();
        let prompt = build_agent_system_prompt(None, Some(&cwd), &cwd, &agent_ctx);
        assert!(prompt.contains("fast single-turn analysis worker running without tools"));
        assert!(prompt.contains("Assigned role / instructions:\nAnalyze logs and return root cause."));
        assert!(
            !prompt.contains("Tool guidance:"),
            "no_tools prompt must not include Tool guidance"
        );
        assert!(
            !prompt.contains("<agent_network>"),
            "no_tools prompt must not include <agent_network>"
        );
        assert!(
            format_active_agents_tail(&agent_ctx).is_none(),
            "no_tools chat must skip <active_agents> tail"
        );
    }

    #[tokio::test]
    async fn execute_tool_validates_notify_owner_urgent_arguments() {
        let cwd = test_cwd();
        let terminals =
            TerminalManager::new(Arc::new(|_| {}), Arc::new(|_| {}), Arc::new(|_, _, _| {}));
        let (_tx, cancel_rx) = watch::channel(false);
        let (_steer_tx, steer_rx) = watch::channel(false);

        let chat = make_test_chat("root-urgent", None, None, false, "idle");
        let ctx = ToolContext {
            chat_id: &chat.id,
            tool_call_id: "call-urgent-1",
            turn_seq: 1,
            project_id: None,
            project_path: None,
            default_cwd: &cwd,
            terminals: &terminals,
            snapshots: None,
            attachments: None,
            state: None,
            chat: Some(&chat),
            cancel_rx,
            steer_rx,
        };

        assert!(is_tool_permitted_for_chat(Some(&chat), "Notify_Owner_Urgent"));

        let mut ro_chat = chat.clone();
        ro_chat.access_mode = crate::models::AccessMode::ReadOnly;
        assert!(is_tool_permitted_for_chat(Some(&ro_chat), "Notify_Owner_Urgent"));

        let missing_state = execute_tool(
            &ctx,
            "Notify_Owner_Urgent",
            r#"{"reason":"Need manual confirmation","duration_minutes":5}"#,
        )
        .await;
        assert!(missing_state.is_error);
        assert!(missing_state.output.contains("unavailable"));

        let empty_reason = execute_tool(
            &ctx,
            "Notify_Owner_Urgent",
            r#"{"reason":"   ","duration_minutes":5}"#,
        )
        .await;
        assert!(empty_reason.is_error);
        assert!(empty_reason.output.contains("reason"));

        let bad_duration = execute_tool(
            &ctx,
            "Notify_Owner_Urgent",
            r#"{"reason":"Need approval","duration_minutes":0}"#,
        )
        .await;
        assert!(bad_duration.is_error);
        assert!(bad_duration.output.contains("duration_minutes"));

        let over_max = execute_tool(
            &ctx,
            "Notify_Owner_Urgent",
            r#"{"reason":"Need approval","duration_minutes":61}"#,
        )
        .await;
        assert!(over_max.is_error);
        assert!(over_max.output.contains("duration_minutes"));
    }

    #[test]
    fn available_models_tail_keeps_system_prompt_cache_stable() {
        let root = std::env::temp_dir().join(format!(
            "h2k_models_tail_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let main_chat = make_test_chat("root-1", None, None, true, "generating");
        let provider_v1 = vec![ProviderDto {
            id: "prov-1".to_string(),
            name: "Gemini".to_string(),
            base_url: "http://127.0.0.1:8484/v1".to_string(),
            api_key_masked: String::new(),
            has_api_key: false,
            selected_models: vec!["model-a".to_string()],
            created_at: "2026-01-01T00:00:00Z".to_string(),
        }];
        let provider_v2 = vec![ProviderDto {
            id: "prov-1".to_string(),
            name: "Gemini".to_string(),
            base_url: "http://127.0.0.1:8484/v1".to_string(),
            api_key_masked: String::new(),
            has_api_key: false,
            selected_models: vec!["model-a".to_string(), "model-b-live".to_string()],
            created_at: "2026-01-01T00:00:00Z".to_string(),
        }];

        let ctx_v1 = AgentPromptContext {
            self_chat: Some(&main_chat),
            parent_handle: None,
            providers: &provider_v1,
            teammates: &[],
            external_chats: &[],
        };
        let ctx_v2 = AgentPromptContext {
            self_chat: Some(&main_chat),
            parent_handle: None,
            providers: &provider_v2,
            teammates: &[],
            external_chats: &[],
        };

        let sys_v1 = build_agent_system_prompt(None, None, &root, &ctx_v1);
        let sys_v2 = build_agent_system_prompt(None, None, &root, &ctx_v2);
        assert_eq!(
            sys_v1, sys_v2,
            "system prompt must stay byte-identical when provider models change"
        );
        assert!(
            !sys_v1.contains("model-a") && !sys_v2.contains("model-b-live"),
            "mutable model list must not be embedded in static system prompt"
        );

        let tail_v2 = format_available_models_tail(&ctx_v2).expect("models tail present");
        assert!(tail_v2.starts_with("<available_models>"));
        assert!(tail_v2.contains("model-a, model-b-live"));
        assert!(tail_v2.ends_with("</available_models>"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
