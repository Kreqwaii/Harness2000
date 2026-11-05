// Sidebar: launcher tabs. Click opens (or focuses) the matching panel.
// "New Chat" creates a fresh agent (auto-named by the LLM after the first message).

import { MessageSquarePlus } from 'lucide-react';
import * as api from './api';
import type { PanelKind } from './panels/types';

interface SidebarProps {
  onSpawn: (kind: PanelKind, agentId?: string) => void;
}

const TABS: { kind: PanelKind; label: string; hotkey: string }[] = [
  { kind: 'agents', label: 'Agents', hotkey: '1' },
  { kind: 'providers', label: 'Providers', hotkey: '3' },
  { kind: 'projects', label: 'Projects', hotkey: '4' },
  { kind: 'plugins', label: 'Plugins', hotkey: '5' },
  { kind: 'graph', label: 'Graph', hotkey: '6' },
  { kind: 'logs', label: 'Logs', hotkey: '7' },
];

const TEMP_CHAT_PREFIX = 'chat-';

export function Sidebar({ onSpawn }: SidebarProps) {
  const onNewChat = async () => {
    try {
      const providers = await api.listProviders();
      if (providers.length === 0) {
        // No provider configured — open Providers so the user adds one.
        onSpawn('providers');
        return;
      }
      const provider = providers[0];
      // Temp name (prefix "chat-") signals the backend to auto-title this chat
      // after the first exchange.
      const tempName = `${TEMP_CHAT_PREFIX}${Date.now()}`;
      const agent = await api.createAgent({
        name: tempName,
        provider_id: provider.id,
        model: provider.default_model || 'default',
      });
      onSpawn('agent-chat', agent.id);
    } catch {
      // Creation failed (backend down) — nothing to open.
    }
  };

  return (
    <div className="sidebar">
      <div className="sidebar-brand">H2000</div>
      <button className="sidebar-tab sidebar-new-chat" onClick={onNewChat} title="Start a new chat">
        <MessageSquarePlus size={13} strokeWidth={2} />
        <span className="sidebar-label">New Chat</span>
      </button>
      {TABS.map((tab) => (
        <button key={tab.kind} className="sidebar-tab" onClick={() => onSpawn(tab.kind)} title={`Ctrl+${tab.hotkey}`}>
          <span className="sidebar-label">{tab.label}</span>
          <span className="sidebar-hotkey">{tab.hotkey}</span>
        </button>
      ))}
    </div>
  );
}
