// Sidebar: launcher tabs. Click opens (or focuses) the matching panel.
// "New Chat" creates a fresh agent (auto-named by the LLM after the first message).

import { MessageSquarePlus } from 'lucide-react';
import * as api from './api';
import type { PanelKind } from './panels/types';

interface SidebarProps {
  onSpawn: (kind: PanelKind, agentId?: string) => void;
}

// Hotkeys mirror OPEN_ORDER in Desktop.tsx.
const TABS: { kind: PanelKind; label: string; hotkey: string }[] = [
  { kind: 'agents', label: 'Agents', hotkey: '1' },
  { kind: 'providers', label: 'Providers', hotkey: '2' },
  { kind: 'projects', label: 'Projects', hotkey: '3' },
  { kind: 'plugins', label: 'Plugins', hotkey: '4' },
  { kind: 'graph', label: 'Graph', hotkey: '5' },
  { kind: 'logs', label: 'Logs', hotkey: '6' },
];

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
      const models = await api.getSelectedModels(provider.id);
      // Empty name marks "needs auto-title"; the backend names the chat via LLM
      // after the first exchange. UI never shows a technical placeholder name.
      // No selected models yet is fine — the chat opens with an empty model pick.
      const agent = await api.createAgent({
        name: '',
        provider_id: provider.id,
        model: models[0] ?? '',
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
