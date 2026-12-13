import path from 'path'
import { defineConfig, type ProxyOptions } from 'vite'
import react from '@vitejs/plugin-react'
import tailwindcss from '@tailwindcss/vite'

// https://vite.dev/config/
const apiTarget = `http://127.0.0.1:${process.env.PORT || '3000'}`;
const LOOPBACK_HOSTS = new Set(['localhost', '127.0.0.1', '[::1]', '::1']);
const isSameDevOrigin = (raw: string | undefined, reqHost: string | undefined): boolean => {
  if (typeof raw !== 'string' || !raw.trim() || typeof reqHost !== 'string' || !reqHost.trim()) {
    return false;
  }
  try {
    const u = new URL(raw);
    if (u.protocol !== 'http:' && u.protocol !== 'https:') return false;
    if (!LOOPBACK_HOSTS.has(u.hostname.toLowerCase())) return false;
    return u.host.toLowerCase() === reqHost.trim().toLowerCase();
  } catch {
    return false;
  }
};
const makeProxyConfig = (): ProxyOptions => ({
  target: apiTarget,
  changeOrigin: true,
  configure: (proxy) => {
    proxy.on('proxyReq', (proxyReq, req) => {
      const origin = Array.isArray(req.headers.origin) ? req.headers.origin[0] : req.headers.origin;
      const referer = Array.isArray(req.headers.referer) ? req.headers.referer[0] : req.headers.referer;
      const reqHost = Array.isArray(req.headers.host) ? req.headers.host[0] : req.headers.host;
      if (isSameDevOrigin(origin, reqHost)) proxyReq.setHeader('origin', apiTarget);
      if (isSameDevOrigin(referer, reqHost)) proxyReq.setHeader('referer', `${apiTarget}/`);
    });
  },
});

export default defineConfig({
  plugins: [react(), tailwindcss()],
  resolve: {
    alias: {
      '@': path.resolve(import.meta.dirname, './src'),
    },
  },
  server: {
    proxy: {
      '/api': makeProxyConfig(),
      '/files': makeProxyConfig(),
    },
  },
  build: {
    outDir: 'dist',
    // Stable vendor chunks — when app code changes, browsers keep cached
    // copies of react / router / icons rather than re-downloading 200KB+
    // every deploy.
    rollupOptions: {
      output: {
        manualChunks: (id) => {
          if (!id.includes('node_modules')) return undefined
          if (id.includes('react-router')) return 'router'
          if (id.includes('react-dom') || /[\\/]react[\\/]/.test(id)) return 'react'
          if (id.includes('lucide-react')) return 'icons'
          if (id.includes('@base-ui') || id.includes('class-variance-authority') || id.includes('clsx') || id.includes('tailwind-merge')) {
            return 'ui'
          }
          if (id.includes('sonner')) return 'sonner'
          return 'vendor'
        },
      },
    },
    // Slightly larger threshold — large vendor chunks are expected and the
    // warning is noise once we're intentionally splitting.
    chunkSizeWarningLimit: 800,
  },
})
