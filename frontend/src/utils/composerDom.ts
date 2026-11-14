import type { ComposerSegment } from '../types';
import { formatQuotePreview, normalizeComposerSegments } from './segments';

export interface LogicalSelection {
  start: number;
  end: number;
  anchor: number;
  focus: number;
}

const SVG_NS = 'http://www.w3.org/2000/svg';

function createQuoteMarkSvg(): SVGSVGElement {
  const svg = document.createElementNS(SVG_NS, 'svg');
  svg.setAttribute('viewBox', '0 0 16 16');
  svg.setAttribute('width', '12');
  svg.setAttribute('height', '12');
  svg.setAttribute('fill', 'currentColor');
  svg.setAttribute('aria-hidden', 'true');

  const path = document.createElementNS(SVG_NS, 'path');
  path.setAttribute(
    'd',
    'M6.2 3.2C4 4.4 2.7 6.4 2.7 8.9c0 2.1 1.3 3.6 3.1 3.6 1.5 0 2.7-1.1 2.7-2.6 0-1.4-1-2.5-2.4-2.5-.3 0-.6.1-.9.2.3-1.4 1.2-2.6 2.5-3.4L6.2 3.2zm6.4 0c-2.2 1.2-3.5 3.2-3.5 5.7 0 2.1 1.3 3.6 3.1 3.6 1.5 0 2.7-1.1 2.7-2.6 0-1.4-1-2.5-2.4-2.5-.3 0-.6.1-.9.2.3-1.4 1.2-2.6 2.5-3.4l-1.5-1z',
  );
  svg.appendChild(path);
  return svg;
}

function createCloseIconSvg(): SVGSVGElement {
  const svg = document.createElementNS(SVG_NS, 'svg');
  svg.setAttribute('viewBox', '0 0 12 12');
  svg.setAttribute('width', '10');
  svg.setAttribute('height', '10');
  svg.setAttribute('fill', 'none');
  svg.setAttribute('stroke', 'currentColor');
  svg.setAttribute('stroke-width', '1.8');
  svg.setAttribute('stroke-linecap', 'round');
  svg.setAttribute('aria-hidden', 'true');

  const line1 = document.createElementNS(SVG_NS, 'path');
  line1.setAttribute('d', 'M2.5 2.5l7 7M9.5 2.5l-7 7');
  svg.appendChild(line1);
  return svg;
}

function createQuoteChipElement(id: string, text: string): HTMLSpanElement {
  const chip = document.createElement('span');
  chip.className = 'composer-quote-chip';
  chip.contentEditable = 'false';
  chip.dataset.quoteId = id;
  chip.dataset.quoteText = text;
  chip.title = text;

  const icon = document.createElement('span');
  icon.className = 'composer-quote-icon';
  icon.setAttribute('aria-hidden', 'true');
  icon.appendChild(createQuoteMarkSvg());

  const label = document.createElement('span');
  label.className = 'composer-quote-label';
  label.textContent = formatQuotePreview(text);

  const removeBtn = document.createElement('button');
  removeBtn.type = 'button';
  removeBtn.className = 'composer-quote-remove';
  removeBtn.tabIndex = -1;
  removeBtn.dataset.quoteRemove = id;
  removeBtn.setAttribute('aria-label', 'Remove quote');
  removeBtn.title = 'Remove quote';
  removeBtn.appendChild(createCloseIconSvg());

  chip.append(icon, label, removeBtn);
  return chip;
}

function isSentinelBr(el: HTMLElement): boolean {
  return el.tagName === 'BR' && el.dataset.sentinel === 'true';
}

function isEmptyEditorPlaceholderBr(editor: HTMLElement, el: HTMLElement): boolean {
  if (
    el.tagName !== 'BR' ||
    el.dataset.newline === 'true' ||
    el.dataset.sentinel === 'true' ||
    editor.lastChild !== el
  ) {
    return false;
  }
  let prev = el.previousSibling;
  while (prev && prev.nodeType === Node.TEXT_NODE && (prev.nodeValue ?? '').length === 0) {
    prev = prev.previousSibling;
  }
  if (!prev) {
    return true;
  }
  if (prev.nodeType === Node.ELEMENT_NODE) {
    const prevEl = prev as HTMLElement;
    return prevEl.tagName === 'BR' || Boolean(prevEl.dataset.quoteId);
  }
  return false;
}

function isBlockElement(el: HTMLElement): boolean {
  return el.tagName === 'DIV' || el.tagName === 'P' || el.tagName === 'LI';
}

function collectSegmentsFromNode(
  editor: HTMLElement,
  node: Node,
  out: ComposerSegment[],
): void {
  if (node.nodeType === Node.TEXT_NODE) {
    const data = node.nodeValue ?? '';
    if (data.length > 0) {
      out.push({ type: 'text', text: data });
    }
    return;
  }

  if (node.nodeType !== Node.ELEMENT_NODE) {
    return;
  }

  const el = node as HTMLElement;
  const quoteId = el.dataset.quoteId;
  if (quoteId) {
    const quoteText = el.dataset.quoteText ?? el.textContent ?? '';
    out.push({ type: 'quote', id: quoteId, text: quoteText });
    return;
  }

  if (el.tagName === 'BR') {
    if (isSentinelBr(el) || isEmptyEditorPlaceholderBr(editor, el)) {
      return;
    }
    out.push({ type: 'text', text: '\n' });
    return;
  }

  if (isBlockElement(el) && out.length > 0) {
    const last = out[out.length - 1];
    if (last.type !== 'text' || !last.text.endsWith('\n')) {
      out.push({ type: 'text', text: '\n' });
    }
  }

  for (let i = 0; i < el.childNodes.length; i += 1) {
    collectSegmentsFromNode(editor, el.childNodes[i], out);
  }
}

export function readSegmentsFromEditor(editor: HTMLElement): ComposerSegment[] {
  const raw: ComposerSegment[] = [];
  for (let i = 0; i < editor.childNodes.length; i += 1) {
    collectSegmentsFromNode(editor, editor.childNodes[i], raw);
  }
  return normalizeComposerSegments(raw);
}

export function syncEditorDom(
  editor: HTMLElement,
  segments: ReadonlyArray<ComposerSegment>,
): void {
  const fragment = document.createDocumentFragment();
  let endsWithNewline = false;
  let endsWithQuote = false;

  for (const seg of segments) {
    if (seg.type === 'quote') {
      fragment.appendChild(createQuoteChipElement(seg.id, seg.text));
      endsWithNewline = false;
      endsWithQuote = true;
      continue;
    }

    const lines = seg.text.split('\n');
    for (let i = 0; i < lines.length; i += 1) {
      if (i > 0) {
        const br = document.createElement('br');
        br.dataset.newline = 'true';
        fragment.appendChild(br);
      }
      if (lines[i].length > 0) {
        fragment.appendChild(document.createTextNode(lines[i]));
      }
    }
    endsWithNewline = seg.text.endsWith('\n');
    endsWithQuote = false;
  }

  if (endsWithNewline || endsWithQuote) {
    const sentinel = document.createElement('br');
    sentinel.dataset.sentinel = 'true';
    fragment.appendChild(sentinel);
  }

  editor.replaceChildren(fragment);
}

function getNodeLogicalLength(editor: HTMLElement, node: Node): number {
  if (node.nodeType === Node.TEXT_NODE) {
    return (node.nodeValue ?? '').length;
  }
  if (node.nodeType !== Node.ELEMENT_NODE) {
    return 0;
  }
  const el = node as HTMLElement;
  if (el.dataset.quoteId) {
    return 1;
  }
  if (el.tagName === 'BR') {
    return isSentinelBr(el) || isEmptyEditorPlaceholderBr(editor, el) ? 0 : 1;
  }
  let total = 0;
  for (let i = 0; i < el.childNodes.length; i += 1) {
    total += getNodeLogicalLength(editor, el.childNodes[i]);
  }
  return total;
}

interface LogicalCursor {
  pos: number;
  hasContentBefore: boolean;
  endsWithNewline: boolean;
}

function advanceLogicalCursor(
  editor: HTMLElement,
  node: Node,
  cursor: LogicalCursor,
): void {
  if (node.nodeType === Node.TEXT_NODE) {
    const value = node.nodeValue ?? '';
    if (value.length > 0) {
      cursor.pos += value.length;
      cursor.hasContentBefore = true;
      cursor.endsWithNewline = value.endsWith('\n');
    }
    return;
  }

  if (node.nodeType !== Node.ELEMENT_NODE) {
    return;
  }

  const el = node as HTMLElement;
  if (el.dataset.quoteId) {
    cursor.pos += 1;
    cursor.hasContentBefore = true;
    cursor.endsWithNewline = false;
    return;
  }

  if (el.tagName === 'BR') {
    if (!isSentinelBr(el) && !isEmptyEditorPlaceholderBr(editor, el)) {
      cursor.pos += 1;
      cursor.hasContentBefore = true;
      cursor.endsWithNewline = true;
    }
    return;
  }

  if (el !== editor && isBlockElement(el) && cursor.hasContentBefore && !cursor.endsWithNewline) {
    cursor.pos += 1;
    cursor.hasContentBefore = true;
    cursor.endsWithNewline = true;
  }

  for (let i = 0; i < el.childNodes.length; i += 1) {
    advanceLogicalCursor(editor, el.childNodes[i], cursor);
  }
}

function resolveDomPointToLogical(
  editor: HTMLElement,
  container: Node,
  targetNode: Node,
  targetOffset: number,
  cursor: LogicalCursor,
): number | null {
  if (container.nodeType === Node.TEXT_NODE) {
    const value = container.nodeValue ?? '';
    if (container === targetNode) {
      return cursor.pos + Math.min(targetOffset, value.length);
    }
    if (value.length > 0) {
      cursor.pos += value.length;
      cursor.hasContentBefore = true;
      cursor.endsWithNewline = value.endsWith('\n');
    }
    return null;
  }

  if (container.nodeType !== Node.ELEMENT_NODE) {
    return null;
  }

  const el = container as HTMLElement;
  if (el !== editor && el.dataset.quoteId) {
    if (el === targetNode) {
      return targetOffset === 0 ? cursor.pos : cursor.pos + 1;
    }
    if (el.contains(targetNode)) {
      return cursor.pos + 1;
    }
    cursor.pos += 1;
    cursor.hasContentBefore = true;
    cursor.endsWithNewline = false;
    return null;
  }

  if (el.tagName === 'BR') {
    if (el === targetNode) {
      return cursor.pos;
    }
    if (!isSentinelBr(el) && !isEmptyEditorPlaceholderBr(editor, el)) {
      cursor.pos += 1;
      cursor.hasContentBefore = true;
      cursor.endsWithNewline = true;
    }
    return null;
  }

  if (el !== editor && isBlockElement(el) && cursor.hasContentBefore && !cursor.endsWithNewline) {
    cursor.pos += 1;
    cursor.hasContentBefore = true;
    cursor.endsWithNewline = true;
  }

  if (el === targetNode) {
    const limit = Math.min(targetOffset, el.childNodes.length);
    for (let i = 0; i < limit; i += 1) {
      advanceLogicalCursor(editor, el.childNodes[i], cursor);
    }
    return cursor.pos;
  }

  for (let i = 0; i < el.childNodes.length; i += 1) {
    const child = el.childNodes[i];
    const resolved = resolveDomPointToLogical(editor, child, targetNode, targetOffset, cursor);
    if (resolved !== null) {
      return resolved;
    }
  }

  return null;
}

export function readLogicalSelectionFromEditor(
  editor: HTMLElement,
): LogicalSelection | null {
  const sel = window.getSelection();
  if (!sel || sel.rangeCount === 0 || !sel.anchorNode || !sel.focusNode) {
    return null;
  }
  if (!editor.contains(sel.anchorNode) || !editor.contains(sel.focusNode)) {
    return null;
  }

  const anchor =
    resolveDomPointToLogical(editor, editor, sel.anchorNode, sel.anchorOffset, {
      pos: 0,
      hasContentBefore: false,
      endsWithNewline: false,
    }) ?? 0;
  const focus =
    resolveDomPointToLogical(editor, editor, sel.focusNode, sel.focusOffset, {
      pos: 0,
      hasContentBefore: false,
      endsWithNewline: false,
    }) ?? anchor;

  return {
    start: Math.min(anchor, focus),
    end: Math.max(anchor, focus),
    anchor,
    focus,
  };
}

function mapLogicalOffsetToDomPoint(
  editor: HTMLElement,
  targetOffset: number,
): { node: Node; offset: number } {
  let pos = 0;
  let sentinelIndex = -1;

  for (let i = 0; i < editor.childNodes.length; i += 1) {
    const child = editor.childNodes[i];

    if (child.nodeType === Node.ELEMENT_NODE && isSentinelBr(child as HTMLElement)) {
      sentinelIndex = i;
      if (targetOffset <= pos) {
        return { node: editor, offset: i };
      }
      continue;
    }

    if (child.nodeType === Node.TEXT_NODE) {
      const len = (child.nodeValue ?? '').length;
      if (targetOffset >= pos && targetOffset <= pos + len) {
        return { node: child, offset: targetOffset - pos };
      }
      pos += len;
      continue;
    }

    const len = getNodeLogicalLength(editor, child);
    if (targetOffset <= pos) {
      return { node: editor, offset: i };
    }
    if (targetOffset === pos + len) {
      const next = editor.childNodes[i + 1];
      if (next && next.nodeType === Node.TEXT_NODE) {
        return { node: next, offset: 0 };
      }
      return { node: editor, offset: i + 1 };
    }
    pos += len;
  }

  return {
    node: editor,
    offset: sentinelIndex !== -1 ? sentinelIndex : editor.childNodes.length,
  };
}

export function writeLogicalSelectionToEditor(
  editor: HTMLElement,
  anchorLogical: number,
  focusLogical: number = anchorLogical,
): void {
  const sel = window.getSelection();
  if (!sel) return;

  const anchorPt = mapLogicalOffsetToDomPoint(editor, Math.max(0, anchorLogical));
  const focusPt = mapLogicalOffsetToDomPoint(editor, Math.max(0, focusLogical));
  sel.setBaseAndExtent(anchorPt.node, anchorPt.offset, focusPt.node, focusPt.offset);
}
