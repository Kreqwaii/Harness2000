// Registry of panel body components, keyed by PanelKind.

import type { PanelKind, PanelState } from './types';
import { AgentsPanel } from './AgentsPanel';
import { AgentChatPanel } from './AgentChatPanel';
import { ProvidersPanel } from './ProvidersPanel';
import { ProjectsPanel } from './ProjectsPanel';
import { PluginsPanel } from './PluginsPanel';
import { GraphPanel } from './GraphPanel';
import { LogsPanel } from './LogsPanel';

interface SpawnFn {
  (kind: PanelKind, agentId?: string): void;
}

export function PanelContent({ panel, onSpawn }: { panel: PanelState; onSpawn: SpawnFn }) {
  switch (panel.kind) {
    case 'agents':
      return <AgentsPanel onSpawn={onSpawn} />;
    case 'agent-chat':
      return <AgentChatPanel agentId={panel.agentId ?? ''} />;
    case 'main-chat':
    case 'graph':
      return <GraphPanel />;
    case 'providers':
      return <ProvidersPanel />;
    case 'projects':
      return <ProjectsPanel />;
    case 'plugins':
      return <PluginsPanel />;
    case 'logs':
      return <LogsPanel />;
    default:
      return null;
  }
}
