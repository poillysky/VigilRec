import { defineConfig } from 'vite'
import vue from '@vitejs/plugin-vue'
import tailwindcss from '@tailwindcss/vite'

// 构建产物直接落到 `dist/`，由 `vigilrec-httpd` 的 rust-embed 内嵌进单二进制。
// `base: './'` 让资源用相对路径：同一个 dist 既能被内嵌服务，也能在
// `vite preview` 下直接打开，不需要两套配置。
export default defineConfig({
  plugins: [vue(), tailwindcss()],
  base: './',
  build: {
    outDir: 'dist',
    emptyOutDir: true,
    target: 'es2020',
    // 单文件超 500KB 才提示；我们的前端要内嵌进二进制，体积要盯住。
    chunkSizeWarningLimit: 500,
    rollupOptions: {
      output: {
        manualChunks: {
          vendor: ['vue', 'vue-router', 'pinia'],
        },
      },
    },
  },
  server: {
    // 局域网调试：监听 0.0.0.0，手机/别的机器用 http://<本机IP>:5173 打开。
    host: true,
    port: 5173,
    proxy: {
      // 开发期直连本地 vigilrecd，避免为了调 API 反复 build。
      '/api': {
        target: 'http://127.0.0.1:18080',
        changeOrigin: true,
        ws: false,
      },
    },
  },
})
