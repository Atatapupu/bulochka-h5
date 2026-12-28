import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { defineConfig, type Plugin } from 'vite';
import react from '@vitejs/plugin-react';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const norm = (p: string) => p.replace(/\\/g, '/').toLowerCase();

function offlineAliasPlugin(): Plugin {
  const map = new Map<string, string>([
    [norm(path.resolve(__dirname, 'src/api/cloudClient.ts')), path.resolve(__dirname, 'src/offline/cloudClientStub.ts')],
    [norm(path.resolve(__dirname, 'src/styles/bulochka.css')), path.resolve(__dirname, 'src/offline/empty.css')],
    [norm(path.resolve(__dirname, 'src/components/bulochka/BulochkaVychitkaPanel.tsx')), path.resolve(__dirname, 'src/offline/emptyComponents.tsx')],
    [norm(path.resolve(__dirname, 'src/components/bulochka/BulochkaHandPanel.tsx')), path.resolve(__dirname, 'src/offline/emptyComponents.tsx')],
    [norm(path.resolve(__dirname, 'src/components/bulochka/BulochkaBadgeGroup.tsx')), path.resolve(__dirname, 'src/offline/emptyComponents.tsx')],
    [norm(path.resolve(__dirname, 'src/components/bulochka/DetachedBulochkaAskWindow.tsx')), path.resolve(__dirname, 'src/offline/emptyComponents.tsx')],
    [norm(path.resolve(__dirname, 'src/components/bulochka/SpotAnalysisModal.tsx')), path.resolve(__dirname, 'src/offline/emptyComponents.tsx')],
    [norm(path.resolve(__dirname, 'src/components/bulochka/SettingsCloudSections.tsx')), path.resolve(__dirname, 'src/offline/emptyComponents.tsx')],
    [norm(path.resolve(__dirname, 'src/components/popups/PopupCatalogModal.tsx')), path.resolve(__dirname, 'src/offline/emptyComponents.tsx')],
  ]);

  return {
    name: 'bulochka-offline-edition-alias',
    enforce: 'pre',
    async resolveId(source, importer, options) {
      if (!importer || source.startsWith('\0')) return null;
      const resolved = await this.resolve(source, importer, { ...options, skipSelf: true });
      if (!resolved) return null;
      const target = map.get(norm(resolved.id));
      return target ?? null;
    },
  };
}

export default defineConfig(() => {
  const isOffline = process.env.VITE_OFFLINE_EDITION === '1';

  return {
    plugins: [...(isOffline ? [offlineAliasPlugin()] : []), react()],
    server: {
      port: 5173,
      proxy: {
        '/api': {
          target: 'http://127.0.0.1:8787',
          changeOrigin: true,
        },
      },
    },
    build: {
      outDir: 'dist',
      emptyOutDir: true,
      sourcemap: false,
      rollupOptions: {
        output: {
          manualChunks: {
            react: ['react', 'react-dom'],
            icons: ['lucide-react'],
          },
        },
      },
    },
  };
});
