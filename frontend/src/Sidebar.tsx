// Sidebar: launcher tabs. Click opens (or focuses) the matching panel.

import type { PanelKind } from './panels/types';

interface SidebarProps {
  onSpawn: (kind: PanelKind) => void;
}

const TABS: { kind: PanelKind; label: string; hotkey: string }[] = [
  { kind: 'agents', label: 'Agents', hotkey: '1' },
  { kind: 'main-chat', label: 'Main Chat', hotkey: '2' },
  { kind: 'providers', label: 'Providers', hotkey: '3' },
  { kind: 'projects', label: 'Projects', hotkey: '4' },
  { kind: 'plugins', label: 'Plugins', hotkey: '5' },
  { kind: 'graph', label: 'Graph', hotkey: '6' },
  { kind: 'logs', label: 'Logs', hotkey: '7' },
];

export function Sidebar({ onSpawn }: SidebarProps) {
  return (
    <div className="sidebar">
      <div className="sidebar-brand">H2000</div>
      {TABS.map((tab) => (
        <button key={tab.kind} className="sidebar-tab" onClick={() => onSpawn(tab.kind)} title={`Ctrl+${tab.hotkey}`}>
          <span className="sidebar-label">{tab.label}</span>
          <span className="sidebar-hotkey">{tab.hotkey}</span>
        </button>
      ))}
    </div>
  );
}
