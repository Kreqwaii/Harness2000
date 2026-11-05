import { defineConfig } from 'vite';
import react from '@vitejs/plugin-react';

const BACKEND_PORT = 3000;

export default defineConfig({
  plugins: [react()],
  server: {
    // IPv4-only: браузер идет на 127.0.0.1, а без хоста Node вешает ::1 и каждый запрос теряет ~2с на fallback
    host: '127.0.0.1',
    proxy: {
      '/api': `http://127.0.0.1:${BACKEND_PORT}`,
      '/ws': {
        target: `ws://127.0.0.1:${BACKEND_PORT}`,
        ws: true,
      },
    },
  },
});
