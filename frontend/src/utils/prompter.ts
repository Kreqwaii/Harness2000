import type { PrompterMessage } from '../types';

export interface ParsedPrompterContent {
  leadText: string;
  finalPrompt: string | null;
  isPromptStreaming: boolean;
  trailingText: string;
}

const OPEN_TAG = '<final_prompt>';
const CLOSE_TAG = '</final_prompt>';
const COMPLETE_BLOCK_RE = /<final_prompt>([\s\S]*?)<\/final_prompt>/gi;
const OPEN_TAG_RE = /<final_prompt>/i;
const ANY_PROMPT_TAG_RE = /<\/?final_prompt>/gi;

function stripPartialTrailingTag(text: string, tag: string): string {
  const lastLt = text.lastIndexOf('<');
  if (lastLt === -1) return text;
  const suffix = text.slice(lastLt).toLowerCase();
  if (suffix.length < tag.length && tag.startsWith(suffix)) {
    return text.slice(0, lastLt);
  }
  return text;
}

export function parsePrompterAssistantContent(
  raw: string,
  isStreaming = false,
): ParsedPrompterContent {
  let lastCompleteMatch: RegExpExecArray | null = null;
  COMPLETE_BLOCK_RE.lastIndex = 0;
  let match = COMPLETE_BLOCK_RE.exec(raw);
  while (match !== null) {
    lastCompleteMatch = match;
    match = COMPLETE_BLOCK_RE.exec(raw);
  }

  if (lastCompleteMatch !== null) {
    const startIdx = lastCompleteMatch.index;
    const endIdx = startIdx + lastCompleteMatch[0].length;
    const leadText = raw.slice(0, startIdx).replace(ANY_PROMPT_TAG_RE, '').trim();
    const finalPrompt = (lastCompleteMatch[1] ?? '').trim();
    const trailingText = raw.slice(endIdx).trim();
    return {
      leadText,
      finalPrompt,
      isPromptStreaming: false,
      trailingText,
    };
  }

  const openMatch = OPEN_TAG_RE.exec(raw);
  if (openMatch !== null) {
    const leadText = raw.slice(0, openMatch.index).trim();
    const afterOpen = raw.slice(openMatch.index + openMatch[0].length);
    const body = isStreaming
      ? stripPartialTrailingTag(afterOpen, CLOSE_TAG).trimStart()
      : afterOpen.trim();
    return {
      leadText,
      finalPrompt: body,
      isPromptStreaming: Boolean(isStreaming),
      trailingText: '',
    };
  }

  const cleaned = isStreaming ? stripPartialTrailingTag(raw, OPEN_TAG) : raw;
  return {
    leadText: cleaned.trim(),
    finalPrompt: null,
    isPromptStreaming: false,
    trailingText: '',
  };
}

export function getLatestFinalPrompt(
  messages: ReadonlyArray<PrompterMessage>,
): string | null {
  for (let i = messages.length - 1; i >= 0; i -= 1) {
    const msg = messages[i];
    if (msg.role !== 'assistant') continue;
    if (msg.isStreaming) return null;
    const parsed = parsePrompterAssistantContent(msg.content, false);
    return parsed.finalPrompt && parsed.finalPrompt.length > 0 ? parsed.finalPrompt : null;
  }
  return null;
}
