import { createLogger, defineConfig } from 'vite';
import type { LogErrorOptions, Plugin } from 'vite';
import react from '@vitejs/plugin-react';

const BACKEND_PORT = Number(process.env.HARNESS_BACKEND_PORT) || 8377;

const TRANSIENT_PROXY_ERROR_CODES = new Set([
  'ECONNREFUSED',
  'ECONNRESET',
  'EPIPE',
  'ETIMEDOUT',
  'ERR_STREAM_PREMATURE_CLOSE',
]);

function isTransientProxyError(err: unknown): boolean {
  if (!err || typeof err !== 'object') return false;
  const record = err as { code?: unknown; message?: unknown; errors?: unknown; cause?: unknown };
  if (typeof record.code === 'string' && TRANSIENT_PROXY_ERROR_CODES.has(record.code)) {
    return true;
  }
  if (typeof record.message === 'string' && record.message.toLowerCase().includes('socket hang up')) {
    return true;
  }
  if (Array.isArray(record.errors) && record.errors.length > 0) {
    return record.errors.every((item) => isTransientProxyError(item));
  }
  return record.cause ? isTransientProxyError(record.cause) : false;
}

const customLogger = createLogger();
const defaultErrorLog = customLogger.error.bind(customLogger);
customLogger.error = (msg: string, options?: LogErrorOptions) => {
  // Suppress expected transient proxy noise while the local backend restarts or boots up.
  if (msg.includes('http proxy error: /api/') && isTransientProxyError(options?.error)) {
    return;
  }
  defaultErrorLog(msg, options);
};

// Prevent Firefox/Chromium dev HTTP cache (304 / no-cache) from serving stale HTML/TSX/CSS
// modules after HMR updates on normal F5 reload while keeping pre-bundled deps cached.
function noStaleDevCachePlugin(): Plugin {
  return {
    name: 'harness-no-stale-dev-cache',
    configureServer(server) {
      server.middlewares.use((req, res, next) => {
        const url = req.url ?? '';
        const isImmutableAsset =
          url.startsWith('/node_modules/.vite/deps/') ||
          url.startsWith('/node_modules/@fontsource/');
        if (!isImmutableAsset && !url.startsWith('/api/')) {
          delete req.headers['if-none-match'];
          delete req.headers['if-modified-since'];
          const originalSetHeader = res.setHeader.bind(res);
          res.setHeader = ((name: string, value: number | string | readonly string[]) => {
            const lower = name.toLowerCase();
            if (lower === 'cache-control') {
              return originalSetHeader(name, 'no-store');
            }
            if (lower === 'etag') {
              return res;
            }
            return originalSetHeader(name, value);
          }) as typeof res.setHeader;
          originalSetHeader('Cache-Control', 'no-store');
        }
        next();
      });
    },
  };
}

export default defineConfig({
  customLogger,
  plugins: [react(), noStaleDevCachePlugin()],
  build: {
    rolldownOptions: {
      output: {
        codeSplitting: {
          groups: [
            {
              name: 'vendor-react',
              test: /[\\/]node_modules[\\/](react|react-dom|scheduler)[\\/]/,
            },
            {
              name: 'vendor-katex',
              test: /[\\/]node_modules[\\/]katex[\\/]/,
            },
            {
              name: 'vendor-markdown',
              test: /[\\/]node_modules[\\/](react-markdown|remark-|rehype-|unified|mdast-|hast-|micromark|unist-|vfile|property-information|comma-separated-tokens|space-separated-tokens|decode-named-character-reference|character-entities|parse-entities|stringify-entities|ccount|escape-string-regexp|markdown-table|zwitch|bail|is-plain-obj|trough|devlop|longest-streak|html-url-attributes|estree-)/,
            },
            {
              name: 'vendor-icons',
              test: /[\\/]node_modules[\\/]lucide-react[\\/]/,
            },
            {
              name: 'vendor-hljs',
              test: /[\\/]node_modules[\\/]highlight\.js[\\/]/,
            },
          ],
        },
      },
    },
  },
  server: {
    host: true,
    port: 5173,
    strictPort: true,
    proxy: {
      '/api': {
        target: `http://127.0.0.1:${BACKEND_PORT}`,
        configure: (proxy) => {
          proxy.on('proxyReq', (proxyReq) => {
            // Force uncompressed SSE chunks so tokens stream immediately without buffering.
            proxyReq.setHeader('accept-encoding', 'identity');
          });
        },
      },
    },
  },
});
