import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";
// @ts-expect-error type error without @types/node package
import { rm } from "node:fs/promises";
// @ts-expect-error type error without @types/node package
import process from "node:process";
const host = process.env.TAURI_DEV_HOST;

// https://vite.dev/config/
export default defineConfig(() => ({
  plugins: [
    {
      name: "kivai-clean-outdir",
      apply: "build",
      async buildStart() {
        // Vite 8.3.4 清空 outDir 走的是同步 fs.rmSync(递归)。在 Windows 上
        // 项目路径含中文时它会静默失败（不报错也不删目录），旧哈希产物越攒
        // 越多（已到 500MB+），而 Tauri 会把整个 dist 嵌进 exe，导致每次出包
        // 越来越慢、安装包越来越大。这里先用异步 rm 清干净，Vite 自己的
        // emptyOutDir 随后再跑就是空操作。
        await rm(new URL("./dist", import.meta.url), {
          recursive: true,
          force: true,
        });
      },
    },
    react(),
    tailwindcss(),
  ],

  // 两个入口：主界面和工具窗口的宿主页。宿主页单独打包，不把主界面的
  // React 树、状态和侧边栏一起拖进每个工具窗口。
  build: {
    emptyOutDir: true,
    rollupOptions: {
      input: {
        main: "index.html",
        extensionHost: "extension-host.html",
      },
    },
  },

  // Vite options tailored for Tauri development and only applied in `tauri dev` or `tauri build`
  //
  // 1. prevent Vite from obscuring rust errors
  clearScreen: false,
  // 2. tauri expects a fixed port, fail if that port is not available
  server: {
    port: 1420,
    strictPort: true,
    host: host || false,
    hmr: host
      ? {
          protocol: "ws",
          host,
          port: 1421,
        }
      : undefined,
    watch: {
      // 3. tell Vite to ignore watching `src-tauri`
      ignored: ["**/src-tauri/**"],
    },
  },
}));
