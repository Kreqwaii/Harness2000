// Root layout: sidebar + floating-panel desktop.

import { useCallback, useEffect } from 'react';
import { Sidebar } from './Sidebar';
import { Desktop } from './panels/Desktop';
import { StatusBar } from './StatusBar';
import { eventSocket } from './eventSocket';
import { spawnPanel } from './spawnBus';
import type { PanelKind } from './panels/types';

export function App() {
  useEffect(() => {
    eventSocket.connect();
    return () => eventSocket.close();
  }, []);

  const onSidebarSpawn = useCallback((kind: PanelKind, agentId?: string) => {
    spawnPanel(kind, agentId);
  }, []);

  return (
    <div className="app-root">
      <Sidebar onSpawn={onSidebarSpawn} />
      <div className="app-main">
        <Desktop />
        <StatusBar />
      </div>
    </div>
  );
}
