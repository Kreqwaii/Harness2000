import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';

const BACKEND_PORT = 8377;

export default defineConfig({
  plugins: [react()],
  server: {
    // Слушать оба стека (IPv4+IPv6): нет fallback-задержек ни с 127.0.0.1, ни с ::1
    host: true,
    proxy: {
      '/api': { target: `http://127.0.0.1:${BACKEND_PORT}`, configure: identityEncoding },
      '/ws': {
        target: `ws://127.0.0.1:${BACKEND_PORT}`,
        ws: true,
      },
    },
  },
});

// SSE-чанки должны уходить в браузер сразу: просим у бэкенда поток без сжатия.
function identityEncoding(proxy: {
  on: (event: 'proxyReq', handler: (proxyReq: { setHeader: (k: string, v: string) => void }) => void) => void;
}) {
  proxy.on('proxyReq', (proxyReq) => {
    proxyReq.setHeader('accept-encoding', 'identity');
  });
}
