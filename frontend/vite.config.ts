import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';

const BACKEND_PORT = Number(process.env.HARNESS_BACKEND_PORT) || 8377;

export default defineConfig({
  plugins: [react()],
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
