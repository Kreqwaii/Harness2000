export interface OpenFileRequest {
  path: string;
  lineStart?: number | null;
  lineEnd?: number | null;
}

const IGNORED_SCHEMES_RE = /^(?:https?|mailto|tel|data|javascript|blob):/i;
const FILE_SCHEME_RE = /^file:\/\/(?:localhost)?\//i;
const FILE_SCHEME_SHORT_RE = /^file:\/\//i;
const WINDOWS_DRIVE_RE = /^[A-Za-z]:[\\/]/;
const WINDOWS_NORMALIZED_DRIVE_RE = /^[A-Za-z]:\//;
const LEADING_SLASH_WINDOWS_DRIVE_RE = /^\/([A-Za-z]:\/)/;
const EXTENDED_PREFIX_RE = /^\/\/\?\//;

const EXTENSIONLESS_FILENAMES = new Set([
  'dockerfile',
  'makefile',
  'gnumakefile',
  'cmakelists.txt',
  'justfile',
  'procfile',
  'gemfile',
  'rakefile',
  'vagrantfile',
  'license',
  'readme',
  'changelog',
  'authors',
  'contributors',
  'notice',
  'copying',
]);

function safeDecodeURIComponent(value: string): string {
  try {
    return decodeURIComponent(value);
  } catch {
    return value;
  }
}

function stripTrailingSlashes(path: string): string {
  if (path === '/' || /^[A-Za-z]:\/$/.test(path)) {
    return path;
  }
  let result = path;
  while (result.length > 1 && result.endsWith('/')) {
    if (/^[A-Za-z]:\/$/.test(result)) {
      break;
    }
    result = result.slice(0, -1);
  }
  return result;
}

export function normalizeFilePathKey(rawPath: string): string {
  let cleaned = rawPath.trim();
  if (!cleaned) {
    return '';
  }

  if (FILE_SCHEME_RE.test(cleaned)) {
    cleaned = cleaned.replace(FILE_SCHEME_RE, '/');
  } else if (FILE_SCHEME_SHORT_RE.test(cleaned)) {
    cleaned = cleaned.replace(FILE_SCHEME_SHORT_RE, '');
  }

  cleaned = safeDecodeURIComponent(cleaned);
  cleaned = cleaned.replace(/\\/g, '/');
  cleaned = cleaned.replace(EXTENDED_PREFIX_RE, '');

  if (LEADING_SLASH_WINDOWS_DRIVE_RE.test(cleaned)) {
    cleaned = cleaned.slice(1);
  }

  cleaned = stripTrailingSlashes(cleaned);

  if (WINDOWS_NORMALIZED_DRIVE_RE.test(cleaned)) {
    return cleaned.toLowerCase();
  }

  return cleaned;
}

export function makeFileTabId(rawPath: string): string {
  return `file:${normalizeFilePathKey(rawPath)}`;
}

interface ParsedLineRange {
  path: string;
  lineStart: number | null;
  lineEnd: number | null;
}

function parsePositiveInt(raw: string | undefined): number | null {
  if (!raw) {
    return null;
  }
  const parsed = Number.parseInt(raw, 10);
  if (!Number.isFinite(parsed) || parsed < 1) {
    return null;
  }
  return parsed;
}

function extractLineRangeSuffix(input: string): ParsedLineRange {
  let path = input;
  let lineStart: number | null = null;
  let lineEnd: number | null = null;

  // Match hash fragment: #L10-L25, #L10-25, #L10, #10-25, #10
  const hashMatch = /^(.*?)#L?(\d+)(?:-L?(\d+))?$/i.exec(path);
  if (hashMatch) {
    path = hashMatch[1];
    lineStart = parsePositiveInt(hashMatch[2]);
    lineEnd = parsePositiveInt(hashMatch[3]);
  } else {
    // Match colon line range at end: :10-25 or :10 (avoiding bare Windows drive prefix like C:)
    const colonMatch = /^(.*):(\d+)(?:-(\d+))?$/.exec(path);
    if (colonMatch && colonMatch[1].length > 1) {
      path = colonMatch[1];
      lineStart = parsePositiveInt(colonMatch[2]);
      lineEnd = parsePositiveInt(colonMatch[3]);
    }
  }

  if (lineStart !== null && lineEnd !== null && lineStart > lineEnd) {
    const tmp = lineStart;
    lineStart = lineEnd;
    lineEnd = tmp;
  }

  return { path, lineStart, lineEnd };
}

function looksLikeRelativeFilePath(candidate: string): boolean {
  if (!candidate) {
    return false;
  }

  // Reject explicit URI schemes (e.g. vscode:, ftp://, custom+scheme:foo)
  if (/^[A-Za-z][A-Za-z0-9+.-]+:/.test(candidate)) {
    return false;
  }

  // Contains a directory separator
  if (candidate.includes('/') || candidate.includes('\\')) {
    return true;
  }

  // Known extensionless filenames or dotfiles like .gitignore / .env
  const lower = candidate.toLowerCase();
  if (EXTENSIONLESS_FILENAMES.has(lower)) {
    return true;
  }
  if (/^\.[A-Za-z0-9][A-Za-z0-9._-]*$/.test(candidate)) {
    return true;
  }

  // Filename with an extension (e.g. mod.rs, App.tsx, Cargo.toml)
  return /^[^/\\]+\.[A-Za-z0-9][A-Za-z0-9_-]{0,15}$/.test(candidate);
}

export function parseFileLinkHref(rawHref: string): OpenFileRequest | null {
  const trimmed = rawHref.trim();
  if (!trimmed || trimmed.startsWith('#')) {
    return null;
  }

  if (IGNORED_SCHEMES_RE.test(trimmed)) {
    return null;
  }

  // 1) file:// URI
  if (FILE_SCHEME_RE.test(trimmed) || FILE_SCHEME_SHORT_RE.test(trimmed)) {
    let withoutScheme = FILE_SCHEME_RE.test(trimmed)
      ? trimmed.replace(FILE_SCHEME_RE, '/')
      : trimmed.replace(FILE_SCHEME_SHORT_RE, '');

    const { path: rawPath, lineStart, lineEnd } = extractLineRangeSuffix(withoutScheme);
    withoutScheme = safeDecodeURIComponent(rawPath);

    if (LEADING_SLASH_WINDOWS_DRIVE_RE.test(withoutScheme)) {
      withoutScheme = withoutScheme.slice(1);
    }

    if (!withoutScheme) {
      return null;
    }

    return {
      path: withoutScheme,
      lineStart,
      lineEnd,
    };
  }

  // 2) Absolute Windows path (e.g. C:\foo\bar.ts:10-20 or C:/foo/bar.ts#L10)
  if (WINDOWS_DRIVE_RE.test(trimmed)) {
    const { path: rawPath, lineStart, lineEnd } = extractLineRangeSuffix(trimmed);
    const decoded = safeDecodeURIComponent(rawPath);
    if (!decoded) {
      return null;
    }

    return {
      path: decoded,
      lineStart,
      lineEnd,
    };
  }

  // 3) Relative local file path
  const { path: rawPath, lineStart, lineEnd } = extractLineRangeSuffix(trimmed);
  const decoded = safeDecodeURIComponent(rawPath);
  if (!looksLikeRelativeFilePath(decoded)) {
    return null;
  }

  return {
    path: decoded,
    lineStart,
    lineEnd,
  };
}

function normalizeDisplayPath(rawPath: string): string {
  let cleaned = rawPath.trim().replace(/\\/g, '/').replace(EXTENDED_PREFIX_RE, '');
  if (LEADING_SLASH_WINDOWS_DRIVE_RE.test(cleaned)) {
    cleaned = cleaned.slice(1);
  }
  return stripTrailingSlashes(cleaned);
}

export function splitFilePath(
  fullPath: string,
  projectPath?: string | null,
): { fileName: string; directory: string; displayPath: string } {
  const normalizedFull = normalizeDisplayPath(fullPath);
  const lastSlash = normalizedFull.lastIndexOf('/');
  const fileName = lastSlash >= 0 ? normalizedFull.slice(lastSlash + 1) : normalizedFull;
  const fullDirectory =
    lastSlash > 0
      ? normalizedFull.slice(0, lastSlash)
      : lastSlash === 0
        ? '/'
        : '';

  if (projectPath && projectPath.trim()) {
    const normalizedProject = normalizeDisplayPath(projectPath);
    if (normalizedProject) {
      const isWindows =
        WINDOWS_NORMALIZED_DRIVE_RE.test(normalizedFull) ||
        WINDOWS_NORMALIZED_DRIVE_RE.test(normalizedProject);
      const comparableFull = isWindows ? normalizedFull.toLowerCase() : normalizedFull;
      const comparableProject = isWindows ? normalizedProject.toLowerCase() : normalizedProject;
      const projectPrefix = comparableProject.endsWith('/')
        ? comparableProject
        : `${comparableProject}/`;

      if (comparableFull.startsWith(projectPrefix)) {
        const relativePath = normalizedFull.slice(projectPrefix.length);
        const relLastSlash = relativePath.lastIndexOf('/');
        const relativeDir = relLastSlash >= 0 ? relativePath.slice(0, relLastSlash) : '';
        return {
          fileName,
          directory: relativeDir,
          displayPath: relativePath,
        };
      }
    }
  }

  return {
    fileName,
    directory: fullDirectory,
    displayPath: normalizedFull,
  };
}

export function formatByteSize(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) {
    return '0 B';
  }
  if (bytes < 1024) {
    return `${Math.round(bytes)} B`;
  }

  const units = ['KB', 'MB', 'GB'] as const;
  let value = bytes / 1024;
  let unitIndex = 0;

  while (value >= 1024 && unitIndex < units.length - 1) {
    value /= 1024;
    unitIndex += 1;
  }

  const formatted = value >= 100 ? value.toFixed(0) : value.toFixed(1).replace(/\.0$/, '');
  return `${formatted} ${units[unitIndex]}`;
}

const HTML_EXTENSION_RE = /\.html?$/i;

export function isHtmlFilePath(rawPath: string): boolean {
  const cleaned = rawPath.trim().split(/[?#]/, 1)[0] ?? '';
  return HTML_EXTENSION_RE.test(cleaned);
}

export function buildFilePreviewUrl(
  absPath: string,
  options?: { root?: string | null; rev?: number | null },
): string {
  let normalized = absPath.trim().replace(/\\/g, '/').replace(EXTENDED_PREFIX_RE, '');
  if (LEADING_SLASH_WINDOWS_DRIVE_RE.test(normalized)) {
    normalized = normalized.slice(1);
  }

  const isUnc = normalized.startsWith('//');
  const body = isUnc ? normalized.slice(2).replace(/^\/+/, '') : normalized.replace(/^\/+/, '');
  const segments: string[] = isUnc ? ['unc'] : [];

  const parts = body.split('/');
  for (let i = 0; i < parts.length; i += 1) {
    const seg = parts[i];
    if (!seg) continue;
    const isDrive = !isUnc && i === 0 && /^[A-Za-z]:$/.test(seg);
    segments.push(isDrive ? seg : encodeURIComponent(seg));
  }

  const base = `/api/files/preview/${segments.join('/')}`;
  const params = new URLSearchParams();
  if (options?.root && options.root.trim()) {
    params.set('root', options.root.trim());
  }
  if (options?.rev != null && options.rev > 0) {
    params.set('_h2k_rev', String(options.rev));
  }
  const qs = params.toString();
  return qs ? `${base}?${qs}` : base;
}

export function computeHtmlAssetRevision(
  htmlPath: string,
  fileRevisionByPath: Record<string, number>,
  projectPath?: string | null,
): number {
  const htmlKey = normalizeFilePathKey(htmlPath);
  const lastSlash = htmlKey.lastIndexOf('/');
  const dirPrefix = lastSlash >= 0 ? htmlKey.slice(0, lastSlash + 1) : '';

  let projPrefix = '';
  if (projectPath && projectPath.trim()) {
    const projKey = normalizeFilePathKey(projectPath);
    if (projKey) {
      projPrefix = projKey.endsWith('/') ? projKey : `${projKey}/`;
    }
  }

  const watchPrefix =
    projPrefix && (!dirPrefix || htmlKey.startsWith(projPrefix)) ? projPrefix : dirPrefix;
  if (!watchPrefix) {
    return 0;
  }

  let total = 0;
  for (const [key, rev] of Object.entries(fileRevisionByPath)) {
    if (key !== htmlKey && key.startsWith(watchPrefix)) {
      total += rev;
    }
  }
  return total;
}
