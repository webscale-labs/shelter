import path from "node:path";
import tailwindcss from "@tailwindcss/vite";
import { fonts } from "@treatjs/fonts/vite";
import { treat } from "@treatjs/vite";
import { defineConfig } from "vite";

export default defineConfig({
  plugins: [tailwindcss(), treat(), fonts()],
  resolve: {
    alias: {
      "@": path.resolve(import.meta.dirname, "./src"),
    },
  },
  server: {
    watch: {
      ignored: ["**/.treat-local/**", "**/shelter-data/**", "**/target/**"],
    },
  },
});
