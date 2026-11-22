/**
 * Strict localhost URL validation and formatting utilities for the embedded Browser tab.
 */

const EXPLICIT_HTTP_SCHEME_RE = /^https?:\/\//i;
const SCHEMELESS_LOCALHOST_RE = /^(?:localhost|127\.0\.0\.1)(?:$|[:/?#])/i;
const DIGITS_ONLY_RE = /^\d+$/;

/**
 * Parses and normalizes a localhost URL (`localhost` or `127.0.0.1` only).
 *
 * Accepts explicit `http://` or `https://` URLs as well as scheme-less strings
 * starting strictly with `localhost` or `127.0.0.1` (defaulting to `http://`).
 * Rejects bare port numbers, paths, external domains, subdomain spoofs,
 * non-http(s) schemes, credentials, and invalid ports (including port 0).
 */
export function parseLocalhostUrl(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;

  let candidate: string;
  if (EXPLICIT_HTTP_SCHEME_RE.test(trimmed)) {
    candidate = trimmed;
  } else if (SCHEMELESS_LOCALHOST_RE.test(trimmed)) {
    candidate = `http://${trimmed}`;
  } else {
    return null;
  }

  const schemeEnd = candidate.indexOf('://');
  if (schemeEnd === -1) return null;

  const afterScheme = candidate.slice(schemeEnd + 3);
  const authority = afterScheme.split(/[/?#\\]/, 1)[0];
  if (!authority || authority.includes('@')) return null;

  const colonIdx = authority.indexOf(':');
  const rawHost = (colonIdx === -1 ? authority : authority.slice(0, colonIdx)).toLowerCase();
  if (rawHost !== 'localhost' && rawHost !== '127.0.0.1') {
    return null;
  }

  if (colonIdx !== -1) {
    const rawPort = authority.slice(colonIdx + 1);
    if (!DIGITS_ONLY_RE.test(rawPort)) return null;
    const portNum = Number(rawPort);
    if (!Number.isInteger(portNum) || portNum < 1 || portNum > 65535) {
      return null;
    }
  }

  let parsed: URL;
  try {
    parsed = new URL(candidate);
  } catch {
    return null;
  }

  if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
    return null;
  }

  const host = parsed.hostname.toLowerCase();
  if (host !== 'localhost' && host !== '127.0.0.1') {
    return null;
  }

  if (parsed.username || parsed.password) {
    return null;
  }

  if (parsed.port !== '') {
    const portNum = Number(parsed.port);
    if (!Number.isInteger(portNum) || portNum < 1 || portNum > 65535) {
      return null;
    }
  }

  return parsed.href;
}

/**
 * Returns true only for explicit `http://` or `https://` localhost URLs.
 *
 * Requiring an explicit scheme prevents relative Markdown links such as
 * `[docs](localhost)` from being intercepted as browser tabs, while explicit
 * links like `[app](http://localhost:3000)` and autolinks `http://127.0.0.1:8000`
 * match cleanly.
 */
export function isLocalhostUrl(raw: string): boolean {
  const trimmed = raw.trim();
  if (!EXPLICIT_HTTP_SCHEME_RE.test(trimmed)) return false;
  return parseLocalhostUrl(trimmed) !== null;
}

/**
 * Builds the iframe `src` URL for a localhost target.
 * Direct access is used locally; remote sessions route through the backend proxy.
 */
export function buildBrowserFrameUrl(targetUrl: string, isRemote: boolean): string {
  const normalized = parseLocalhostUrl(targetUrl);
  if (!normalized) return '';
  if (!isRemote) return normalized;

  const parsed = new URL(normalized);
  const scheme = parsed.protocol.slice(0, -1);
  const host = parsed.hostname.toLowerCase();
  const port = parsed.port || (scheme === 'https' ? '443' : '80');
  const pathname = parsed.pathname || '/';
  return `/api/browser/proxy/${scheme}/${host}/${port}${pathname}${parsed.search}${parsed.hash}`;
}

/**
 * Formats a concise label for a browser tab (e.g. `localhost:3000/app` or `Browser`).
 */
export function formatBrowserTabLabel(url: string): string {
  if (!url.trim()) return 'Browser';
  const normalized = parseLocalhostUrl(url);
  if (!normalized) return 'Browser';

  const parsed = new URL(normalized);
  const hostPort = parsed.port ? `${parsed.hostname}:${parsed.port}` : parsed.hostname;
  const cleanPath =
    parsed.pathname && parsed.pathname !== '/' ? parsed.pathname.replace(/\/+$/, '') : '';
  return cleanPath ? `${hostPort}${cleanPath}` : hostPort;
}

/**
 * Generates a unique right-panel tab ID for a browser tab.
 */
export function makeBrowserTabId(): string {
  return (
    'browser:' +
    (typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function'
      ? crypto.randomUUID()
      : `${Date.now()}-${Math.random().toString(36).slice(2, 10)}`)
  );
}
