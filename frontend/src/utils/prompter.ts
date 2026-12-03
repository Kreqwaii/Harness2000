import type {
  ComposerImage,
  PrompterMessage,
  PrompterModelConfig,
  Provider,
  ReasoningLevel,
  SendMessageImageRequest,
} from '../types';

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

export const PROMPTER_REASONING_OPTIONS: ReadonlyArray<{
  value: ReasoningLevel;
  label: string;
}> = [
  { value: 'off', label: 'Off' },
  { value: 'low', label: 'Low' },
  { value: 'medium', label: 'Medium' },
  { value: 'high', label: 'High' },
  { value: 'max', label: 'Max' },
];

export interface PrompterFallbackConfig {
  providerId: string | null;
  model: string;
  reasoning: ReasoningLevel;
}

export interface EffectivePrompterConfig {
  providerId: string;
  model: string;
  reasoning: ReasoningLevel;
  provider: Provider | null;
  isUsingCustomConfig: boolean;
  hasValidModel: boolean;
}

export function resolveEffectivePrompterConfig(
  providers: ReadonlyArray<Provider>,
  customConfig: PrompterModelConfig | null,
  fallback: PrompterFallbackConfig,
): EffectivePrompterConfig {
  if (customConfig && customConfig.providerId) {
    const matchedProvider =
      providers.find((p) => p.id === customConfig.providerId) ?? null;
    if (matchedProvider) {
      const configuredModel = customConfig.model.trim();
      const effectiveModel =
        configuredModel.length > 0 &&
        (matchedProvider.selected_models.length === 0 ||
          matchedProvider.selected_models.includes(configuredModel))
          ? configuredModel
          : (matchedProvider.selected_models[0] ?? configuredModel);
      return {
        providerId: matchedProvider.id,
        model: effectiveModel,
        reasoning: customConfig.reasoning,
        provider: matchedProvider,
        isUsingCustomConfig: true,
        hasValidModel: effectiveModel.trim().length > 0,
      };
    }
  }

  const fallbackProviderId = fallback.providerId ?? '';
  const fallbackProvider =
    providers.find((p) => p.id === fallbackProviderId) ?? null;
  const fallbackModel =
    fallback.model.trim() || (fallbackProvider?.selected_models[0] ?? '');

  return {
    providerId: fallbackProvider?.id ?? fallbackProviderId,
    model: fallbackModel,
    reasoning: fallback.reasoning,
    provider: fallbackProvider,
    isUsingCustomConfig: false,
    hasValidModel: fallbackProvider !== null && fallbackModel.trim().length > 0,
  };
}

function imageIdentityKey(img: SendMessageImageRequest): string {
  return `${img.filename}\0${img.mime_type}\0${img.data_base64}`;
}

export function extractNewPrompterImages(
  existingMessages: ReadonlyArray<PrompterMessage>,
  composerImages: ReadonlyArray<ComposerImage>,
): SendMessageImageRequest[] {
  if (composerImages.length === 0) return [];

  const seen = new Set<string>();
  for (const msg of existingMessages) {
    if (msg.role !== 'user' || !msg.images) continue;
    for (const img of msg.images) {
      seen.add(imageIdentityKey(img));
    }
  }

  const fresh: SendMessageImageRequest[] = [];
  for (const img of composerImages) {
    if (!img.dataBase64) continue;
    const req: SendMessageImageRequest = {
      filename: img.filename,
      mime_type: img.mimeType,
      data_base64: img.dataBase64,
    };
    const key = imageIdentityKey(req);
    if (!seen.has(key)) {
      seen.add(key);
      fresh.push(req);
    }
  }
  return fresh;
}
