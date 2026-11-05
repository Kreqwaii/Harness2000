// Window-level event bus so the Sidebar can ask Desktop to open panels
// without coupling the two component trees.

import type { PanelKind } from './panels/types';

export const SPAWN_EVENT = 'harness:spawn';

export interface SpawnDetail {
  kind: PanelKind;
  agentId?: string;
}

export function spawnPanel(kind: PanelKind, agentId?: string): void {
  window.dispatchEvent(new CustomEvent<SpawnDetail>(SPAWN_EVENT, { detail: { kind, agentId } }));
}
