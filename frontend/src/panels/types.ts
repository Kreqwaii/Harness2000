// Floating panel system: drag, resize, z-order, keyboard control.
// Panels are absolutely positioned windows inside the desktop area.

import { createContext, useContext } from 'react';

export const PANEL_MIN_WIDTH = 280;
export const PANEL_MIN_HEIGHT = 180;
export const PANEL_TITLEBAR_HEIGHT = 28;
export const PANEL_RESIZE_HANDLE = 8;

export const FOCUS_STEP = 32;

export interface PanelBounds {
  x: number;
  y: number;
  width: number;
  height: number;
}

export type PanelKind =
  | 'agent-chat'
  | 'agents'
  | 'projects'
  | 'providers'
  | 'plugins'
  | 'graph'
  | 'logs';

export interface PanelState {
  id: string;
  kind: PanelKind;
  title: string;
  bounds: PanelBounds;
  z: number;
  minimized: boolean;
  agentId?: string;
}

export interface PanelActions {
  focus: (id: string) => void;
  move: (id: string, x: number, y: number) => void;
  resize: (id: string, width: number, height: number) => void;
  close: (id: string) => void;
  toggleMinimize: (id: string) => void;
  cascade: () => void;
  tile: () => void;
}

export const PanelContext = createContext<PanelActions | null>(null);

export function usePanelActions(): PanelActions {
  const actions = useContext(PanelContext);
  if (!actions) {
    throw new Error('PanelActions missing');
  }
  return actions;
}

export function agentPanelTitle(name: string): string {
  return `Chat · ${name}`;
}

// Временное имя до первого ответа LLM — в UI показываем пустой титул, не техничку.
export const TEMP_CHAT_PREFIX = 'chat-';

export function isTempChatName(name: string): boolean {
  return name.startsWith(TEMP_CHAT_PREFIX);
}

export function agentChatTitle(name: string | undefined): string {
  if (!name || isTempChatName(name)) {
    return '';
  }
  return agentPanelTitle(name);
}
