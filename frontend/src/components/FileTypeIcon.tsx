import type { CSSProperties, ReactElement } from 'react';
import {
  Braces,
  Code2,
  Database,
  File,
  FileCode2,
  FileSliders,
  FileText,
  Terminal,
} from 'lucide-react';

export interface FileTypeIconProps {
  fileName: string;
  size?: number;
  className?: string;
}

const ORANGE_COLOR = '#ff9e64';

function extractExtension(fileName: string): string {
  const base = fileName.trim().split(/[\\/]/).pop() ?? '';
  const lower = base.toLowerCase();

  if (!lower) {
    return '';
  }

  if (lower === '.env' || lower.startsWith('.env.')) {
    return 'env';
  }

  const lastDot = lower.lastIndexOf('.');
  if (lastDot <= 0 || lastDot === lower.length - 1) {
    return '';
  }

  return lower.slice(lastDot + 1);
}

function renderMonogramGlyph(label: string, color: string, size: number): ReactElement {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 16 16"
      fill="none"
      xmlns="http://www.w3.org/2000/svg"
      style={{ display: 'block', color }}
    >
      <text
        x="8"
        y="11.6"
        textAnchor="middle"
        fill="currentColor"
        fontSize="9.2"
        fontWeight="700"
        fontFamily="ui-monospace, SFMono-Regular, Menlo, Consolas, monospace"
        letterSpacing="-0.5"
      >
        {label}
      </text>
    </svg>
  );
}

function renderMarkdownGlyph(color: string, size: number): ReactElement {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 16 16"
      fill="none"
      xmlns="http://www.w3.org/2000/svg"
      style={{ display: 'block', color }}
    >
      <path
        d="M1.75 11.75V4.25L4.75 8L7.75 4.25V11.75"
        stroke="currentColor"
        strokeWidth="1.5"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
      <path
        d="M12.25 4.25V11.25M12.25 11.25L10.25 9.25M12.25 11.25L14.25 9.25"
        stroke="currentColor"
        strokeWidth="1.5"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

export function FileTypeIcon({ fileName, size = 14, className }: FileTypeIconProps): ReactElement {
  const ext = extractExtension(fileName);

  const wrapperStyle: CSSProperties = {
    display: 'inline-flex',
    alignItems: 'center',
    justifyContent: 'center',
    width: size,
    height: size,
    flexShrink: 0,
    lineHeight: 1,
  };

  let icon: ReactElement;

  switch (ext) {
    case 'md':
    case 'markdown':
    case 'mdx':
      icon = renderMarkdownGlyph('var(--blue)', size);
      break;
    case 'ts':
    case 'tsx':
      icon = renderMonogramGlyph('TS', 'var(--blue)', size);
      break;
    case 'js':
    case 'jsx':
    case 'mjs':
    case 'cjs':
      icon = renderMonogramGlyph('JS', 'var(--amber)', size);
      break;
    case 'rs':
      icon = renderMonogramGlyph('RS', ORANGE_COLOR, size);
      break;
    case 'py':
    case 'pyw':
      icon = renderMonogramGlyph('PY', 'var(--cyan)', size);
      break;
    case 'sql':
      icon = <Database size={size} strokeWidth={1.75} style={{ color: 'var(--purple)' }} />;
      break;
    case 'json':
    case 'jsonc':
      icon = <Braces size={size} strokeWidth={1.75} style={{ color: 'var(--amber)' }} />;
      break;
    case 'css':
    case 'scss':
    case 'less':
      icon = <FileCode2 size={size} strokeWidth={1.75} style={{ color: 'var(--cyan)' }} />;
      break;
    case 'html':
    case 'htm':
    case 'xml':
    case 'svg':
      icon = <Code2 size={size} strokeWidth={1.75} style={{ color: ORANGE_COLOR }} />;
      break;
    case 'sh':
    case 'bash':
    case 'ps1':
    case 'bat':
    case 'cmd':
      icon = <Terminal size={size} strokeWidth={1.75} style={{ color: 'var(--green)' }} />;
      break;
    case 'yaml':
    case 'yml':
    case 'toml':
    case 'ini':
    case 'env':
    case 'cfg':
      icon = <FileSliders size={size} strokeWidth={1.75} style={{ color: 'var(--purple)' }} />;
      break;
    case 'txt':
    case 'log':
      icon = <FileText size={size} strokeWidth={1.75} style={{ color: 'var(--text-secondary)' }} />;
      break;
    default:
      icon = <File size={size} strokeWidth={1.75} style={{ color: 'var(--text-secondary)' }} />;
      break;
  }

  return (
    <span className={className} style={wrapperStyle} aria-hidden="true">
      {icon}
    </span>
  );
}
