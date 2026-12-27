import tailwindcss from "@tailwindcss/vite"
import react from "@vitejs/plugin-react-swc"
import { existsSync, readdirSync, readFileSync } from "node:fs"
import path from "node:path"
import { defineConfig, type Plugin } from "vite"

// The admin API sends no CORS headers, so the UI needs the same origin. Prism delivers both, and in
// development this proxy does that. Set PRISM_ADMIN_URL to use another Prism.
const proxy = {
  "/admin": { target: process.env.PRISM_ADMIN_URL ?? "http://127.0.0.1:3031", changeOrigin: true },
}

/** Adds the licenses of the libraries and fonts, which have to be passed on with them. */
const licenses: Plugin = {
  name: "licenses",
  apply: "build",
  generateBundle() {
    const root = import.meta.dirname
    const { packages } = JSON.parse(readFileSync(path.join(root, "package-lock.json"), "utf8"))
    const texts = Object.keys(packages)
      .filter((folder) => folder && !packages[folder].dev && existsSync(path.join(root, folder)))
      .map((folder) => {
        const file = readdirSync(path.join(root, folder)).find((name) => /^licen[cs]e/i.test(name))
        const { version, license } = packages[folder]
        const text = file ? readFileSync(path.join(root, folder, file), "utf8").trim() : `License: ${license}`
        return `${folder.replace(/^.*node_modules\//, "")} ${version}\n\n${text}\n`
      })
    this.emitFile({ type: "asset", fileName: "licenses.txt", source: texts.join(`\n${"-".repeat(80)}\n\n`) })
  },
}

export default defineConfig({
  // Prism serves the UI there, see crates/server/src/admin/ui.rs
  base: "/ui/",
  plugins: [react(), tailwindcss(), licenses],
  resolve: { alias: { "@": path.resolve(import.meta.dirname, "src") } },
  // The content security policy only allows files, no data: URLs
  build: { assetsInlineLimit: 0 },
  server: { port: 5173, proxy },
  preview: { proxy },
})
