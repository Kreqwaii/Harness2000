// Reusable floating modal window: draggable by titlebar, centered on first open.

import { useRef, useState } from 'react';
import type { ReactNode } from 'react';
import { X } from 'lucide-react';

const MODAL_WIDTH = 420;
const MODAL_HEIGHT = 480;

export function Modal({
  title,
  onClose,
  children,
}: {
  title: string;
  onClose: () => void;
  children: ReactNode;
}) {
  const dragRef = useRef<{ offsetX: number; offsetY: number } | null>(null);
  const [pos, setPos] = useState(() => ({
    x: Math.max(0, (window.innerWidth - MODAL_WIDTH) / 2),
    y: Math.max(0, (window.innerHeight - MODAL_HEIGHT) / 2),
  }));

  const onDragStart = (e: React.MouseEvent) => {
    dragRef.current = { offsetX: e.clientX - pos.x, offsetY: e.clientY - pos.y };
    e.preventDefault();
  };

  const onDragMove = (e: React.MouseEvent) => {
    if (!dragRef.current) {
      return;
    }
    setPos({
      x: Math.max(0, Math.min(window.innerWidth - 100, e.clientX - dragRef.current.offsetX)),
      y: Math.max(0, Math.min(window.innerHeight - 60, e.clientY - dragRef.current.offsetY)),
    });
  };

  const onDragEnd = () => {
    dragRef.current = null;
  };

  return (
    <div className="modal-window" style={{ left: pos.x, top: pos.y }}>
      <div className="modal-titlebar" onMouseDown={onDragStart} onMouseMove={onDragMove} onMouseUp={onDragEnd} onMouseLeave={onDragEnd}>
        <span className="panel-title">{title}</span>
        <button className="panel-btn panel-btn-close" title="Close" onClick={onClose}>
          <X size={12} strokeWidth={2.2} />
        </button>
      </div>
      <div className="modal-body">{children}</div>
    </div>
  );
}
