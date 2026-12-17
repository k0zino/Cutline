import { defineConfig } from "vite";
import { appendFile, readFile } from "node:fs/promises";
import { join } from "node:path";

export default defineConfig({
  server: {
    proxy: {
      "/api": "http://127.0.0.1:8793",
    },
  },
  plugins: [{
    // Vite collects module licenses, but the font and color scales are CSS assets.
    name: "cutline-asset-notices",
    async writeBundle({ dir }) {
      for (const name of ["@fontsource-variable/inter", "@radix-ui/colors"]) {
        const license = await readFile(new URL(`./node_modules/${name}/LICENSE`, import.meta.url), "utf8");
        await appendFile(join(dir, "licenses.txt"), `\n## ${name}\n\n${license}\n`);
      }
    },
  }],
  build: {
    cssCodeSplit: false,
    license: { fileName: "licenses.txt" },
    rollupOptions: {
      onwarn(warning, warn) {
        // This entry renders on the client; Radix's SSR boundary is redundant here.
        if (warning.code === "MODULE_LEVEL_DIRECTIVE" && warning.id?.includes("/@radix-ui/")
          && warning.message.includes('"use client"')) return;
        warn(warning);
      },
      output: {
        entryFileNames: "assets/app.js",
        manualChunks: { ui: ["react-dom/client", "@radix-ui/react-dropdown-menu", "@radix-ui/react-tabs", "@radix-ui/react-tooltip"] },
        chunkFileNames: "assets/[name].js",
        assetFileNames: "assets/app[extname]",
      },
    },
  },
});
