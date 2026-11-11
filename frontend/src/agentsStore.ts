// Global agents store: single source of truth shared by all panels.
// Listens to WS events to stay live.

import { useSyncExternalStore } from 'react';
import * as api from './api';
import { eventSocket } from './eventSocket';
import type { Agent } from './types';

const STATUS_DEBOUNCE_MS = 0;

interface AgentsState {
  agents: Agent[];
  statuses: Record<string, string>;
  loaded: boolean;
}

let state: AgentsState = { agents: [], statuses: {}, loaded: false };
const subscribers = new Set<() => void>();
let initialLoadStarted = false;

function emit(): void {
  subscribers.forEach((notify) => notify());
}

function setState(patch: Partial<AgentsState>): void {
  state = { ...state, ...patch };
  emit();
}

export async function refreshAgents(): Promise<void> {
  const agents = await api.listAgents();
  const statuses: Record<string, string> = {};
  agents.forEach((agent) => {
    statuses[agent.id] = agent.status;
  });
  setState({ agents, statuses, loaded: true });
}

// Coalesce rapid status updates into a single refresh.
let refreshScheduled = false;
function scheduleRefresh(): void {
  if (refreshScheduled) {
    return;
  }
  refreshScheduled = true;
  setTimeout(() => {
    refreshScheduled = false;
    refreshAgents().catch(() => {});
  }, STATUS_DEBOUNCE_MS);
}

// One subscription for the whole app: subscribing per React mount leaked a
// listener on every re-subscribe and refreshed the list N times per event.
const AGENT_EVENT_TYPES = new Set(['agent_created', 'agent_deleted', 'agent_status', 'agent_renamed']);
eventSocket.subscribe((event) => {
  if (AGENT_EVENT_TYPES.has(event.type)) {
    scheduleRefresh();
  }
});

export function subscribeAgents(notify: () => void): () => void {
  subscribers.add(notify);
  if (!state.loaded && !initialLoadStarted) {
    initialLoadStarted = true;
    refreshAgents().catch(() => setState({ loaded: true }));
  }
  return () => subscribers.delete(notify);
}

export function updateAgentInStore(id: string, patch: Partial<Agent>): void {
  setState({ agents: state.agents.map((agent) => (agent.id === id ? { ...agent, ...patch } : agent)) });
}

export function useAgents(): AgentsState {
  return useSyncExternalStore(subscribeAgents, () => state);
}
