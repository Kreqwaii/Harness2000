import hljs from 'highlight.js/lib/core';
import bash from 'highlight.js/lib/languages/bash';
import c from 'highlight.js/lib/languages/c';
import cmake from 'highlight.js/lib/languages/cmake';
import cpp from 'highlight.js/lib/languages/cpp';
import csharp from 'highlight.js/lib/languages/csharp';
import css from 'highlight.js/lib/languages/css';
import diff from 'highlight.js/lib/languages/diff';
import dockerfile from 'highlight.js/lib/languages/dockerfile';
import dos from 'highlight.js/lib/languages/dos';
import go from 'highlight.js/lib/languages/go';
import ini from 'highlight.js/lib/languages/ini';
import java from 'highlight.js/lib/languages/java';
import javascript from 'highlight.js/lib/languages/javascript';
import json from 'highlight.js/lib/languages/json';
import kotlin from 'highlight.js/lib/languages/kotlin';
import less from 'highlight.js/lib/languages/less';
import lua from 'highlight.js/lib/languages/lua';
import makefile from 'highlight.js/lib/languages/makefile';
import markdown from 'highlight.js/lib/languages/markdown';
import php from 'highlight.js/lib/languages/php';
import powershell from 'highlight.js/lib/languages/powershell';
import python from 'highlight.js/lib/languages/python';
import ruby from 'highlight.js/lib/languages/ruby';
import rust from 'highlight.js/lib/languages/rust';
import scss from 'highlight.js/lib/languages/scss';
import sql from 'highlight.js/lib/languages/sql';
import swift from 'highlight.js/lib/languages/swift';
import typescript from 'highlight.js/lib/languages/typescript';
import xml from 'highlight.js/lib/languages/xml';
import yaml from 'highlight.js/lib/languages/yaml';

hljs.registerLanguage('rust', rust);
hljs.registerLanguage('typescript', typescript);
hljs.registerLanguage('javascript', javascript);
hljs.registerLanguage('python', python);
hljs.registerLanguage('json', json);
hljs.registerLanguage('css', css);
hljs.registerLanguage('scss', scss);
hljs.registerLanguage('less', less);
hljs.registerLanguage('xml', xml);
hljs.registerLanguage('sql', sql);
hljs.registerLanguage('bash', bash);
hljs.registerLanguage('powershell', powershell);
hljs.registerLanguage('dos', dos);
hljs.registerLanguage('yaml', yaml);
hljs.registerLanguage('ini', ini);
hljs.registerLanguage('c', c);
hljs.registerLanguage('cpp', cpp);
hljs.registerLanguage('csharp', csharp);
hljs.registerLanguage('go', go);
hljs.registerLanguage('java', java);
hljs.registerLanguage('kotlin', kotlin);
hljs.registerLanguage('swift', swift);
hljs.registerLanguage('lua', lua);
hljs.registerLanguage('php', php);
hljs.registerLanguage('ruby', ruby);
hljs.registerLanguage('diff', diff);
hljs.registerLanguage('dockerfile', dockerfile);
hljs.registerLanguage('makefile', makefile);
hljs.registerLanguage('cmake', cmake);
hljs.registerLanguage('markdown', markdown);

const MAX_HIGHLIGHT_LINES_BYTES = 512 * 1024;
const MAX_HIGHLIGHT_BLOCK_BYTES = 128 * 1024;

const LANGUAGE_ALIASES: Record<string, string> = {
  rs: 'rust',
  ts: 'typescript',
  tsx: 'typescript',
  js: 'javascript',
  jsx: 'javascript',
  mjs: 'javascript',
  cjs: 'javascript',
  py: 'python',
  pyw: 'python',
  html: 'xml',
  htm: 'xml',
  svg: 'xml',
  xml: 'xml',
  sh: 'bash',
  zsh: 'bash',
  shell: 'bash',
  ps1: 'powershell',
  pwsh: 'powershell',
  bat: 'dos',
  cmd: 'dos',
  toml: 'ini',
  env: 'ini',
  cfg: 'ini',
  conf: 'ini',
  yml: 'yaml',
  md: 'markdown',
  mdx: 'markdown',
  cs: 'csharp',
  h: 'c',
  hpp: 'cpp',
  cc: 'cpp',
  cxx: 'cpp',
  kt: 'kotlin',
  rb: 'ruby',
  luau: 'lua',
  jsonc: 'json',
};

const PLAINTEXT_LANGUAGES = new Set(['plaintext', 'text', 'txt', 'plain']);

const SPAN_TAG_RE = /<(\/?)span\b[^>]*>/gi;

export function escapeHtml(text: string): string {
  return text
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');
}

export function resolveHljsLanguage(language?: string | null): string | null {
  if (!language) {
    return null;
  }

  const normalized = language.trim().toLowerCase().replace(/^\./, '');
  if (!normalized || PLAINTEXT_LANGUAGES.has(normalized)) {
    return null;
  }

  const mapped = LANGUAGE_ALIASES[normalized] ?? normalized;
  return hljs.getLanguage(mapped) ? mapped : null;
}

function splitHighlightedHtmlLines(highlightedHtml: string): string[] {
  const rawLines = highlightedHtml.split('\n');
  const openSpanStack: string[] = [];
  const balancedLines: string[] = new Array<string>(rawLines.length);

  for (let i = 0; i < rawLines.length; i += 1) {
    const rawLine = rawLines[i];
    const prefix = openSpanStack.length > 0 ? openSpanStack.join('') : '';

    SPAN_TAG_RE.lastIndex = 0;
    let match: RegExpExecArray | null = SPAN_TAG_RE.exec(rawLine);
    while (match !== null) {
      if (match[1] === '/') {
        if (openSpanStack.length > 0) {
          openSpanStack.pop();
        }
      } else {
        openSpanStack.push(match[0]);
      }
      match = SPAN_TAG_RE.exec(rawLine);
    }

    const suffix = openSpanStack.length > 0 ? '</span>'.repeat(openSpanStack.length) : '';
    balancedLines[i] = `${prefix}${rawLine}${suffix}`;
  }

  return balancedLines;
}

export function highlightCodeLines(code: string, language?: string | null): string[] {
  const normalizedRaw = code.replace(/\r\n/g, '\n').replace(/\r/g, '\n');
  if (normalizedRaw.length === 0) {
    return [];
  }
  const normalized = normalizedRaw.endsWith('\n') ? normalizedRaw.slice(0, -1) : normalizedRaw;
  const lang = resolveHljsLanguage(language);

  if (!lang || normalized.length > MAX_HIGHLIGHT_LINES_BYTES) {
    return normalized.split('\n').map(escapeHtml);
  }

  try {
    const highlighted = hljs.highlight(normalized, {
      language: lang,
      ignoreIllegals: true,
    }).value;
    return splitHighlightedHtmlLines(highlighted);
  } catch {
    return normalized.split('\n').map(escapeHtml);
  }
}

export function highlightCodeBlockHtml(code: string, language?: string | null): string | null {
  if (code.length > MAX_HIGHLIGHT_BLOCK_BYTES) {
    return null;
  }

  const lang = resolveHljsLanguage(language);
  if (!lang) {
    return null;
  }

  try {
    return hljs.highlight(code, {
      language: lang,
      ignoreIllegals: true,
    }).value;
  } catch {
    return null;
  }
}
