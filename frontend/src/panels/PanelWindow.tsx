// A single floating window: titlebar with drag, edges with resize.

import { useCallback, useRef } from 'react';
import { Minus, X } from 'lucide-react';
import type { PanelState } from './types';
import { PANEL_RESIZE_HANDLE, PANEL_TITLEBAR_HEIGHT, usePanelActions } from './types';
import type { ReactNode } from 'react';

const DOUBLE_CLICK_TOGGLE_MS = 300;

export function PanelWindow({ panel, children }: { panel: PanelState; children: ReactNode }) {
  const actions = usePanelActions();
  const dragState = useRef<{ startX: number; startY: number; originX: number; originY: number } | null>(null);
  const resizeState = useRef<{ startX: number; startY: number; originW: number; originH: number } | null>(null);
  const lastTitleClick = useRef(0);

  const onTitlePointerDown = useCallback(
    (event: React.PointerEvent) => {
      if ((event.target as HTMLElement).closest('button')) {
        return;
      }
      actions.focus(panel.id);
      const now = Date.now();
      if (now - lastTitleClick.current < DOUBLE_CLICK_TOGGLE_MS) {
        actions.toggleMinimize(panel.id);
        return;
      }
      lastTitleClick.current = now;
      dragState.current = {
        startX: event.clientX,
        startY: event.clientY,
        originX: panel.bounds.x,
        originY: panel.bounds.y,
      };
      (event.target as HTMLElement).setPointerCapture(event.pointerId);
    },
    [actions, panel.bounds.x, panel.bounds.y, panel.id],
  );

  const onTitlePointerMove = useCallback(
    (event: React.PointerEvent) => {
      const drag = dragState.current;
      if (!drag) {
        return;
      }
      actions.move(panel.id, drag.originX + event.clientX - drag.startX, drag.originY + event.clientY - drag.startY);
    },
    [actions, panel.id],
  );

  const onTitlePointerUp = useCallback(() => {
    dragState.current = null;
  }, []);

  const onResizePointerDown = useCallback(
    (event: React.PointerEvent) => {
      event.stopPropagation();
      actions.focus(panel.id);
      resizeState.current = {
        startX: event.clientX,
        startY: event.clientY,
        originW: panel.bounds.width,
        originH: panel.bounds.height,
      };
      (event.target as HTMLElement).setPointerCapture(event.pointerId);
    },
    [actions, panel.bounds.height, panel.bounds.width, panel.id],
  );

  const onResizePointerMove = useCallback(
    (event: React.PointerEvent) => {
      const grip = resizeState.current;
      if (!grip) {
        return;
      }
      actions.resize(panel.id, grip.originW + event.clientX - grip.startX, grip.originH + event.clientY - grip.startY);
    },
    [actions, panel.id],
  );

  const onResizePointerUp = useCallback(() => {
    resizeState.current = null;
  }, []);

  if (panel.minimized) {
    return (
      <button
        className="panel-minimized"
        style={{ left: panel.bounds.x, top: panel.bounds.y }}
        onClick={() => actions.toggleMinimize(panel.id)}
      >
        {panel.title}
      </button>
    );
  }

  return (
    <div
      className="panel"
      style={{
        left: panel.bounds.x,
        top: panel.bounds.y,
        width: panel.bounds.width,
        height: panel.bounds.height,
        zIndex: panel.z,
      }}
      onPointerDown={() => actions.focus(panel.id)}
    >
      <div
        className="panel-titlebar"
        style={{ height: PANEL_TITLEBAR_HEIGHT }}
        onPointerDown={onTitlePointerDown}
        onPointerMove={onTitlePointerMove}
        onPointerUp={onTitlePointerUp}
      >
        <span className="panel-title">{panel.title}</span>
        <button className="panel-btn" title="Minimize" onClick={() => actions.toggleMinimize(panel.id)}>
          <Minus size={12} strokeWidth={2.2} />
        </button>
        <button className="panel-btn panel-btn-close" title="Close" onClick={() => actions.close(panel.id)}>
          <X size={12} strokeWidth={2.2} />
        </button>
      </div>
      <div className="panel-body">{children}</div>
      <div
        className="panel-resize"
        style={{ width: PANEL_RESIZE_HANDLE, height: PANEL_RESIZE_HANDLE }}
        onPointerDown={onResizePointerDown}
        onPointerMove={onResizePointerMove}
        onPointerUp={onResizePointerUp}
      />
    </div>
  );
}
