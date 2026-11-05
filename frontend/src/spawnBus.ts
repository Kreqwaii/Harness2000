// Window-level event bus so the Sidebar can ask Desktop to open panels
// without coupling the two component trees.

import type { PanelKind } from './panels/types';

export const SPAWN_EVENT = 'harness:spawn';

export function spawnPanel(kind: PanelKind): void {
  window.dispatchEvent(new CustomEvent(SPAWN_EVENT, { detail: kind }));
}
