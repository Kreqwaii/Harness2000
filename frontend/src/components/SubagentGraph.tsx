import { memo, useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { GitFork, Maximize, MessageSquare, Minus, Plus, Shield } from 'lucide-react';
import type { AgentMessage, ChatSummary, LiveStreamState, StageName } from '../types';

export interface SubagentGraphProps {
  rootChat: ChatSummary | null;
  sideChats?: ChatSummary[];
  subagents: ChatSummary[];
  agentMessages: AgentMessage[];
  liveStreamsByChat: Record<string, LiveStreamState>;
  selectedSubagentId: string | null;
  onSelectSubagent: (subagentId: string) => void;
  onSelectSideChat?: (sideChatId: string) => void;
  onFocusMainChat: () => void;
}

const EMPTY_CHATS: ChatSummary[] = [];

interface SimNode {
  id: string;
  handle: string;
  label: string;
  busyStage: StageName | null | undefined | '__none__';
  busyLabel: string;
  isRoot: boolean;
  isSideChat: boolean;
  isSideBranch: boolean;
  parentId: string | null;
  anchorX: number;
  anchorY: number;
  x: number;
  y: number;
  vx: number;
  vy: number;
  fx: number | null;
  fy: number | null;
  degree: number;
  radius: number;
  hoverMix: number;
}

interface SimLink {
  key: string;
  sourceId: string;
  targetId: string;
  kind: 'spawn' | 'comm';
  count: number;
}

const MIN_ZOOM = 0.18;
const MAX_ZOOM = 3.5;
const TWO_PI = Math.PI * 2;
const FONT_FOCUSED = '600 12.5px Inter, system-ui, sans-serif';
const NORMAL_FONTS: readonly string[] = Array.from({ length: 21 }, (_, i) => {
  const size = (10.5 + i * 0.1).toFixed(1);
  return `400 ${size}px Inter, system-ui, sans-serif`;
});

const PALETTE = {
  rootDot: '#7dcfff',
  subDot: '#a9b1d6',
  roDot: '#bb9af7',
  busyDot: '#e0af68',
  hoverDot: '#8b8df8',
  neighborDot: '#c0caf5',
  spawnIdle: 'rgb(120, 124, 153)',
  commIdle: 'rgb(142, 146, 172)',
  busyLink: 'rgb(224, 175, 104)',
  hoverSpawn: 'rgb(139, 141, 248)',
  hoverComm: 'rgb(187, 154, 247)',
  labelText: 'rgb(192, 202, 245)',
  labelMuted: 'rgb(169, 177, 214)',
} as const;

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
  if (chat.is_side_chat) {
    return chat.agent_name?.trim() || chat.title.replace(/^@/, '').trim() || 'btw';
  }
  if (!chat.parent_chat_id) return 'main';
  return chat.agent_name?.trim() || chat.title.replace(/^@/, '').trim() || chat.id.slice(0, 8);
}

function orderSubagentsByDepth(
  subagents: ChatSummary[],
  sideChatIds: Set<string>,
  rootId: string,
): ChatSummary[] {
  const byId = new Map<string, ChatSummary>();
  for (const s of subagents) {
    byId.set(s.id, s);
  }
  const depthCache = new Map<string, number>();
  const getDepth = (id: string): number => {
    const cached = depthCache.get(id);
    if (cached !== undefined) return cached;
    const seen = new Set<string>();
    let cur: string | undefined = id;
    let d = 0;
    while (cur && !seen.has(cur)) {
      seen.add(cur);
      const chat = byId.get(cur);
      if (!chat) break;
      d += 1;
      const pid = chat.parent_chat_id ?? undefined;
      if (!pid || pid === rootId || sideChatIds.has(pid) || !byId.has(pid)) {
        break;
      }
      cur = pid;
    }
    depthCache.set(id, d);
    return d;
  };
  return subagents.slice().sort((a, b) => getDepth(a.id) - getDepth(b.id));
}

function stepPhysics(
  nodes: SimNode[],
  nodeById: Map<string, SimNode>,
  links: SimLink[],
  alpha: number,
  dt: number,
) {
  const n = nodes.length;
  if (n === 0) return;

  const k = alpha * dt;
  const centerStrength = 0.018;
  const repelStrength = 2600;
  const linkStrength = 0.085;

  // Center/branch gravity (pulls main tree to origin and side-chat branches to their side anchors)
  for (let i = 0; i < n; i += 1) {
    const node = nodes[i];
    if (node.fx !== null && node.fy !== null) continue;
    const anchorPull = node.isRoot
      ? centerStrength * 1.45
      : node.isSideChat
        ? centerStrength * 1.15
        : node.isSideBranch
          ? centerStrength * 0.55
          : centerStrength;
    node.vx += (node.anchorX - node.x) * anchorPull * k;
    node.vy += (node.anchorY - node.y) * anchorPull * k;
  }

  // Pairwise Coulomb repulsion
  for (let i = 0; i < n; i += 1) {
    const a = nodes[i];
    for (let j = i + 1; j < n; j += 1) {
      const b = nodes[j];
      let dx = b.x - a.x;
      let dy = b.y - a.y;
      if (dx === 0 && dy === 0) {
        dx = (i + 1) * 0.5 - (j + 1) * 0.3;
        dy = (j - i) * 0.4;
      }
      const distSq = dx * dx + dy * dy + 220;
      const dist = Math.sqrt(distSq);
      const force = (repelStrength * k) / distSq;
      const fx = (dx / dist) * force;
      const fy = (dy / dist) * force;

      if (a.fx === null) {
        a.vx -= fx;
        a.vy -= fy;
      }
      if (b.fx === null) {
        b.vx += fx;
        b.vy += fy;
      }
    }
  }

  // Elastic spring links (Spawn + P2P)
  for (let i = 0; i < links.length; i += 1) {
    const link = links[i];
    const s = nodeById.get(link.sourceId);
    const t = nodeById.get(link.targetId);
    if (!s || !t) continue;

    const dx = t.x - s.x;
    const dy = t.y - s.y;
    const dist = Math.hypot(dx, dy) || 1;
    const restLen = link.kind === 'spawn' ? 104 : 114;
    const stretch = ((dist - restLen) / dist) * linkStrength * k;
    const totalDeg = Math.max(1, s.degree + t.degree);
    const sBias = t.degree / totalDeg;
    const tBias = s.degree / totalDeg;

    if (s.fx === null) {
      s.vx += dx * stretch * sBias * 1.8;
      s.vy += dy * stretch * sBias * 1.8;
    }
    if (t.fx === null) {
      t.vx -= dx * stretch * tBias * 1.8;
      t.vy -= dy * stretch * tBias * 1.8;
    }
  }

  // Integrate velocities with damping
  const damping = Math.pow(0.8, dt);
  for (let i = 0; i < n; i += 1) {
    const node = nodes[i];
    if (node.fx !== null && node.fy !== null) {
      node.x = node.fx;
      node.y = node.fy;
      node.vx = 0;
      node.vy = 0;
    } else {
      node.vx *= damping;
      node.vy *= damping;
      node.x += node.vx * dt;
      node.y += node.vy * dt;
    }
  }
}

export const SubagentGraph = memo(function SubagentGraph({
  rootChat,
  sideChats = EMPTY_CHATS,
  subagents,
  agentMessages,
  liveStreamsByChat,
  onSelectSubagent,
  onSelectSideChat,
  onFocusMainChat,
}: SubagentGraphProps) {
  const viewportRef = useRef<HTMLDivElement | null>(null);
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const ctxRef = useRef<{ canvas: HTMLCanvasElement | null; ctx: CanvasRenderingContext2D | null }>({
    canvas: null,
    ctx: null,
  });
  const rafRef = useRef<number>(0);
  const wakeLoopRef = useRef<() => void>(() => {});
  const userCameraMovedRef = useRef(false);

  const [hoveredId, setHoveredId] = useState<string | null>(null);
  const [zoomPct, setZoomPct] = useState<number>(100);

  const chatsById = useMemo(() => {
    const map = new Map<string, ChatSummary>();
    if (rootChat) map.set(rootChat.id, rootChat);
    for (const s of sideChats) {
      map.set(s.id, s);
    }
    for (const s of subagents) {
      map.set(s.id, s);
    }
    return map;
  }, [rootChat, sideChats, subagents]);

  const msgCountsByNode = useMemo(() => {
    const counts = new Map<string, number>();
    for (const m of agentMessages) {
      counts.set(m.sender_chat_id, (counts.get(m.sender_chat_id) ?? 0) + 1);
      counts.set(m.recipient_chat_id, (counts.get(m.recipient_chat_id) ?? 0) + 1);
    }
    return counts;
  }, [agentMessages]);

  const liveDataRef = useRef({
    chatsById,
    liveStreamsByChat,
    onSelectSubagent,
    onSelectSideChat,
    onFocusMainChat,
  });
  liveDataRef.current = {
    chatsById,
    liveStreamsByChat,
    onSelectSubagent,
    onSelectSideChat,
    onFocusMainChat,
  };

  const simRef = useRef<{
    rootId: string | null;
    nodes: SimNode[];
    nodeById: Map<string, SimNode>;
    links: SimLink[];
    neighborsById: Map<string, Set<string>>;
    alpha: number;
    alphaTarget: number;
    focusMix: number;
    hoveredId: string | null;
    draggedId: string | null;
    panX: number;
    panY: number;
    zoom: number;
    targetPanX: number | null;
    targetPanY: number | null;
    targetZoom: number | null;
    needsInitialFit: boolean;
    pulsePhase: number;
  }>({
    rootId: null,
    nodes: [],
    nodeById: new Map(),
    links: [],
    neighborsById: new Map(),
    alpha: 0.6,
    alphaTarget: 0,
    focusMix: 0,
    hoveredId: null,
    draggedId: null,
    panX: 0,
    panY: 0,
    zoom: 1,
    targetPanX: null,
    targetPanY: null,
    targetZoom: null,
    needsInitialFit: true,
    pulsePhase: 0,
  });

  const pointerRef = useRef<{
    mode: 'idle' | 'node' | 'pan';
    nodeId: string | null;
    moved: boolean;
    startClientX: number;
    startClientY: number;
    startPanX: number;
    startPanY: number;
  }>({
    mode: 'idle',
    nodeId: null,
    moved: false,
    startClientX: 0,
    startClientY: 0,
    startPanX: 0,
    startPanY: 0,
  });

  const computeFitTransform = useCallback((smooth: boolean) => {
    const el = viewportRef.current;
    const sim = simRef.current;
    if (!el || sim.nodes.length === 0) return;
    const w = el.clientWidth;
    const h = el.clientHeight;
    if (w <= 0 || h <= 0) return;

    let minX = Infinity;
    let minY = Infinity;
    let maxX = -Infinity;
    let maxY = -Infinity;
    for (const n of sim.nodes) {
      const pad = n.radius + 26;
      if (n.x - pad < minX) minX = n.x - pad;
      if (n.y - pad < minY) minY = n.y - pad;
      if (n.x + pad > maxX) maxX = n.x + pad;
      if (n.y + pad > maxY) maxY = n.y + pad;
    }

    const spanW = Math.max(150, maxX - minX);
    const spanH = Math.max(150, maxY - minY);
    const availW = Math.max(120, w - 72);
    const availH = Math.max(120, h - 96);
    const zoom = Math.max(
      MIN_ZOOM,
      Math.min(1.25, Math.min(availW / spanW, availH / spanH)),
    );
    const cx = (minX + maxX) / 2;
    const cy = (minY + maxY) / 2;
    const panX = w / 2 - cx * zoom;
    const panY = h / 2 - cy * zoom;

    if (smooth) {
      sim.targetPanX = panX;
      sim.targetPanY = panY;
      sim.targetZoom = zoom;
    } else {
      sim.panX = panX;
      sim.panY = panY;
      sim.zoom = zoom;
      sim.targetPanX = null;
      sim.targetPanY = null;
      sim.targetZoom = null;
      setZoomPct(Math.round(zoom * 100));
    }
    wakeLoopRef.current();
  }, []);

  const adjustZoom = useCallback((factor: number) => {
    const el = viewportRef.current;
    const sim = simRef.current;
    if (!el) return;
    userCameraMovedRef.current = true;
    const cx = el.clientWidth / 2;
    const cy = el.clientHeight / 2;
    const baseZoom = sim.targetZoom ?? sim.zoom;
    const basePanX = sim.targetPanX ?? sim.panX;
    const basePanY = sim.targetPanY ?? sim.panY;
    const nextZoom = Math.max(MIN_ZOOM, Math.min(MAX_ZOOM, baseZoom * factor));
    const worldX = (cx - basePanX) / baseZoom;
    const worldY = (cy - basePanY) / baseZoom;
    sim.targetZoom = nextZoom;
    sim.targetPanX = cx - worldX * nextZoom;
    sim.targetPanY = cy - worldY * nextZoom;
    wakeLoopRef.current();
  }, []);

  // Synchronize graph topology while preserving live physics positions
  useEffect(() => {
    const sim = simRef.current;
    if (!rootChat) {
      sim.rootId = null;
      sim.nodes = [];
      sim.nodeById.clear();
      sim.links = [];
      sim.neighborsById.clear();
      setHoveredId(null);
      return;
    }

    const rootChanged = sim.rootId !== rootChat.id;
    if (rootChanged) {
      sim.rootId = rootChat.id;
      sim.nodes = [];
      sim.nodeById.clear();
      sim.hoveredId = null;
      sim.draggedId = null;
      sim.needsInitialFit = true;
      userCameraMovedRef.current = false;
      setHoveredId(null);
    }

    const sortedSideChats = sideChats
      .filter((s) => s.id !== rootChat.id)
      .slice()
      .sort((a, b) => {
        const cmp = a.created_at.localeCompare(b.created_at);
        return cmp !== 0 ? cmp : a.id.localeCompare(b.id);
      });
    const sideChatIds = new Set(sortedSideChats.map((s) => s.id));
    const pureSubagents = orderSubagentsByDepth(
      subagents.filter((s) => s.id !== rootChat.id && !sideChatIds.has(s.id)),
      sideChatIds,
      rootChat.id,
    );

    const allChats: ChatSummary[] = [rootChat, ...sortedSideChats, ...pureSubagents];
    const validIds = new Set(allChats.map((c) => c.id));

    // Build deduplicated undirected/semantic links (spawn + cross-branch P2P)
    const links: SimLink[] = [];
    const pairKeySet = new Set<string>();
    const degreeCount = new Map<string, number>();
    const neighbors = new Map<string, Set<string>>();

    const addNeighbor = (a: string, b: string) => {
      let sa = neighbors.get(a);
      if (!sa) {
        sa = new Set();
        neighbors.set(a, sa);
      }
      sa.add(b);
      let sb = neighbors.get(b);
      if (!sb) {
        sb = new Set();
        neighbors.set(b, sb);
      }
      sb.add(a);
      degreeCount.set(a, (degreeCount.get(a) ?? 0) + 1);
      degreeCount.set(b, (degreeCount.get(b) ?? 0) + 1);
    };

    const parentById = new Map<string, string | null>();
    parentById.set(rootChat.id, null);
    for (const sc of sortedSideChats) {
      parentById.set(sc.id, null);
    }

    for (const sub of pureSubagents) {
      const pid =
        sub.parent_chat_id && validIds.has(sub.parent_chat_id)
          ? sub.parent_chat_id
          : rootChat.id;
      parentById.set(sub.id, pid);
      const uKey = pid < sub.id ? `${pid}::${sub.id}` : `${sub.id}::${pid}`;
      pairKeySet.add(uKey);
      links.push({
        key: `spawn-${pid}-${sub.id}`,
        sourceId: pid,
        targetId: sub.id,
        kind: 'spawn',
        count: 1,
      });
      addNeighbor(pid, sub.id);
    }

    const branchRootById = new Map<string, string>();
    const sideHasChildren = new Set<string>();
    for (const chat of allChats) {
      const seen = new Set<string>();
      let cur = chat.id;
      while (!seen.has(cur)) {
        seen.add(cur);
        const p = parentById.get(cur) ?? null;
        if (!p) break;
        cur = p;
      }
      branchRootById.set(chat.id, cur);
      if (chat.id !== cur && sideChatIds.has(cur)) {
        sideHasChildren.add(cur);
      }
    }

    const sideAnchorById = new Map<string, { x: number; y: number }>();
    const sideCount = sortedSideChats.length;
    if (sideCount > 0) {
      const sideRadius =
        215 + Math.max(0, sideCount - 3) * 24 + (sideHasChildren.size > 0 ? 30 : 0);
      const maxSpread = sideCount <= 1 ? 0 : Math.min(Math.PI * 1.08, (sideCount - 1) * 0.56);
      sortedSideChats.forEach((sc, i) => {
        const angle =
          sideCount === 1 ? 0 : -maxSpread * 0.5 + (i / (sideCount - 1)) * maxSpread;
        sideAnchorById.set(sc.id, {
          x: Math.cos(angle) * sideRadius,
          y: Math.sin(angle) * sideRadius,
        });
      });
    }

    const commPairs = new Map<string, { sourceId: string; targetId: string; count: number }>();
    for (const m of agentMessages) {
      if (
        !validIds.has(m.sender_chat_id) ||
        !validIds.has(m.recipient_chat_id) ||
        m.sender_chat_id === m.recipient_chat_id
      ) {
        continue;
      }
      const uKey =
        m.sender_chat_id < m.recipient_chat_id
          ? `${m.sender_chat_id}::${m.recipient_chat_id}`
          : `${m.recipient_chat_id}::${m.sender_chat_id}`;
      if (pairKeySet.has(uKey)) continue;
      const existing = commPairs.get(uKey);
      if (existing) {
        existing.count += 1;
      } else {
        commPairs.set(uKey, {
          sourceId: m.sender_chat_id,
          targetId: m.recipient_chat_id,
          count: 1,
        });
      }
    }

    for (const [uKey, info] of commPairs.entries()) {
      pairKeySet.add(uKey);
      links.push({
        key: `comm-${uKey}`,
        sourceId: info.sourceId,
        targetId: info.targetId,
        kind: 'comm',
        count: info.count,
      });
      addNeighbor(info.sourceId, info.targetId);
    }

    let addedCount = 0;
    const nextNodes: SimNode[] = [];
    const nextNodeById = new Map<string, SimNode>();

    allChats.forEach((chat, idx) => {
      const isRoot = chat.id === rootChat.id;
      const isSideChat = sideChatIds.has(chat.id);
      const parentId = parentById.get(chat.id) ?? null;
      const branchRootId = branchRootById.get(chat.id) ?? rootChat.id;
      const isSideBranch = sideChatIds.has(branchRootId);
      const anchor = isSideBranch
        ? (sideAnchorById.get(branchRootId) ?? { x: 215, y: 0 })
        : { x: 0, y: 0 };
      const deg = degreeCount.get(chat.id) ?? 0;
      const radius = isRoot
        ? 8.5 + Math.min(3.5, deg * 0.55)
        : 6 + Math.min(3.2, deg * 0.5);

      const handle = getAgentHandle(chat);
      const existing = sim.nodeById.get(chat.id);
      if (existing) {
        if (existing.handle !== handle) {
          existing.handle = handle;
          existing.label = `@${handle}`;
          existing.busyStage = '__none__';
        }
        existing.isSideChat = isSideChat;
        existing.isSideBranch = isSideBranch;
        existing.parentId = parentId;
        existing.anchorX = anchor.x;
        existing.anchorY = anchor.y;
        existing.degree = deg;
        existing.radius = radius;
        nextNodes.push(existing);
        nextNodeById.set(chat.id, existing);
        return;
      }

      addedCount += 1;
      const parentNode = parentId ? nextNodeById.get(parentId) ?? sim.nodeById.get(parentId) : null;
      const angle = idx * 2.39996323; // Golden angle spread
      const spawnDist = isRoot ? 0 : isSideChat ? 12 : 84 + (idx % 3) * 16;
      const baseX = parentNode ? parentNode.x : anchor.x;
      const baseY = parentNode ? parentNode.y : anchor.y;

      const created: SimNode = {
        id: chat.id,
        handle,
        label: `@${handle}`,
        busyStage: '__none__',
        busyLabel: '',
        isRoot,
        isSideChat,
        isSideBranch,
        parentId,
        anchorX: anchor.x,
        anchorY: anchor.y,
        x: isRoot ? 0 : baseX + Math.cos(angle) * spawnDist,
        y: isRoot ? 0 : baseY + Math.sin(angle) * spawnDist,
        vx: isRoot ? 0 : Math.cos(angle) * 1.5,
        vy: isRoot ? 0 : Math.sin(angle) * 1.5,
        fx: null,
        fy: null,
        degree: deg,
        radius,
        hoverMix: 0,
      };
      nextNodes.push(created);
      nextNodeById.set(chat.id, created);
    });

    sim.nodes = nextNodes;
    sim.nodeById = nextNodeById;
    sim.links = links;
    sim.neighborsById = neighbors;

    if (rootChanged) {
      // Pre-warm layout so graph opens balanced, then settles gently
      for (let i = 0; i < 75; i += 1) {
        stepPhysics(sim.nodes, sim.nodeById, sim.links, 0.7 * Math.pow(0.97, i), 1);
      }
      sim.alpha = 0.32;
      sim.needsInitialFit = true;
    } else if (addedCount > 0) {
      sim.alpha = Math.max(sim.alpha, 0.55);
      if (!userCameraMovedRef.current) {
        computeFitTransform(true);
      }
    }
    wakeLoopRef.current();
  }, [rootChat, sideChats, subagents, agentMessages, computeFitTransform]);

  useEffect(() => {
    wakeLoopRef.current();
  }, [liveStreamsByChat]);

  // Adaptive on-demand Canvas loop (0 FPS idle/hidden, 30 FPS busy pulse, full Hz interactive)
  const hasRoot = Boolean(rootChat);
  useEffect(() => {
    const canvas = canvasRef.current;
    const viewport = viewportRef.current;
    if (!canvas || !viewport) return undefined;

    const isMobileDevice =
      (typeof navigator !== 'undefined' &&
        /Android|webOS|iPhone|iPad|iPod|BlackBerry|IEMobile|Opera Mini/i.test(
          navigator.userAgent,
        )) ||
      (typeof window !== 'undefined' && window.matchMedia?.('(pointer: coarse)').matches);

    let prevTime = performance.now();
    let lastDrawTime = 0;
    let forceNextDraw = true;
    let reportedZoom = -1;

    const wakeLoop = () => {
      if (document.hidden) return;
      forceNextDraw = true;
      if (rafRef.current !== 0) return;
      prevTime = performance.now();
      rafRef.current = window.requestAnimationFrame(renderFrame);
    };
    wakeLoopRef.current = wakeLoop;

    const hitTestNode = (screenX: number, screenY: number): SimNode | null => {
      const sim = simRef.current;
      const worldX = (screenX - sim.panX) / sim.zoom;
      const worldY = (screenY - sim.panY) / sim.zoom;
      const minPickScreenPx = 14 / sim.zoom;
      let best: SimNode | null = null;
      let bestDist = Infinity;
      for (let i = sim.nodes.length - 1; i >= 0; i -= 1) {
        const node = sim.nodes[i];
        const hitR = Math.max(node.radius + 4 / sim.zoom, minPickScreenPx);
        const d = Math.hypot(worldX - node.x, worldY - node.y);
        if (d <= hitR && d < bestDist) {
          best = node;
          bestDist = d;
        }
      }
      return best;
    };

    const handlePointerDown = (e: MouseEvent) => {
      if (e.button !== 0) return;
      if ((e.target as HTMLElement).closest('.graph-controls')) return;
      const rect = canvas.getBoundingClientRect();
      const sx = e.clientX - rect.left;
      const sy = e.clientY - rect.top;
      const sim = simRef.current;
      sim.targetPanX = null;
      sim.targetPanY = null;
      sim.targetZoom = null;

      const hit = hitTestNode(sx, sy);
      if (hit) {
        const wx = (sx - sim.panX) / sim.zoom;
        const wy = (sy - sim.panY) / sim.zoom;
        hit.fx = wx;
        hit.fy = wy;
        sim.draggedId = hit.id;
        sim.hoveredId = hit.id;
        sim.alphaTarget = 0.38;
        sim.alpha = Math.max(sim.alpha, 0.38);
        setHoveredId(hit.id);
        canvas.style.cursor = 'grabbing';
        pointerRef.current = {
          mode: 'node',
          nodeId: hit.id,
          moved: false,
          startClientX: e.clientX,
          startClientY: e.clientY,
          startPanX: sim.panX,
          startPanY: sim.panY,
        };
      } else {
        canvas.style.cursor = 'grabbing';
        pointerRef.current = {
          mode: 'pan',
          nodeId: null,
          moved: false,
          startClientX: e.clientX,
          startClientY: e.clientY,
          startPanX: sim.panX,
          startPanY: sim.panY,
        };
      }
      wakeLoop();
    };

    const handleWindowMove = (e: MouseEvent) => {
      const sim = simRef.current;
      const ptr = pointerRef.current;
      const rect = canvas.getBoundingClientRect();
      const sx = e.clientX - rect.left;
      const sy = e.clientY - rect.top;

      if (ptr.mode === 'node' && ptr.nodeId) {
        if (
          Math.abs(e.clientX - ptr.startClientX) > 3 ||
          Math.abs(e.clientY - ptr.startClientY) > 3
        ) {
          ptr.moved = true;
        }
        const dragged = sim.nodeById.get(ptr.nodeId);
        if (dragged) {
          dragged.fx = (sx - sim.panX) / sim.zoom;
          dragged.fy = (sy - sim.panY) / sim.zoom;
          sim.alpha = Math.max(sim.alpha, 0.35);
        }
        wakeLoop();
        return;
      }

      if (ptr.mode === 'pan') {
        const dx = e.clientX - ptr.startClientX;
        const dy = e.clientY - ptr.startClientY;
        if (Math.abs(dx) > 2 || Math.abs(dy) > 2) {
          ptr.moved = true;
          userCameraMovedRef.current = true;
        }
        sim.panX = ptr.startPanX + dx;
        sim.panY = ptr.startPanY + dy;
        wakeLoop();
        return;
      }

      // Hover hit-test when inside canvas
      const inside =
        sx >= 0 && sy >= 0 && sx <= rect.width && sy <= rect.height && e.target === canvas;
      const hit = inside ? hitTestNode(sx, sy) : null;
      const nextId = hit ? hit.id : null;
      if (sim.hoveredId !== nextId) {
        sim.hoveredId = nextId;
        setHoveredId(nextId);
        wakeLoop();
      }
      if (inside) {
        canvas.style.cursor = hit ? 'pointer' : 'grab';
      }
    };

    const handleWindowUp = () => {
      const sim = simRef.current;
      const ptr = pointerRef.current;
      const wasActive = ptr.mode !== 'idle';
      if (ptr.mode === 'node' && ptr.nodeId) {
        const node = sim.nodeById.get(ptr.nodeId);
        if (node) {
          node.fx = null;
          node.fy = null;
        }
        sim.draggedId = null;
        sim.alphaTarget = 0;
        sim.alpha = Math.max(sim.alpha, 0.28);

        if (!ptr.moved) {
          if (node?.isRoot) {
            liveDataRef.current.onFocusMainChat();
          } else if (node?.isSideChat && liveDataRef.current.onSelectSideChat) {
            liveDataRef.current.onSelectSideChat(ptr.nodeId);
          } else {
            liveDataRef.current.onSelectSubagent(ptr.nodeId);
          }
        }
      }
      ptr.mode = 'idle';
      ptr.nodeId = null;
      canvas.style.cursor = sim.hoveredId ? 'pointer' : 'grab';
      if (wasActive) {
        wakeLoop();
      }
    };

    const handleMouseLeave = () => {
      const sim = simRef.current;
      if (pointerRef.current.mode === 'idle' && sim.hoveredId !== null) {
        sim.hoveredId = null;
        setHoveredId(null);
        wakeLoop();
      }
    };

    const handleWheel = (e: WheelEvent) => {
      e.preventDefault();
      const sim = simRef.current;
      const rect = canvas.getBoundingClientRect();
      const sx = e.clientX - rect.left;
      const sy = e.clientY - rect.top;

      sim.targetPanX = null;
      sim.targetPanY = null;
      sim.targetZoom = null;

      const factor = Math.exp(-e.deltaY * 0.0014);
      const nextZoom = Math.max(MIN_ZOOM, Math.min(MAX_ZOOM, sim.zoom * factor));
      if (nextZoom === sim.zoom) return;
      userCameraMovedRef.current = true;
      const worldX = (sx - sim.panX) / sim.zoom;
      const worldY = (sy - sim.panY) / sim.zoom;
      sim.zoom = nextZoom;
      sim.panX = sx - worldX * nextZoom;
      sim.panY = sy - worldY * nextZoom;
      wakeLoop();
    };

    const handleVisibilityChange = () => {
      if (document.hidden) {
        if (rafRef.current !== 0) {
          window.cancelAnimationFrame(rafRef.current);
          rafRef.current = 0;
        }
      } else {
        wakeLoop();
      }
    };

    const resizeObserver = new ResizeObserver(() => {
      wakeLoop();
    });

    viewport.addEventListener('mousedown', handlePointerDown);
    canvas.addEventListener('mouseleave', handleMouseLeave);
    viewport.addEventListener('wheel', handleWheel, { passive: false });
    window.addEventListener('mousemove', handleWindowMove);
    window.addEventListener('mouseup', handleWindowUp);
    document.addEventListener('visibilitychange', handleVisibilityChange);
    resizeObserver.observe(viewport);

    function renderFrame(now: number) {
      rafRef.current = 0;
      if (document.hidden) return;

      const width = viewport!.clientWidth;
      const height = viewport!.clientHeight;
      if (width <= 0 || height <= 0) return;

      const sim = simRef.current;
      const ptr = pointerRef.current;
      const { chatsById: liveChats, liveStreamsByChat: streams } = liveDataRef.current;

      let hasBusyNodes = false;
      for (let i = 0; i < sim.nodes.length; i += 1) {
        const id = sim.nodes[i].id;
        if (streams[id] || liveChats.get(id)?.status === 'generating') {
          hasBusyNodes = true;
          break;
        }
      }

      const prePhysicsActive =
        sim.alpha > 0.0015 ||
        ptr.mode === 'node' ||
        ptr.mode === 'pan' ||
        sim.draggedId !== null;
      const preCameraMoving =
        sim.targetZoom !== null &&
        sim.targetPanX !== null &&
        sim.targetPanY !== null &&
        (Math.abs(sim.targetPanX - sim.panX) > 0.05 ||
          Math.abs(sim.targetPanY - sim.panY) > 0.05 ||
          Math.abs(sim.targetZoom - sim.zoom) > 0.0005);

      const preActiveFocusId = sim.draggedId ?? sim.hoveredId;
      const preFocusTarget = preActiveFocusId ? 1 : 0;
      let preFocusTransitioning = Math.abs(preFocusTarget - sim.focusMix) >= 0.002;
      if (!preFocusTransitioning) {
        for (let i = 0; i < sim.nodes.length; i += 1) {
          const n = sim.nodes[i];
          const nTarget = preActiveFocusId === n.id ? 1 : 0;
          if (Math.abs(nTarget - n.hoverMix) >= 0.002) {
            preFocusTransitioning = true;
            break;
          }
        }
      }

      // Limit calm pulse-only frames to ~30 FPS while keeping full Hz for motion/interaction
      if (
        !forceNextDraw &&
        !(sim.needsInitialFit && sim.nodes.length > 0) &&
        !prePhysicsActive &&
        !preCameraMoving &&
        !preFocusTransitioning &&
        hasBusyNodes &&
        now - lastDrawTime < 32
      ) {
        rafRef.current = window.requestAnimationFrame(renderFrame);
        return;
      }

      forceNextDraw = false;
      const rawDt = (now - prevTime) / 16.6667;
      prevTime = now;
      lastDrawTime = now;
      const dt = Math.max(0.2, Math.min(2.2, rawDt));

      if (sim.needsInitialFit && sim.nodes.length > 0) {
        sim.needsInitialFit = false;
        computeFitTransform(false);
      }

      const rawDpr = window.devicePixelRatio || 1;
      const dpr = isMobileDevice ? Math.min(rawDpr, 2) : rawDpr;
      const targetW = Math.round(width * dpr);
      const targetH = Math.round(height * dpr);
      if (canvas!.width !== targetW || canvas!.height !== targetH) {
        canvas!.width = targetW;
        canvas!.height = targetH;
      }

      // Smooth camera interpolation on Fit / button zoom
      if (
        sim.targetZoom !== null &&
        sim.targetPanX !== null &&
        sim.targetPanY !== null
      ) {
        const camLerp = 1 - Math.pow(0.78, dt);
        sim.zoom += (sim.targetZoom - sim.zoom) * camLerp;
        sim.panX += (sim.targetPanX - sim.panX) * camLerp;
        sim.panY += (sim.targetPanY - sim.panY) * camLerp;
        if (
          Math.abs(sim.targetZoom - sim.zoom) <= 0.0005 &&
          Math.abs(sim.targetPanX - sim.panX) <= 0.05 &&
          Math.abs(sim.targetPanY - sim.panY) <= 0.05
        ) {
          sim.zoom = sim.targetZoom;
          sim.panX = sim.targetPanX;
          sim.panY = sim.targetPanY;
          sim.targetZoom = null;
          sim.targetPanX = null;
          sim.targetPanY = null;
        }
      }

      const pct = Math.round(sim.zoom * 100);
      if (pct !== reportedZoom) {
        reportedZoom = pct;
        setZoomPct(pct);
      }

      // Physics cooling & step
      sim.alpha += (sim.alphaTarget - sim.alpha) * (1 - Math.pow(0.965, dt));
      if (sim.alpha > 0.0015) {
        stepPhysics(sim.nodes, sim.nodeById, sim.links, sim.alpha, dt);
      }

      // Smooth spotlight transition (Obsidian hover fade)
      const activeFocusId = sim.draggedId ?? sim.hoveredId;
      const focusTarget = activeFocusId ? 1 : 0;
      const mixStep = 1 - Math.pow(0.76, dt);
      sim.focusMix += (focusTarget - sim.focusMix) * mixStep;
      if (Math.abs(focusTarget - sim.focusMix) < 0.002) {
        sim.focusMix = focusTarget;
      }

      let hoverTransitioning = false;
      for (let i = 0; i < sim.nodes.length; i += 1) {
        const n = sim.nodes[i];
        const nTarget = activeFocusId === n.id ? 1 : 0;
        if (n.hoverMix !== nTarget) {
          n.hoverMix += (nTarget - n.hoverMix) * mixStep;
          if (Math.abs(nTarget - n.hoverMix) < 0.002) {
            n.hoverMix = nTarget;
          } else {
            hoverTransitioning = true;
          }
        }
      }

      sim.pulsePhase = (sim.pulsePhase + 0.022 * dt) % 1;

      if (ctxRef.current.canvas !== canvas) {
        ctxRef.current.canvas = canvas!;
        ctxRef.current.ctx = canvas!.getContext('2d');
      }
      const ctx = ctxRef.current.ctx;
      if (ctx) {
        ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
        ctx.clearRect(0, 0, width, height);

        const focusNeighbors = activeFocusId
          ? sim.neighborsById.get(activeFocusId)
          : undefined;

        // 1. Draw thick straight links in screen space
        const baseWidth = Math.max(1.4, Math.min(4.8, 3.6 * Math.pow(sim.zoom, 0.35)));
        ctx.lineCap = 'round';

        for (let i = 0; i < sim.links.length; i += 1) {
          const link = sim.links[i];
          const s = sim.nodeById.get(link.sourceId);
          const t = sim.nodeById.get(link.targetId);
          if (!s || !t) continue;

          const sx = sim.panX + s.x * sim.zoom;
          const sy = sim.panY + s.y * sim.zoom;
          const tx = sim.panX + t.x * sim.zoom;
          const ty = sim.panY + t.y * sim.zoom;

          const isIncident =
            activeFocusId !== null &&
            (link.sourceId === activeFocusId || link.targetId === activeFocusId);

          const targetChat = liveChats.get(link.targetId);
          const sourceChat = liveChats.get(link.sourceId);
          const targetBusy =
            Boolean(streams[link.targetId]) || targetChat?.status === 'generating';
          const sourceBusy =
            Boolean(streams[link.sourceId]) || sourceChat?.status === 'generating';
          const linkBusy =
            link.kind === 'spawn' ? targetBusy : targetBusy || sourceBusy;

          const idleAlpha = linkBusy ? 0.58 : link.kind === 'comm' ? 0.36 : 0.28;
          const dimAlpha = 0.06;
          const activeAlpha = 0.94;

          let alpha: number;
          let strokeColor: string;
          let lw = baseWidth;

          if (isIncident) {
            alpha = idleAlpha + (activeAlpha - idleAlpha) * sim.focusMix;
            strokeColor = link.kind === 'comm' ? PALETTE.hoverComm : PALETTE.hoverSpawn;
            lw = baseWidth * (1 + 0.28 * sim.focusMix);
          } else {
            alpha = idleAlpha + (dimAlpha - idleAlpha) * sim.focusMix;
            strokeColor = linkBusy
              ? PALETTE.busyLink
              : link.kind === 'comm'
                ? PALETTE.commIdle
                : PALETTE.spawnIdle;
          }

          ctx.globalAlpha = Math.max(0, Math.min(1, alpha));
          ctx.strokeStyle = strokeColor;
          ctx.lineWidth = lw;
          ctx.beginPath();
          ctx.moveTo(sx, sy);
          ctx.lineTo(tx, ty);
          ctx.stroke();
        }

        // 2. Draw solid flat circles
        const pulseRadiusOffset = (4 + sim.pulsePhase * 12) * Math.min(1.2, sim.zoom);
        const pulseAlphaBase = (1 - sim.pulsePhase) * 0.65;

        for (let i = 0; i < sim.nodes.length; i += 1) {
          const node = sim.nodes[i];
          const sx = sim.panX + node.x * sim.zoom;
          const sy = sim.panY + node.y * sim.zoom;
          const sr = Math.max(2.6, node.radius * sim.zoom * (1 + 0.18 * node.hoverMix));

          const chat = liveChats.get(node.id);
          const isBusy = Boolean(streams[node.id]) || chat?.status === 'generating';
          const isReadOnly = !node.isRoot && !node.isSideChat && Boolean(chat?.read_only);
          const isFocused = activeFocusId === node.id;
          const isNeighbor = Boolean(focusNeighbors?.has(node.id));

          const nodeAlpha = Math.max(
            0,
            Math.min(1, isFocused || isNeighbor ? 1 : 1 - 0.8 * sim.focusMix),
          );

          if (isBusy) {
            ctx.globalAlpha = Math.max(0, Math.min(1, pulseAlphaBase * nodeAlpha));
            ctx.strokeStyle = PALETTE.busyLink;
            ctx.lineWidth = 1.8;
            ctx.beginPath();
            ctx.arc(sx, sy, sr + pulseRadiusOffset, 0, TWO_PI);
            ctx.stroke();
          }

          let fill: string = PALETTE.subDot;
          if (isFocused) {
            fill = PALETTE.hoverDot;
          } else if (isBusy) {
            fill = PALETTE.busyDot;
          } else if (node.isRoot) {
            fill = PALETTE.rootDot;
          } else if (isReadOnly) {
            fill = PALETTE.roDot;
          } else if (isNeighbor && sim.focusMix > 0.3) {
            fill = PALETTE.neighborDot;
          }

          ctx.globalAlpha = nodeAlpha;
          ctx.fillStyle = fill;
          ctx.beginPath();
          ctx.arc(sx, sy, sr, 0, TWO_PI);
          ctx.fill();
        }

        // 3. Draw labels below circles (with Obsidian zoom-fade threshold & hover spotlight)
        const zoomTextAlpha = Math.max(0, Math.min(1, (sim.zoom - 0.42) / 0.34));
        ctx.textAlign = 'center';
        ctx.textBaseline = 'top';
        const normalFontSize = Math.max(
          10.5,
          Math.min(12.5, 11.5 * Math.pow(sim.zoom, 0.25)),
        );
        const normalFont =
          NORMAL_FONTS[Math.max(0, Math.min(20, Math.round(normalFontSize * 10) - 105))];
        let activeFont = '';

        for (let i = 0; i < sim.nodes.length; i += 1) {
          const node = sim.nodes[i];
          const isFocused = activeFocusId === node.id;
          const isNeighbor = Boolean(focusNeighbors?.has(node.id));

          let labelAlpha = zoomTextAlpha * (1 - 0.86 * sim.focusMix);
          if (isNeighbor) {
            labelAlpha = Math.max(zoomTextAlpha, 0.88 * sim.focusMix);
          }
          if (isFocused) {
            // Hovered/dragged node always shows crisp label even when zoomed way out
            labelAlpha = Math.max(zoomTextAlpha, node.hoverMix, sim.focusMix);
          }
          if (labelAlpha < 0.02) continue;

          const sx = sim.panX + node.x * sim.zoom;
          const sy = sim.panY + node.y * sim.zoom;
          const sr = Math.max(2.6, node.radius * sim.zoom * (1 + 0.18 * node.hoverMix));

          const chat = liveChats.get(node.id);
          const live = streams[node.id];
          const isBusy = Boolean(live) || chat?.status === 'generating';

          const targetFont = isFocused ? FONT_FOCUSED : normalFont;
          if (activeFont !== targetFont) {
            activeFont = targetFont;
            ctx.font = targetFont;
          }

          if (isFocused || isNeighbor) {
            ctx.fillStyle = PALETTE.labelText;
            ctx.globalAlpha = Math.max(0, Math.min(1, labelAlpha));
          } else {
            ctx.fillStyle = PALETTE.labelMuted;
            ctx.globalAlpha = Math.max(0, Math.min(1, labelAlpha * 0.9));
          }

          let text = node.label;
          if (isBusy) {
            const stage = live?.activeStage;
            if (node.busyStage !== stage) {
              node.busyStage = stage;
              node.busyLabel = `${node.label} · ${stageShortLabel(stage)}`;
            }
            text = node.busyLabel;
          }
          ctx.fillText(text, sx, sy + sr + 6);
        }

        ctx.globalAlpha = 1;
      }

      const physicsActive =
        sim.alpha > 0.0015 ||
        ptr.mode === 'node' ||
        ptr.mode === 'pan' ||
        sim.draggedId !== null;
      const cameraMoving =
        sim.targetZoom !== null &&
        sim.targetPanX !== null &&
        sim.targetPanY !== null &&
        (Math.abs(sim.targetPanX - sim.panX) > 0.05 ||
          Math.abs(sim.targetPanY - sim.panY) > 0.05 ||
          Math.abs(sim.targetZoom - sim.zoom) > 0.0005);
      const focusTransitioning =
        Math.abs(focusTarget - sim.focusMix) >= 0.002 || hoverTransitioning;

      if (
        !document.hidden &&
        (physicsActive || cameraMoving || focusTransitioning || hasBusyNodes)
      ) {
        rafRef.current = window.requestAnimationFrame(renderFrame);
      }
    }

    wakeLoop();

    return () => {
      if (rafRef.current !== 0) {
        window.cancelAnimationFrame(rafRef.current);
        rafRef.current = 0;
      }
      wakeLoopRef.current = () => {};
      ctxRef.current = { canvas: null, ctx: null };
      resizeObserver.disconnect();
      viewport.removeEventListener('mousedown', handlePointerDown);
      canvas.removeEventListener('mouseleave', handleMouseLeave);
      viewport.removeEventListener('wheel', handleWheel);
      window.removeEventListener('mousemove', handleWindowMove);
      window.removeEventListener('mouseup', handleWindowUp);
      document.removeEventListener('visibilitychange', handleVisibilityChange);
    };
  }, [computeFitTransform, hasRoot]);

  if (!rootChat) {
    return (
      <div className="right-panel-empty">
        <GitFork size={22} />
        <span>Open or start a chat to view its subagent network.</span>
      </div>
    );
  }

  const hoveredChat = hoveredId ? chatsById.get(hoveredId) ?? null : null;
  const hoveredLive = hoveredId ? liveStreamsByChat[hoveredId] : undefined;
  const hoveredBusy = Boolean(
    hoveredChat && (Boolean(hoveredLive) || hoveredChat.status === 'generating'),
  );
  const hoveredIsRoot = hoveredChat?.id === rootChat.id;
  const hoveredIsSideChat = Boolean(hoveredChat && !hoveredIsRoot && hoveredChat.is_side_chat);
  const hoveredReadOnly = Boolean(
    hoveredChat && !hoveredIsRoot && !hoveredIsSideChat && hoveredChat.read_only,
  );
  const hoveredMsgs = hoveredId ? (msgCountsByNode.get(hoveredId) ?? 0) : 0;

  return (
    <div ref={viewportRef} className="subagent-graph-viewport">
      <canvas ref={canvasRef} className="subagent-graph-canvas" />

      {hoveredChat && (
        <div className="graph-hud-card" aria-hidden="true">
          <div className="graph-hud-top">
            <span
              className={`graph-popover-dot${
                hoveredBusy
                  ? ' busy'
                  : hoveredIsRoot
                    ? ' root'
                    : hoveredReadOnly
                      ? ' ro'
                      : ''
              }`}
            />
            <span className="graph-popover-handle">@{getAgentHandle(hoveredChat)}</span>
            <span className={`graph-popover-status${hoveredBusy ? ' busy' : ''}`}>
              {hoveredBusy
                ? stageShortLabel(hoveredLive?.activeStage)
                : hoveredIsRoot
                  ? 'Root'
                  : 'Ready'}
            </span>
          </div>

          <div className="graph-hud-role">
            {hoveredIsRoot
              ? 'Main orchestrator'
              : hoveredIsSideChat
                ? hoveredChat.title.trim() || 'Side chat (/btw)'
                : hoveredChat.agent_role?.trim() || 'Autonomous subagent'}
          </div>

          <div className="graph-popover-meta">
            <span className="graph-popover-model">{hoveredChat.model || 'no-model'}</span>
            {hoveredChat.reasoning !== 'off' && (
              <span className="graph-popover-badge">{hoveredChat.reasoning}</span>
            )}
            {hoveredReadOnly && (
              <span className="graph-popover-badge ro">
                <Shield size={9} />
                RO
              </span>
            )}
            {hoveredMsgs > 0 && (
              <span className="graph-popover-badge msgs tabular-nums">
                <MessageSquare size={9} />
                {hoveredMsgs}
              </span>
            )}
          </div>
        </div>
      )}

      <div className="graph-controls">
        <span className="graph-zoom-readout tabular-nums">{zoomPct}%</span>
        <button
          type="button"
          className="graph-ctrl-btn"
          onClick={() => adjustZoom(0.84)}
          title="Zoom out"
          aria-label="Zoom out"
        >
          <Minus size={12} />
        </button>
        <button
          type="button"
          className="graph-ctrl-btn"
          onClick={() => adjustZoom(1.19)}
          title="Zoom in"
          aria-label="Zoom in"
        >
          <Plus size={12} />
        </button>
        <button
          type="button"
          className="graph-ctrl-btn"
          onClick={() => {
            userCameraMovedRef.current = false;
            computeFitTransform(true);
          }}
          title="Fit graph"
          aria-label="Fit graph"
        >
          <Maximize size={12} />
        </button>
      </div>
    </div>
  );
});
