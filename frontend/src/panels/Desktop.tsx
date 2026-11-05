// Desktop area: renders floating panels, keyboard hotkeys, z-order management.

import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { SPAWN_EVENT } from '../spawnBus';
import { PanelContext, type PanelKind, type PanelState, PANEL_MIN_HEIGHT, PANEL_MIN_WIDTH } from './types';import { PanelWindow } from './PanelWindow';
import { PanelContent } from './PanelContent';
import { useAgents } from '../agentsStore';
import { agentPanelTitle, agentChatTitle, isTempChatName } from './types';
import { eventSocket } from '../eventSocket';

const DEFAULT_PANEL_WIDTH = 560;
const DEFAULT_PANEL_HEIGHT = 420;
const CASCADE_OFFSET = 32;
const HOTKEY_INDEX_OFFSET = 1;

let nextPanelNumber = 1;

function nextPanelId(kind: PanelKind): string {
  const id = `${kind}-${nextPanelNumber}`;
  nextPanelNumber += 1;
  return id;
}

export function Desktop() {
  const { agents } = useAgents();
  const areaRef = useRef<HTMLDivElement>(null);
  const [panels, setPanels] = useState<PanelState[]>([]);
  const topZRef = useRef(10);

  const areaRect = useCallback((): DOMRect => {
    return areaRef.current?.getBoundingClientRect() ?? new DOMRect(0, 0, window.innerWidth, window.innerHeight);
  }, []);

  const spawn = useCallback(
    (kind: PanelKind, agentId?: string) => {
      const existing = panels.find((p) => p.kind === kind && p.agentId === agentId);
      if (existing) {
        topZRef.current += 1;
        setPanels((current) =>
          current.map((p) => (p.id === existing.id ? { ...p, z: topZRef.current, minimized: false } : p)),
        );
        return;
      }

      const rect = areaRect();
      const offsetIndex = panels.length % 6;
      const x = 40 + offsetIndex * CASCADE_OFFSET;
      const y = 20 + offsetIndex * CASCADE_OFFSET;
      const width = Math.min(DEFAULT_PANEL_WIDTH, Math.max(PANEL_MIN_WIDTH, rect.width - 2 * x));
      const height = Math.min(DEFAULT_PANEL_HEIGHT, Math.max(PANEL_MIN_HEIGHT, rect.height - 2 * y));

      topZRef.current += 1;
      const title =
        kind === 'agent-chat' && agentId
          ? agentChatTitle(agents.find((a) => a.id === agentId)?.name)
          : defaultTitle(kind);

      setPanels((current) => [
        ...current,
        {
          id: nextPanelId(kind),
          kind,
          title,
          bounds: { x, y, width, height },
          z: topZRef.current,
          minimized: false,
          agentId,
        },
      ]);
    },
    [agents, areaRect, panels],
  );

  const focus = useCallback((id: string) => {
    topZRef.current += 1;
    const z = topZRef.current;
    setPanels((current) => current.map((p) => (p.id === id ? { ...p, z } : p)));
  }, []);

  const move = useCallback((id: string, x: number, y: number) => {
    setPanels((current) =>
      current.map((p) => (p.id === id ? { ...p, bounds: { ...p.bounds, x, y } } : p)),
    );
  }, []);

  const resize = useCallback((id: string, width: number, height: number) => {
    setPanels((current) =>
      current.map((p) =>
        p.id === id
          ? { ...p, bounds: { ...p.bounds, width: Math.max(PANEL_MIN_WIDTH, width), height: Math.max(PANEL_MIN_HEIGHT, height) } }
          : p,
      ),
    );
  }, []);

  const close = useCallback((id: string) => {
    setPanels((current) => current.filter((p) => p.id !== id));
  }, []);

  const toggleMinimize = useCallback((id: string) => {
    setPanels((current) => current.map((p) => (p.id === id ? { ...p, minimized: !p.minimized } : p)));
  }, []);

  const tile = useCallback(() => {
    const rect = areaRect();
    const visible = panels.filter((p) => !p.minimized);
    if (visible.length === 0) {
      return;
    }
    const columns = Math.ceil(Math.sqrt(visible.length));
    const rows = Math.ceil(visible.length / columns);
    const cellWidth = rect.width / columns;
    const cellHeight = rect.height / rows;

    setPanels((current) =>
      current.map((panel) => {
        const index = visible.findIndex((v) => v.id === panel.id);
        if (index === -1) {
          return panel;
        }
        const col = index % columns;
        const row = Math.floor(index / columns);
        return {
          ...panel,
          bounds: {
            x: col * cellWidth,
            y: row * cellHeight,
            width: cellWidth,
            height: cellHeight,
          },
        };
      }),
    );
  }, [areaRect, panels]);

  const cascade = useCallback(() => {
    setPanels((current) =>
      current.map((panel, index) => ({
        ...panel,
        minimized: false,
        bounds: {
          x: 40 + index * CASCADE_OFFSET,
          y: 20 + index * CASCADE_OFFSET,
          width: DEFAULT_PANEL_WIDTH,
          height: DEFAULT_PANEL_HEIGHT,
        },
      })),
    );
  }, []);

  // Sidebar spawn requests arrive via the window event bus.
  useEffect(() => {
    const onSpawnEvent = (event: Event) => {
      const { kind, agentId } = (event as CustomEvent<{ kind: PanelKind; agentId?: string }>).detail;
      spawn(kind, agentId);
    };
    window.addEventListener(SPAWN_EVENT, onSpawnEvent);
    return () => window.removeEventListener(SPAWN_EVENT, onSpawnEvent);
  }, [spawn]);

  // Auto-titled chats: when the backend renames an agent, live-update the panel title.
  useEffect(() => {
    return eventSocket.subscribe((event) => {
      if (event.type !== 'agent_renamed') {
        return;
      }
      // Temp names (chat-...) are technical — don't surface them as titles.
      const newTitle = isTempChatName(event.name) ? '' : agentPanelTitle(event.name);
      setPanels((current) =>
        current.map((p) =>
          p.kind === 'agent-chat' && p.agentId === event.agent_id
            ? { ...p, title: newTitle }
            : p,
        ),
      );
    });
  }, []);

  // Global hotkeys: Ctrl+1..7 open panels, Ctrl+Shift+T tile, Ctrl+Shift+C cascade.
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (!event.ctrlKey) {
        return;
      }
      if (event.shiftKey && (event.code === 'KeyT' || event.code === 'KeyC')) {
        event.preventDefault();
        if (event.code === 'KeyT') {
          tile();
        } else {
          cascade();
        }
        return;
      }
      const index = Number(event.key);
      if (index >= HOTKEY_INDEX_OFFSET && index <= OPEN_ORDER.length) {
        event.preventDefault();
        const [kind, needsAgent] = OPEN_ORDER[index - HOTKEY_INDEX_OFFSET];
        if (needsAgent) {
          const agent = agents[0];
          if (agent) {
            spawn('agent-chat', agent.id);
          }
        } else {
          spawn(kind);
        }
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [agents, cascade, spawn, tile]);

  const actions = useMemo(
    () => ({ focus, move, resize, close, toggleMinimize, cascade, tile }),
    [cascade, close, focus, move, resize, tile, toggleMinimize],
  );

  return (
    <div className="desktop" ref={areaRef}>
      {panels.length === 0 && (
        <div className="desktop-hint">
          <div className="desktop-hint-title">Harness2000</div>
          <div>Ctrl+1 · Agents&nbsp;&nbsp;Ctrl+2 · Providers&nbsp;&nbsp;Ctrl+3 · Projects</div>
          <div>Ctrl+4 · Plugins&nbsp;&nbsp;Ctrl+Shift+T · Tile&nbsp;&nbsp;Ctrl+Shift+C · Cascade</div>
        </div>
      )}
      <PanelContext.Provider value={actions}>
        {panels.map((panel) => (
          <PanelWindow key={panel.id} panel={panel}>
            <PanelContent panel={panel} onSpawn={spawn} />
          </PanelWindow>
        ))}
      </PanelContext.Provider>
    </div>
  );
}

const OPEN_ORDER: [PanelKind, boolean][] = [
  ['agents', false],
  ['providers', false],
  ['projects', false],
  ['plugins', false],
  ['graph', false],
  ['logs', false],
];

function defaultTitle(kind: PanelKind): string {
  switch (kind) {
    case 'agent-chat':
      return 'Agent Chat';
    case 'agents':
      return 'Agents';
    case 'projects':
      return 'Projects';
    case 'providers':
      return 'Providers';
    case 'plugins':
      return 'Plugins';
    case 'graph':
      return 'Graph Viewer';
    case 'logs':
      return 'Logs';
  }
}
