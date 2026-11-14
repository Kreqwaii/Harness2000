import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Bot,
  GitFork,
  Loader2,
  Maximize,
  MessageSquare,
  Minus,
  Plus,
  Shield,
  Sparkles,
} from 'lucide-react';
import type { AgentMessage, ChatSummary, LiveStreamState, StageName } from '../types';

export interface SubagentGraphProps {
  rootChat: ChatSummary | null;
  subagents: ChatSummary[];
  agentMessages: AgentMessage[];
  liveStreamsByChat: Record<string, LiveStreamState>;
  selectedSubagentId: string | null;
  onSelectSubagent: (subagentId: string) => void;
  onFocusMainChat: () => void;
}

interface PositionedNode {
  id: string;
  handle: string;
  isRoot: boolean;
  chat: ChatSummary;
  parentId: string | null;
  depth: number;
  x: number;
  y: number;
  cx: number;
  cy: number;
  diameter: number;
  radius: number;
}

interface AggregatedCommEdge {
  key: string;
  senderId: string;
  recipientId: string;
  count: number;
  lastPreview: string;
  isHierarchyPair: boolean;
}

const SLOT_SIZE = 104;
const ROOT_DIAMETER = 104;
const NODE_DIAMETER = 96;
const H_GAP = 72;
const V_GAP = 74;
const MIN_ZOOM = 0.45;
const MAX_ZOOM = 1.65;

function stageShortLabel(stage: StageName | null | undefined): string {
  switch (stage) {
    case 'waiting_response':
      return 'Waiting';
    case 'thinking':
      return 'Thinking';
    case 'running_tool':
      return 'Tool';
    case 'streaming':
      return 'Streaming';
    default:
      return 'Working';
  }
}

function getAgentHandle(chat: ChatSummary): string {
  if (!chat.parent_chat_id) return 'main';
  return chat.agent_name?.trim() || chat.title.replace(/^@/, '').trim() || chat.id.slice(0, 8);
}

function computeTreeLayout(
  rootChat: ChatSummary,
  subagents: ChatSummary[],
): PositionedNode[] {
  const nodesById = new Map<string, ChatSummary>();
  nodesById.set(rootChat.id, rootChat);
  for (const sub of subagents) {
    nodesById.set(sub.id, sub);
  }

  const childrenMap = new Map<string, ChatSummary[]>();
  for (const sub of subagents) {
    const pid =
      sub.parent_chat_id && nodesById.has(sub.parent_chat_id)
        ? sub.parent_chat_id
        : rootChat.id;
    const arr = childrenMap.get(pid) ?? [];
    arr.push(sub);
    childrenMap.set(pid, arr);
  }

  const subtreeWidth = new Map<string, number>();
  const visitedMeasure = new Set<string>();

  const measure = (id: string): number => {
    if (visitedMeasure.has(id)) return SLOT_SIZE;
    visitedMeasure.add(id);
    const kids = childrenMap.get(id) ?? [];
    if (kids.length === 0) {
      subtreeWidth.set(id, SLOT_SIZE);
      return SLOT_SIZE;
    }
    let sum = 0;
    for (let i = 0; i < kids.length; i += 1) {
      if (i > 0) sum += H_GAP;
      sum += measure(kids[i].id);
    }
    const width = Math.max(SLOT_SIZE, sum);
    subtreeWidth.set(id, width);
    return width;
  };

  measure(rootChat.id);

  const positioned: PositionedNode[] = [];
  const visitedPlace = new Set<string>();

  const place = (chat: ChatSummary, depth: number, leftX: number, parentId: string | null) => {
    if (visitedPlace.has(chat.id)) return;
    visitedPlace.add(chat.id);

    const span = subtreeWidth.get(chat.id) ?? SLOT_SIZE;
    const centerX = Math.round(leftX + span / 2);
    const isRoot = parentId === null;
    const diameter = isRoot ? ROOT_DIAMETER : NODE_DIAMETER;
    const radius = diameter / 2;
    const centerY = Math.round(depth * (SLOT_SIZE + V_GAP) + SLOT_SIZE / 2);

    positioned.push({
      id: chat.id,
      handle: getAgentHandle(chat),
      isRoot,
      chat,
      parentId,
      depth,
      x: Math.round(centerX - radius),
      y: Math.round(centerY - radius),
      cx: centerX,
      cy: centerY,
      diameter,
      radius,
    });

    const kids = childrenMap.get(chat.id) ?? [];
    if (kids.length === 0) return;

    const kidsTotalWidth = kids.reduce(
      (acc, k, idx) => acc + (subtreeWidth.get(k.id) ?? SLOT_SIZE) + (idx > 0 ? H_GAP : 0),
      0,
    );
    let cursorX = centerX - kidsTotalWidth / 2;
    for (const child of kids) {
      const w = subtreeWidth.get(child.id) ?? SLOT_SIZE;
      place(child, depth + 1, cursorX, chat.id);
      cursorX += w + H_GAP;
    }
  };

  place(rootChat, 0, 0, null);
  return positioned;
}

export const SubagentGraph = memo(function SubagentGraph({
  rootChat,
  subagents,
  agentMessages,
  liveStreamsByChat,
  selectedSubagentId,
  onSelectSubagent,
  onFocusMainChat,
}: SubagentGraphProps) {
  const viewportRef = useRef<HTMLDivElement | null>(null);
  const dragRef = useRef<{
    active: boolean;
    moved: boolean;
    startX: number;
    startY: number;
    originPanX: number;
    originPanY: number;
  }>({
    active: false,
    moved: false,
    startX: 0,
    startY: 0,
    originPanX: 0,
    originPanY: 0,
  });

  const [transform, setTransform] = useState<{ x: number; y: number; scale: number }>({
    x: 24,
    y: 28,
    scale: 1,
  });

  const nodes = useMemo(() => {
    if (!rootChat) return [];
    return computeTreeLayout(rootChat, subagents);
  }, [rootChat, subagents]);

  const nodeMap = useMemo(() => {
    const map = new Map<string, PositionedNode>();
    for (const n of nodes) {
      map.set(n.id, n);
    }
    return map;
  }, [nodes]);

  const bounds = useMemo(() => {
    if (nodes.length === 0) {
      return { minX: 0, minY: 0, width: SLOT_SIZE, height: SLOT_SIZE };
    }
    let minX = Infinity;
    let minY = Infinity;
    let maxX = -Infinity;
    let maxY = -Infinity;
    for (const n of nodes) {
      if (n.x < minX) minX = n.x;
      if (n.y < minY) minY = n.y;
      if (n.x + n.diameter > maxX) maxX = n.x + n.diameter;
      if (n.y + n.diameter > maxY) maxY = n.y + n.diameter;
    }
    return {
      minX,
      minY,
      width: Math.max(SLOT_SIZE, maxX - minX),
      height: Math.max(SLOT_SIZE, maxY - minY),
    };
  }, [nodes]);

  const fitGraph = useCallback(() => {
    const el = viewportRef.current;
    if (!el || nodes.length === 0) return;
    const rect = el.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return;

    const padX = 28;
    const padY = 48;
    const availW = Math.max(120, rect.width - padX * 2);
    const availH = Math.max(120, rect.height - padY * 2);
    const rawScale = Math.min(availW / bounds.width, availH / bounds.height, 1);
    const scale = Math.max(MIN_ZOOM, Math.min(MAX_ZOOM, rawScale));
    const centeredX = Math.round((rect.width - bounds.width * scale) / 2 - bounds.minX * scale);
    const centeredY = Math.round(
      Math.max(padY, (rect.height - bounds.height * scale) / 2.6) - bounds.minY * scale,
    );

    setTransform({ x: centeredX, y: centeredY, scale });
  }, [bounds, nodes.length]);

  useEffect(() => {
    fitGraph();
  }, [rootChat?.id, subagents.length, fitGraph]);

  const commEdges = useMemo<AggregatedCommEdge[]>(() => {
    const map = new Map<string, AggregatedCommEdge>();
    for (const edge of agentMessages) {
      if (!nodeMap.has(edge.sender_chat_id) || !nodeMap.has(edge.recipient_chat_id)) {
        continue;
      }
      const senderNode = nodeMap.get(edge.sender_chat_id)!;
      const recipientNode = nodeMap.get(edge.recipient_chat_id)!;
      const isHierarchyPair =
        senderNode.parentId === recipientNode.id || recipientNode.parentId === senderNode.id;

      const key = `${edge.sender_chat_id}->${edge.recipient_chat_id}`;
      const preview = edge.content.replace(/\s+/g, ' ').trim().slice(0, 90);
      const existing = map.get(key);
      if (existing) {
        existing.count += 1;
        existing.lastPreview = preview;
      } else {
        map.set(key, {
          key,
          senderId: edge.sender_chat_id,
          recipientId: edge.recipient_chat_id,
          count: 1,
          lastPreview: preview,
          isHierarchyPair,
        });
      }
    }
    return Array.from(map.values());
  }, [agentMessages, nodeMap]);

  const commEdgeKeys = useMemo(() => new Set(commEdges.map((e) => e.key)), [commEdges]);

  const spawnLines = useMemo(() => {
    const list: Array<{
      key: string;
      sx: number;
      sy: number;
      tx: number;
      ty: number;
      childBusy: boolean;
      isReadOnly: boolean;
    }> = [];

    for (const node of nodes) {
      if (!node.parentId) continue;
      const parent = nodeMap.get(node.parentId);
      if (!parent) continue;

      const dx = node.cx - parent.cx;
      const dy = node.cy - parent.cy;
      const dist = Math.hypot(dx, dy) || 1;
      const ux = dx / dist;
      const uy = dy / dist;

      const sx = parent.cx + ux * (parent.radius + 2);
      const sy = parent.cy + uy * (parent.radius + 2);
      const tx = node.cx - ux * (node.radius + 6);
      const ty = node.cy - uy * (node.radius + 6);
      const childBusy =
        Boolean(liveStreamsByChat[node.id]) || node.chat.status === 'generating';

      list.push({
        key: `spawn-${parent.id}-${node.id}`,
        sx,
        sy,
        tx,
        ty,
        childBusy,
        isReadOnly: Boolean(node.chat.read_only),
      });
    }

    return list;
  }, [nodes, nodeMap, liveStreamsByChat]);

  const peerLines = useMemo(() => {
    const result: Array<{
      edge: AggregatedCommEdge;
      from: PositionedNode;
      to: PositionedNode;
      sx: number;
      sy: number;
      tx: number;
      ty: number;
      midX: number;
      midY: number;
    }> = [];

    for (const edge of commEdges) {
      if (edge.isHierarchyPair) continue;
      const from = nodeMap.get(edge.senderId);
      const to = nodeMap.get(edge.recipientId);
      if (!from || !to) continue;

      const hasReverse = commEdgeKeys.has(`${edge.recipientId}->${edge.senderId}`);
      const dx = to.cx - from.cx;
      const dy = to.cy - from.cy;
      const dist = Math.hypot(dx, dy) || 1;
      const ux = dx / dist;
      const uy = dy / dist;
      const nx = -uy;
      const ny = ux;

      const offset = hasReverse ? 15 : 0;
      const alongFrom = Math.sqrt(Math.max(0, from.radius * from.radius - offset * offset));
      const alongTo = Math.sqrt(Math.max(0, to.radius * to.radius - offset * offset));

      const sx = from.cx + ux * (alongFrom + 2) + nx * offset;
      const sy = from.cy + uy * (alongFrom + 2) + ny * offset;
      const tx = to.cx - ux * (alongTo + 6) + nx * offset;
      const ty = to.cy - uy * (alongTo + 6) + ny * offset;

      result.push({
        edge,
        from,
        to,
        sx,
        sy,
        tx,
        ty,
        midX: (sx + tx) / 2,
        midY: (sy + ty) / 2,
      });
    }

    return result;
  }, [commEdges, commEdgeKeys, nodeMap]);

  const msgCountsByNode = useMemo(() => {
    const counts = new Map<string, number>();
    for (const m of agentMessages) {
      counts.set(m.sender_chat_id, (counts.get(m.sender_chat_id) ?? 0) + 1);
      counts.set(m.recipient_chat_id, (counts.get(m.recipient_chat_id) ?? 0) + 1);
    }
    return counts;
  }, [agentMessages]);

  const handleMouseDown = (e: React.MouseEvent<HTMLDivElement>) => {
    if (e.button !== 0) return;
    if (
      (e.target as HTMLElement).closest(
        '.graph-node-orb, .graph-controls, .graph-legend, .graph-comm-pill',
      )
    ) {
      return;
    }
    dragRef.current = {
      active: true,
      moved: false,
      startX: e.clientX,
      startY: e.clientY,
      originPanX: transform.x,
      originPanY: transform.y,
    };
  };

  useEffect(() => {
    const handleMouseMove = (e: MouseEvent) => {
      if (!dragRef.current.active) return;
      const dx = e.clientX - dragRef.current.startX;
      const dy = e.clientY - dragRef.current.startY;
      if (Math.abs(dx) > 2 || Math.abs(dy) > 2) {
        dragRef.current.moved = true;
      }
      setTransform((prev) => ({
        ...prev,
        x: dragRef.current.originPanX + dx,
        y: dragRef.current.originPanY + dy,
      }));
    };

    const handleMouseUp = () => {
      dragRef.current.active = false;
    };

    window.addEventListener('mousemove', handleMouseMove);
    window.addEventListener('mouseup', handleMouseUp);
    return () => {
      window.removeEventListener('mousemove', handleMouseMove);
      window.removeEventListener('mouseup', handleMouseUp);
    };
  }, []);

  const handleWheel = (e: React.WheelEvent<HTMLDivElement>) => {
    e.preventDefault();
    const el = viewportRef.current;
    if (!el) return;
    const rect = el.getBoundingClientRect();
    const cursorX = e.clientX - rect.left;
    const cursorY = e.clientY - rect.top;

    setTransform((prev) => {
      const factor = e.deltaY < 0 ? 1.1 : 0.91;
      const nextScale = Math.max(MIN_ZOOM, Math.min(MAX_ZOOM, prev.scale * factor));
      if (nextScale === prev.scale) return prev;
      const worldX = (cursorX - prev.x) / prev.scale;
      const worldY = (cursorY - prev.y) / prev.scale;
      return {
        scale: nextScale,
        x: cursorX - worldX * nextScale,
        y: cursorY - worldY * nextScale,
      };
    });
  };

  const adjustZoom = (delta: number) => {
    const el = viewportRef.current;
    const cx = el ? el.clientWidth / 2 : 200;
    const cy = el ? el.clientHeight / 2 : 200;
    setTransform((prev) => {
      const nextScale = Math.max(MIN_ZOOM, Math.min(MAX_ZOOM, prev.scale + delta));
      const worldX = (cx - prev.x) / prev.scale;
      const worldY = (cy - prev.y) / prev.scale;
      return {
        scale: nextScale,
        x: cx - worldX * nextScale,
        y: cy - worldY * nextScale,
      };
    });
  };

  if (!rootChat) {
    return (
      <div className="right-panel-empty">
        <GitFork size={22} />
        <span>Open or start a chat to view its subagent network.</span>
      </div>
    );
  }

  return (
    <div
      ref={viewportRef}
      className="subagent-graph-viewport"
      onMouseDown={handleMouseDown}
      onWheel={handleWheel}
    >
      <div
        className="subagent-graph-world"
        style={{
          transform: `translate3d(${transform.x}px, ${transform.y}px, 0) scale(${transform.scale})`,
        }}
      >
        <svg className="subagent-graph-svg" overflow="visible">
          <defs>
            <marker
              id="arrow-spawn"
              viewBox="0 0 10 10"
              refX="7"
              refY="5"
              markerWidth="4.2"
              markerHeight="4.2"
              orient="auto-start-reverse"
            >
              <path d="M 1 1.5 L 9 5 L 1 8.5 z" fill="#7aa2f7" />
            </marker>
            <marker
              id="arrow-spawn-ro"
              viewBox="0 0 10 10"
              refX="7"
              refY="5"
              markerWidth="4.2"
              markerHeight="4.2"
              orient="auto-start-reverse"
            >
              <path d="M 1 1.5 L 9 5 L 1 8.5 z" fill="#7dcfff" />
            </marker>
            <marker
              id="arrow-spawn-busy"
              viewBox="0 0 10 10"
              refX="7"
              refY="5"
              markerWidth="4.2"
              markerHeight="4.2"
              orient="auto-start-reverse"
            >
              <path d="M 1 1.5 L 9 5 L 1 8.5 z" fill="#e0af68" />
            </marker>
            <marker
              id="arrow-comm"
              viewBox="0 0 10 10"
              refX="7"
              refY="5"
              markerWidth="4"
              markerHeight="4"
              orient="auto-start-reverse"
            >
              <path d="M 1 1.5 L 9 5 L 1 8.5 z" fill="#bb9af7" />
            </marker>
          </defs>

          {/* Thick flat 2D straight spawn lines */}
          {spawnLines.map((line) => (
            <line
              key={line.key}
              x1={line.sx}
              y1={line.sy}
              x2={line.tx}
              y2={line.ty}
              className={`graph-edge-spawn${line.childBusy ? ' active' : ''}${
                line.isReadOnly ? ' ro' : ''
              }`}
              markerEnd={
                line.childBusy
                  ? 'url(#arrow-spawn-busy)'
                  : line.isReadOnly
                    ? 'url(#arrow-spawn-ro)'
                    : 'url(#arrow-spawn)'
              }
            />
          ))}

          {/* Thick flat 2D straight peer lines */}
          {peerLines.map((line) => (
            <line
              key={line.edge.key}
              x1={line.sx}
              y1={line.sy}
              x2={line.tx}
              y2={line.ty}
              className="graph-edge-comm"
              markerEnd="url(#arrow-comm)"
            >
              <title>{`@${line.from.handle} -> @${line.to.handle} (${line.edge.count}): ${line.edge.lastPreview}`}</title>
            </line>
          ))}
        </svg>

        {peerLines.map((line) => (
          <div
            key={`pill-${line.edge.key}`}
            className="graph-comm-pill tabular-nums"
            style={{ left: line.midX, top: line.midY }}
            title={`@${line.from.handle} -> @${line.to.handle} (${line.edge.count}): ${line.edge.lastPreview}`}
          >
            <MessageSquare size={9} />
            <span>{line.edge.count}</span>
          </div>
        ))}

        {nodes.map((node) => {
          const live = liveStreamsByChat[node.id];
          const isBusy = Boolean(live) || node.chat.status === 'generating';
          const isSelected = !node.isRoot && selectedSubagentId === node.id;
          const isReadOnly = !node.isRoot && Boolean(node.chat.read_only);
          const isNested = !node.isRoot && node.depth >= 2;
          const msgCount = msgCountsByNode.get(node.id) ?? 0;

          const orbClass = [
            'graph-node-orb',
            node.isRoot ? 'root' : '',
            isReadOnly ? 'readonly' : '',
            isNested ? 'nested' : '',
            isBusy ? 'busy' : '',
            isSelected ? 'selected' : '',
          ]
            .filter(Boolean)
            .join(' ');

          const roleSummary = node.isRoot
            ? 'Root orchestrator'
            : node.chat.agent_role?.trim() || 'Autonomous subagent';

          return (
            <button
              key={node.id}
              type="button"
              style={{
                left: node.x,
                top: node.y,
                width: node.diameter,
                height: node.diameter,
              }}
              className={orbClass}
              onClick={() => {
                if (dragRef.current.moved) return;
                if (node.isRoot) {
                  onFocusMainChat();
                } else {
                  onSelectSubagent(node.id);
                }
              }}
              title={`@${node.handle} · ${node.chat.model || 'no-model'}${
                isReadOnly ? ' · Read-only' : ''
              }\n${roleSummary}`}
            >
              <span className="graph-orb-icon">
                {isBusy ? (
                  <Loader2 size={15} className="spin" />
                ) : node.isRoot ? (
                  <Sparkles size={15} />
                ) : isReadOnly ? (
                  <Shield size={15} />
                ) : (
                  <Bot size={15} />
                )}
              </span>

              <span className="graph-orb-handle">@{node.handle}</span>

              <span className="graph-orb-meta">
                {isBusy ? (
                  <span className="graph-orb-stage">{stageShortLabel(live?.activeStage)}</span>
                ) : (
                  <>
                    <span className="graph-orb-dot" />
                    {isReadOnly && <span className="graph-orb-tag ro">RO</span>}
                    {msgCount > 0 && (
                      <span className="graph-orb-tag msgs tabular-nums">{msgCount}m</span>
                    )}
                    {!isReadOnly && msgCount === 0 && (
                      <span className="graph-orb-tag">{node.isRoot ? 'Root' : 'Idle'}</span>
                    )}
                  </>
                )}
              </span>
            </button>
          );
        })}
      </div>

      {subagents.length === 0 && (
        <div className="subagent-graph-hint">
          No subagents spawned in this chat yet. Ask the agent to delegate work via{' '}
          <code>Spawn_Subagent</code>.
        </div>
      )}

      {subagents.length > 0 && (
        <div className="graph-legend" aria-hidden="true">
          <span className="graph-legend-count tabular-nums">{nodes.length} nodes</span>
          <span className="graph-legend-sep" />
          <span className="graph-legend-item">
            <span className="graph-legend-swatch spawn" />
            Spawn
          </span>
          {peerLines.length > 0 && (
            <span className="graph-legend-item">
              <span className="graph-legend-swatch comm" />
              P2P
            </span>
          )}
        </div>
      )}

      <div className="graph-controls">
        <span className="graph-zoom-readout tabular-nums">
          {Math.round(transform.scale * 100)}%
        </span>
        <button
          type="button"
          className="graph-ctrl-btn"
          onClick={() => adjustZoom(-0.14)}
          title="Zoom out"
          aria-label="Zoom out"
        >
          <Minus size={12} />
        </button>
        <button
          type="button"
          className="graph-ctrl-btn"
          onClick={() => adjustZoom(0.14)}
          title="Zoom in"
          aria-label="Zoom in"
        >
          <Plus size={12} />
        </button>
        <button
          type="button"
          className="graph-ctrl-btn"
          onClick={fitGraph}
          title="Fit graph"
          aria-label="Fit graph"
        >
          <Maximize size={12} />
        </button>
      </div>
    </div>
  );
});
