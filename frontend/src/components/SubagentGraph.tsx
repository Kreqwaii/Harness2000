import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Bot,
  Cpu,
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
  hasChildren: boolean;
  chat: ChatSummary;
  parentId: string | null;
  depth: number;
  x: number;
  y: number;
}

interface AggregatedCommEdge {
  key: string;
  senderId: string;
  recipientId: string;
  count: number;
  lastPreview: string;
  isHierarchyPair: boolean;
}

const NODE_WIDTH = 228;
const NODE_HEIGHT = 96;
const H_GAP = 42;
const V_GAP = 76;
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
    if (visitedMeasure.has(id)) return NODE_WIDTH;
    visitedMeasure.add(id);
    const kids = childrenMap.get(id) ?? [];
    if (kids.length === 0) {
      subtreeWidth.set(id, NODE_WIDTH);
      return NODE_WIDTH;
    }
    let sum = 0;
    for (let i = 0; i < kids.length; i += 1) {
      if (i > 0) sum += H_GAP;
      sum += measure(kids[i].id);
    }
    const width = Math.max(NODE_WIDTH, sum);
    subtreeWidth.set(id, width);
    return width;
  };

  measure(rootChat.id);

  const positioned: PositionedNode[] = [];
  const visitedPlace = new Set<string>();

  const place = (chat: ChatSummary, depth: number, leftX: number, parentId: string | null) => {
    if (visitedPlace.has(chat.id)) return;
    visitedPlace.add(chat.id);

    const span = subtreeWidth.get(chat.id) ?? NODE_WIDTH;
    const centerX = leftX + span / 2;
    const topY = depth * (NODE_HEIGHT + V_GAP);
    const kids = childrenMap.get(chat.id) ?? [];

    positioned.push({
      id: chat.id,
      handle: getAgentHandle(chat),
      isRoot: parentId === null,
      hasChildren: kids.length > 0,
      chat,
      parentId,
      depth,
      x: Math.round(centerX - NODE_WIDTH / 2),
      y: Math.round(topY),
    });

    if (kids.length === 0) return;

    const kidsTotalWidth = kids.reduce(
      (acc, k, idx) => acc + (subtreeWidth.get(k.id) ?? NODE_WIDTH) + (idx > 0 ? H_GAP : 0),
      0,
    );
    let cursorX = centerX - kidsTotalWidth / 2;
    for (const child of kids) {
      const w = subtreeWidth.get(child.id) ?? NODE_WIDTH;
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
      return { minX: 0, minY: 0, width: NODE_WIDTH, height: NODE_HEIGHT };
    }
    let minX = Infinity;
    let minY = Infinity;
    let maxX = -Infinity;
    let maxY = -Infinity;
    for (const n of nodes) {
      if (n.x < minX) minX = n.x;
      if (n.y < minY) minY = n.y;
      if (n.x + NODE_WIDTH > maxX) maxX = n.x + NODE_WIDTH;
      if (n.y + NODE_HEIGHT > maxY) maxY = n.y + NODE_HEIGHT;
    }
    return {
      minX,
      minY,
      width: Math.max(NODE_WIDTH, maxX - minX),
      height: Math.max(NODE_HEIGHT, maxY - minY),
    };
  }, [nodes]);

  const fitGraph = useCallback(() => {
    const el = viewportRef.current;
    if (!el || nodes.length === 0) return;
    const rect = el.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return;

    const padX = 36;
    const padY = 44;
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

  const peerArcs = useMemo(() => {
    const result: Array<{
      edge: AggregatedCommEdge;
      from: PositionedNode;
      to: PositionedNode;
      sx: number;
      sy: number;
      tx: number;
      ty: number;
      d: string;
      midX: number;
      midY: number;
      gradId: string;
    }> = [];

    commEdges.forEach((edge, idx) => {
      if (edge.isHierarchyPair) return;
      const from = nodeMap.get(edge.senderId);
      const to = nodeMap.get(edge.recipientId);
      if (!from || !to) return;

      const hasReverse = commEdgeKeys.has(`${edge.recipientId}->${edge.senderId}`);
      const sameRow = from.depth === to.depth;
      const sx = from.x + NODE_WIDTH / 2;
      const sy = sameRow
        ? from.y + NODE_HEIGHT
        : from.y < to.y
          ? from.y + NODE_HEIGHT
          : from.y;
      const tx = to.x + NODE_WIDTH / 2;
      const ty = sameRow
        ? to.y + NODE_HEIGHT
        : to.y < from.y
          ? to.y + NODE_HEIGHT
          : to.y;

      const dx = tx - sx;
      const dy = ty - sy;
      const span = Math.hypot(dx, dy) || 1;
      const baseDip = Math.min(58, Math.max(28, span * 0.18));

      let cx: number;
      let cy: number;
      if (sameRow) {
        const extraDip = hasReverse && edge.senderId > edge.recipientId ? 28 : 0;
        cx = (sx + tx) / 2;
        cy = Math.max(sy, ty) + baseDip + extraDip;
      } else {
        const nx = -dy / span;
        const ny = dx / span;
        const bow = hasReverse ? 28 : 16;
        cx = (sx + tx) / 2 + nx * bow;
        cy = (sy + ty) / 2 + ny * bow;
      }

      const d = `M ${sx} ${sy} Q ${cx} ${cy} ${tx} ${ty}`;
      const midX = 0.25 * sx + 0.5 * cx + 0.25 * tx;
      const midY = 0.25 * sy + 0.5 * cy + 0.25 * ty;

      result.push({
        edge,
        from,
        to,
        sx,
        sy,
        tx,
        ty,
        d,
        midX,
        midY,
        gradId: `comm-grad-${idx}`,
      });
    });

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
        '.graph-node-card, .graph-controls, .graph-legend, .graph-comm-pill',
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
              refX="8"
              refY="5"
              markerWidth="5.5"
              markerHeight="5.5"
              orient="auto-start-reverse"
            >
              <path
                d="M 1 2 L 8 5 L 1 8"
                fill="none"
                stroke="rgba(125, 207, 255, 0.78)"
                strokeWidth="1.7"
                strokeLinecap="round"
                strokeLinejoin="round"
              />
            </marker>
            <marker
              id="arrow-spawn-busy"
              viewBox="0 0 10 10"
              refX="8"
              refY="5"
              markerWidth="5.5"
              markerHeight="5.5"
              orient="auto-start-reverse"
            >
              <path
                d="M 1 2 L 8 5 L 1 8"
                fill="none"
                stroke="rgba(224, 175, 104, 0.95)"
                strokeWidth="1.8"
                strokeLinecap="round"
                strokeLinejoin="round"
              />
            </marker>
            <marker
              id="arrow-comm"
              viewBox="0 0 10 10"
              refX="8"
              refY="5"
              markerWidth="5.5"
              markerHeight="5.5"
              orient="auto-start-reverse"
            >
              <path
                d="M 1 2 L 8 5 L 1 8"
                fill="none"
                stroke="rgba(187, 154, 247, 0.92)"
                strokeWidth="1.7"
                strokeLinecap="round"
                strokeLinejoin="round"
              />
            </marker>

            {nodes.map((node) => {
              if (!node.parentId) return null;
              const parent = nodeMap.get(node.parentId);
              if (!parent) return null;
              const startX = parent.x + NODE_WIDTH / 2;
              const startY = parent.y + NODE_HEIGHT;
              const endX = node.x + NODE_WIDTH / 2;
              const endY = node.y;
              const childBusy =
                Boolean(liveStreamsByChat[node.id]) || node.chat.status === 'generating';
              const gradId = `spawn-grad-${parent.id}-${node.id}`;
              return (
                <linearGradient
                  key={gradId}
                  id={gradId}
                  gradientUnits="userSpaceOnUse"
                  x1={startX}
                  y1={startY}
                  x2={endX}
                  y2={endY}
                >
                  {childBusy ? (
                    <>
                      <stop offset="0%" stopColor="rgba(125, 207, 255, 0.85)" />
                      <stop offset="100%" stopColor="rgba(224, 175, 104, 0.95)" />
                    </>
                  ) : node.chat.read_only ? (
                    <>
                      <stop offset="0%" stopColor="rgba(122, 162, 247, 0.58)" />
                      <stop offset="100%" stopColor="rgba(187, 154, 247, 0.72)" />
                    </>
                  ) : (
                    <>
                      <stop offset="0%" stopColor="rgba(125, 207, 255, 0.68)" />
                      <stop offset="100%" stopColor="rgba(122, 162, 247, 0.52)" />
                    </>
                  )}
                </linearGradient>
              );
            })}

            {peerArcs.map((arc) => (
              <linearGradient
                key={arc.gradId}
                id={arc.gradId}
                gradientUnits="userSpaceOnUse"
                x1={arc.sx}
                y1={arc.sy}
                x2={arc.tx}
                y2={arc.ty}
              >
                <stop offset="0%" stopColor="rgba(187, 154, 247, 0.92)" />
                <stop offset="100%" stopColor="rgba(125, 207, 255, 0.88)" />
              </linearGradient>
            ))}
          </defs>

          {/* Spawn hierarchy edges */}
          {nodes.map((node) => {
            if (!node.parentId) return null;
            const parent = nodeMap.get(node.parentId);
            if (!parent) return null;

            const startX = parent.x + NODE_WIDTH / 2;
            const startY = parent.y + NODE_HEIGHT + 4;
            const endX = node.x + NODE_WIDTH / 2;
            const endY = node.y - 5;
            const midY = (startY + endY) / 2;
            const childBusy =
              Boolean(liveStreamsByChat[node.id]) || node.chat.status === 'generating';
            const gradId = `spawn-grad-${parent.id}-${node.id}`;
            const d = `M ${startX} ${startY} C ${startX} ${midY}, ${endX} ${midY}, ${endX} ${endY}`;

            return (
              <g key={`spawn-${parent.id}-${node.id}`}>
                <path
                  d={d}
                  className={`graph-edge-spawn-glow${childBusy ? ' active' : ''}`}
                />
                <path
                  d={d}
                  className={`graph-edge-spawn${childBusy ? ' active' : ''}`}
                  stroke={`url(#${gradId})`}
                  markerEnd={childBusy ? 'url(#arrow-spawn-busy)' : 'url(#arrow-spawn)'}
                />
              </g>
            );
          })}

          {/* Peer / cross-branch communication edges */}
          {peerArcs.map((arc) => (
            <g key={arc.edge.key}>
              <path d={arc.d} className="graph-edge-comm-glow" />
              <path
                d={arc.d}
                className="graph-edge-comm"
                stroke={`url(#${arc.gradId})`}
                markerEnd="url(#arrow-comm)"
              >
                <title>{`@${arc.from.handle} -> @${arc.to.handle} (${arc.edge.count}): ${arc.edge.lastPreview}`}</title>
              </path>
            </g>
          ))}
        </svg>

        {peerArcs.map((arc) => (
          <div
            key={`pill-${arc.edge.key}`}
            className="graph-comm-pill tabular-nums"
            style={{ left: arc.midX, top: arc.midY }}
            title={`@${arc.from.handle} -> @${arc.to.handle} (${arc.edge.count}): ${arc.edge.lastPreview}`}
          >
            <MessageSquare size={9} />
            <span>{arc.edge.count}</span>
          </div>
        ))}

        {nodes.map((node) => {
          const live = liveStreamsByChat[node.id];
          const isBusy = Boolean(live) || node.chat.status === 'generating';
          const isSelected = !node.isRoot && selectedSubagentId === node.id;
          const isReadOnly = !node.isRoot && Boolean(node.chat.read_only);
          const isNested = !node.isRoot && node.depth >= 2;
          const msgCount = msgCountsByNode.get(node.id) ?? 0;

          const cardClass = [
            'graph-node-card',
            node.isRoot ? 'root' : '',
            isReadOnly ? 'readonly' : '',
            isNested ? 'nested' : '',
            isBusy ? 'busy' : '',
            isSelected ? 'selected' : '',
          ]
            .filter(Boolean)
            .join(' ');

          return (
            <button
              key={node.id}
              type="button"
              style={{
                left: node.x,
                top: node.y,
                width: NODE_WIDTH,
                height: NODE_HEIGHT,
              }}
              className={cardClass}
              onClick={() => {
                if (dragRef.current.moved) return;
                if (node.isRoot) {
                  onFocusMainChat();
                } else {
                  onSelectSubagent(node.id);
                }
              }}
              title={
                node.isRoot
                  ? 'Main orchestrator chat'
                  : `Click to open @${node.handle} side chat`
              }
            >
              {!node.isRoot && <span className="graph-node-port top" aria-hidden="true" />}
              {node.hasChildren && (
                <span className="graph-node-port bottom" aria-hidden="true" />
              )}

              <div className="graph-node-top">
                <span className="graph-node-ident">
                  <span className="graph-node-avatar">
                    {node.isRoot ? (
                      <Sparkles size={12} />
                    ) : isReadOnly ? (
                      <Shield size={12} />
                    ) : (
                      <Bot size={12} />
                    )}
                  </span>
                  <span className="graph-node-handle">@{node.handle}</span>
                </span>

                <span className={`graph-node-status${isBusy ? ' busy' : ''}`}>
                  {isBusy ? (
                    <>
                      <Loader2 size={10} className="spin" />
                      <span>{stageShortLabel(live?.activeStage)}</span>
                    </>
                  ) : (
                    <>
                      <span className="graph-node-dot" />
                      <span>{node.isRoot ? 'Root' : 'Ready'}</span>
                    </>
                  )}
                </span>
              </div>

              <div className="graph-node-role">
                {node.isRoot
                  ? 'Main orchestrator'
                  : node.chat.agent_role?.trim() || 'Autonomous subagent'}
              </div>

              <div className="graph-node-footer">
                <span className="graph-node-model">
                  <Cpu size={10} />
                  <span className="graph-node-model-name">
                    {node.chat.model || 'no-model'}
                  </span>
                </span>

                <span className="graph-node-badges">
                  {node.chat.reasoning !== 'off' && (
                    <span className={`graph-node-badge r-${node.chat.reasoning}`}>
                      {node.chat.reasoning}
                    </span>
                  )}
                  {isReadOnly && (
                    <span className="graph-node-badge ro" title="Read-only">
                      RO
                    </span>
                  )}
                  {msgCount > 0 && (
                    <span className="graph-node-msgs tabular-nums" title="Messages exchanged">
                      <MessageSquare size={9} />
                      {msgCount}
                    </span>
                  )}
                </span>
              </div>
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
          <span className="graph-legend-count tabular-nums">{nodes.length} agents</span>
          <span className="graph-legend-sep" />
          <span className="graph-legend-item">
            <span className="graph-legend-swatch spawn" />
            Spawn
          </span>
          {peerArcs.length > 0 && (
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
