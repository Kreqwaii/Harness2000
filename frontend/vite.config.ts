import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';

const BACKEND_PORT = 3000;

export default defineConfig({
  plugins: [react()],
  server: {
    // Слушать оба стека (IPv4+IPv6): нет fallback-задержек ни с 127.0.0.1, ни с ::1
    host: true,
    proxy: {
      '/api': `http://127.0.0.1:${BACKEND_PORT}`,
      '/ws': {
        target: `ws://127.0.0.1:${BACKEND_PORT}`,
        ws: true,
      },
    },
  },
});
