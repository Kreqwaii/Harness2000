import type { ComposerSegment, MessageSegment } from '../types';

export function createQuoteId(): string {
  if (typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function') {
    return crypto.randomUUID();
  }
  return `quote_${Date.now()}_${Math.random().toString(36).slice(2, 9)}`;
}

export function normalizeQuotedText(raw: string): string {
  return raw.replace(/\r\n/g, '\n').trim();
}

export function formatQuotePreview(text: string): string {
  return text.replace(/\s+/g, ' ').trim();
}

export function normalizeComposerSegments(
  segments: ReadonlyArray<ComposerSegment>,
): ComposerSegment[] {
  const out: ComposerSegment[] = [];
  for (const seg of segments) {
    if (seg.type === 'text') {
      const normalized = seg.text.replace(/\r\n/g, '\n');
      if (normalized.length === 0) continue;
      const last = out[out.length - 1];
      if (last && last.type === 'text') {
        out[out.length - 1] = { type: 'text', text: last.text + normalized };
      } else {
        out.push({ type: 'text', text: normalized });
      }
      continue;
    }

    const cleanedQuote = normalizeQuotedText(seg.text);
    if (cleanedQuote.length === 0) continue;
    out.push({
      type: 'quote',
      id: seg.id || createQuoteId(),
      text: cleanedQuote,
    });
  }
  return out;
}

export function areComposerSegmentsEqual(
  a: ReadonlyArray<ComposerSegment>,
  b: ReadonlyArray<ComposerSegment>,
): boolean {
  if (a === b) return true;
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i += 1) {
    const left = a[i];
    const right = b[i];
    if (left.type !== right.type || left.text !== right.text) {
      return false;
    }
    if (left.type === 'quote' && right.type === 'quote' && left.id !== right.id) {
      return false;
    }
  }
  return true;
}

export function hasComposerVisualContent(segments: ReadonlyArray<ComposerSegment>): boolean {
  return segments.some((seg) => seg.type === 'quote' || seg.text.length > 0);
}

export function hasSendableDraftContent(segments: ReadonlyArray<ComposerSegment>): boolean {
  return segments.some((seg) =>
    seg.type === 'quote' ? seg.text.trim().length > 0 : seg.text.trim().length > 0,
  );
}

const BTW_PREFIX_RE = /^\s*\/(?:btw|bytheway)(?:[ \t]+|\r?\n|$)/i;

export function extractBtwCommandSegments(
  segments: ReadonlyArray<ComposerSegment>,
): { matched: boolean; remaining: ComposerSegment[] } {
  const normalized = normalizeComposerSegments(segments);
  if (normalized.length === 0) {
    return { matched: false, remaining: [] };
  }

  // Match `/btw ...` either at segment 0 or on the first text segment immediately following leading quotes.
  let targetIdx = -1;
  for (let i = 0; i < normalized.length; i += 1) {
    const seg = normalized[i];
    if (seg.type === 'quote') continue;
    if (seg.text.trim().length === 0) continue;
    if (BTW_PREFIX_RE.test(seg.text)) {
      targetIdx = i;
    }
    break;
  }

  if (targetIdx === -1) {
    return { matched: false, remaining: normalized };
  }

  const next: ComposerSegment[] = [];
  for (let i = 0; i < normalized.length; i += 1) {
    if (i === targetIdx) {
      const seg = normalized[i];
      if (seg.type === 'text') {
        const stripped = seg.text.replace(BTW_PREFIX_RE, '');
        if (stripped.length > 0) {
          next.push({ type: 'text', text: stripped });
        }
      }
      continue;
    }
    next.push(normalized[i]);
  }

  return {
    matched: true,
    remaining: normalizeComposerSegments(next),
  };
}

export const COMPACT_PREFIX_RE = /^\s*\/compact(?:[ \t]+|\r?\n|$)/i;

export function extractCompactCommandSegments(
  segments: ReadonlyArray<MessageSegment | ComposerSegment>,
): { matched: true; focus: string } | { matched: false } {
  let firstNonEmptyIdx = -1;
  for (let i = 0; i < segments.length; i += 1) {
    const seg = segments[i];
    if (seg.text.trim().length === 0) continue;
    firstNonEmptyIdx = i;
    break;
  }

  if (firstNonEmptyIdx === -1) {
    return { matched: false };
  }

  const firstSeg = segments[firstNonEmptyIdx];
  if (firstSeg.type !== 'text' || !COMPACT_PREFIX_RE.test(firstSeg.text)) {
    return { matched: false };
  }

  const parts: string[] = [firstSeg.text.replace(COMPACT_PREFIX_RE, '')];
  for (let i = firstNonEmptyIdx + 1; i < segments.length; i += 1) {
    parts.push(segments[i].text);
  }

  return {
    matched: true,
    focus: parts.join(' ').trim(),
  };
}

export function getSegmentsLogicalLength(segments: ReadonlyArray<ComposerSegment>): number {
  let len = 0;
  for (const seg of segments) {
    len += seg.type === 'quote' ? 1 : seg.text.length;
  }
  return len;
}

export function getTokenKindBeforeOffset(
  segments: ReadonlyArray<ComposerSegment>,
  offset: number,
): 'quote' | 'text' | null {
  if (offset <= 0) return null;
  let pos = 0;
  for (const seg of segments) {
    const len = seg.type === 'quote' ? 1 : seg.text.length;
    if (offset > pos && offset <= pos + len) {
      return seg.type;
    }
    pos += len;
  }
  return null;
}

export function getTokenKindAfterOffset(
  segments: ReadonlyArray<ComposerSegment>,
  offset: number,
): 'quote' | 'text' | null {
  let pos = 0;
  for (const seg of segments) {
    const len = seg.type === 'quote' ? 1 : seg.text.length;
    if (offset >= pos && offset < pos + len) {
      return seg.type;
    }
    pos += len;
  }
  return null;
}

export function rangeOverlapsQuote(
  segments: ReadonlyArray<ComposerSegment>,
  start: number,
  end: number,
): boolean {
  const lo = Math.min(start, end);
  const hi = Math.max(start, end);
  if (lo === hi) return false;

  let pos = 0;
  for (const seg of segments) {
    const len = seg.type === 'quote' ? 1 : seg.text.length;
    if (seg.type === 'quote' && lo < pos + 1 && hi > pos) {
      return true;
    }
    pos += len;
  }
  return false;
}

export function replaceRangeInSegments(
  segments: ReadonlyArray<ComposerSegment>,
  rawStart: number,
  rawEnd: number,
  inserted: ReadonlyArray<ComposerSegment>,
): { segments: ComposerSegment[]; caretOffset: number } {
  const total = getSegmentsLogicalLength(segments);
  const start = Math.max(0, Math.min(total, Math.min(rawStart, rawEnd)));
  const end = Math.max(start, Math.min(total, Math.max(rawStart, rawEnd)));

  const prefix: ComposerSegment[] = [];
  const suffix: ComposerSegment[] = [];
  let pos = 0;

  for (const seg of segments) {
    if (seg.type === 'quote') {
      const segEnd = pos + 1;
      if (segEnd <= start) {
        prefix.push(seg);
      } else if (pos >= end) {
        suffix.push(seg);
      }
      pos = segEnd;
      continue;
    }

    const segLen = seg.text.length;
    const segEnd = pos + segLen;
    if (start > pos) {
      const take = Math.min(segLen, start - pos);
      if (take > 0) {
        prefix.push({ type: 'text', text: seg.text.slice(0, take) });
      }
    }
    if (end < segEnd) {
      const skip = Math.max(0, end - pos);
      if (skip < segLen) {
        suffix.push({ type: 'text', text: seg.text.slice(skip) });
      }
    }
    pos = segEnd;
  }

  const normalizedInserted = normalizeComposerSegments(inserted);
  const insertedLen = getSegmentsLogicalLength(normalizedInserted);
  return {
    segments: normalizeComposerSegments([...prefix, ...normalizedInserted, ...suffix]),
    caretOffset: start + insertedLen,
  };
}

export function sliceSegments(
  segments: ReadonlyArray<ComposerSegment>,
  rawStart: number,
  rawEnd: number,
): ComposerSegment[] {
  const total = getSegmentsLogicalLength(segments);
  const start = Math.max(0, Math.min(total, Math.min(rawStart, rawEnd)));
  const end = Math.max(start, Math.min(total, Math.max(rawStart, rawEnd)));
  if (start === end) return [];

  const sliced: ComposerSegment[] = [];
  let pos = 0;

  for (const seg of segments) {
    if (seg.type === 'quote') {
      const segEnd = pos + 1;
      if (pos >= start && segEnd <= end) {
        sliced.push({ ...seg });
      }
      pos = segEnd;
      continue;
    }

    const segEnd = pos + seg.text.length;
    if (segEnd > start && pos < end) {
      const localStart = Math.max(0, start - pos);
      const localEnd = Math.min(seg.text.length, end - pos);
      if (localEnd > localStart) {
        sliced.push({ type: 'text', text: seg.text.slice(localStart, localEnd) });
      }
    }
    pos = segEnd;
  }

  return normalizeComposerSegments(sliced);
}

export function removeQuoteById(
  segments: ReadonlyArray<ComposerSegment>,
  quoteId: string,
): ComposerSegment[] {
  return normalizeComposerSegments(
    segments.filter((seg) => !(seg.type === 'quote' && seg.id === quoteId)),
  );
}

export function segmentsToPlainText(
  segments: ReadonlyArray<ComposerSegment | MessageSegment>,
): string {
  return segments
    .filter((seg): seg is { type: 'text'; text: string } => seg.type === 'text')
    .map((seg) => seg.text)
    .join('');
}

export function segmentsToClipboardText(
  segments: ReadonlyArray<ComposerSegment | MessageSegment>,
): string {
  let out = '';
  let endedWithQuote = false;

  for (const seg of segments) {
    if (seg.type === 'text') {
      if (endedWithQuote && seg.text.length > 0 && !/^\s|[.,;:!?)}\]"'»]/.test(seg.text)) {
        out += ' ';
      }
      out += seg.text;
      endedWithQuote = false;
      continue;
    }

    if (out.length > 0 && !/\s$|[(["'«]$/.test(out)) {
      out += ' ';
    }
    if (seg.text.includes('\n')) {
      const quoted = seg.text
        .split('\n')
        .map((line) => (line ? `> ${line}` : '>'))
        .join('\n');
      if (out.length > 0 && !out.endsWith('\n')) {
        out += '\n';
      }
      out += `${quoted}\n`;
    } else {
      out += `"${seg.text}"`;
    }
    endedWithQuote = true;
  }

  return out.trim();
}

export function toWireSegments(segments: ReadonlyArray<ComposerSegment>): MessageSegment[] {
  const normalized = normalizeComposerSegments(segments);
  const hasQuote = normalized.some((seg) => seg.type === 'quote');
  if (!hasQuote) return [];

  const wire: MessageSegment[] = normalized.map((seg) =>
    seg.type === 'quote'
      ? { type: 'quote', text: seg.text }
      : { type: 'text', text: seg.text },
  );

  while (wire.length > 0 && wire[0].type === 'text') {
    const trimmed = wire[0].text.replace(/^\s+/, '');
    if (trimmed.length === 0) {
      wire.shift();
    } else {
      wire[0] = { type: 'text', text: trimmed };
      break;
    }
  }

  while (wire.length > 0 && wire[wire.length - 1].type === 'text') {
    const idx = wire.length - 1;
    const trimmed = wire[idx].text.replace(/\s+$/, '');
    if (trimmed.length === 0) {
      wire.pop();
    } else {
      wire[idx] = { type: 'text', text: trimmed };
      break;
    }
  }

  return wire;
}

export function fromWireSegments(
  wireSegments: ReadonlyArray<MessageSegment> | undefined,
  fallbackText: string,
): ComposerSegment[] {
  if (wireSegments && wireSegments.length > 0) {
    return normalizeComposerSegments(
      wireSegments.map((seg) =>
        seg.type === 'quote'
          ? { type: 'quote', id: createQuoteId(), text: seg.text }
          : { type: 'text', text: seg.text },
      ),
    );
  }
  return fallbackText ? normalizeComposerSegments([{ type: 'text', text: fallbackText }]) : [];
}
