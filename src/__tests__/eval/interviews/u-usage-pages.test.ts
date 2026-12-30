import fs from "node:fs"
import os from "node:os"
import path from "node:path"
import { pathToFileURL } from "node:url"
import { afterEach, beforeEach, describe, expect, it } from "vitest"

type Guide = { parts: string[] }
type Pages = {
  readGuide: (index: string, resolve: (from: string, spec: string) => string | null) => Guide
  writeGuide: (guide: Guide, to: { out: string; shipped: (file: string) => string; resolve: (from: string, spec: string) => string | null; gives: (from: string, name: string) => boolean }) => { pages: number; cut: { page: string; words: string }[] }
  writeEntry: (out: string, lines: string[], guide: Guide | undefined) => void
}
const BUILD = path.resolve(__dirname, "../../../../deploy/eval/u/build/usage-pages.mjs")

let root: string
const at = (file: string) => path.join(root, "kit", file)
const write = (file: string, text: string) => { fs.mkdirSync(path.dirname(at(file)), { recursive: true }); fs.writeFileSync(at(file), text) }
// `@/` is the kit's folder, as an app that added the parts has it.
const resolve = (from: string, spec: string) => {
  const target = spec.startsWith("@/") ? at(spec.slice(2)) : spec.startsWith(".") ? path.resolve(path.dirname(from), spec) : null
  return [target, `${target}.tsx`].find((file) => file && fs.existsSync(file) && fs.statSync(file).isFile()) ?? null
}

beforeEach(() => {
  root = fs.mkdtempSync(path.join(os.tmpdir(), "u-pages-"))
  write("ui/README.md", [
    "# Parts", "", "Add a missing one with `add ui/toaster`.", "", "## Overlays", "",
    "- dialog/confirm.usage.md: Asks before an action", "", "## Feedback", "",
    "- toast/toaster.usage.md: Shows what you send with `toast()` from `@/lib/toast`",
    "- ../lib/toast.usage.md: Sends a toast", "",
  ].join("\n"))
  write("ui/dialog/confirm.tsx", "")
  write("ui/dialog/confirm.usage.md", "import { Confirm, type Tone as T } from \"@/ui/dialog/confirm\";\nimport { Link } from \"router\";\nimport { Mine } from \"@/ui/mine\";\n")
  write("ui/toast/toaster.tsx", "")
  write("ui/toast/toaster.usage.md", "import { Toaster } from \"@/ui/toast/toaster\";\nSends come from `@/lib/toast`. shadcn's `default` is `plain`, and `npx shadcn@latest` adds it.\n")
  write("lib/toast.tsx", "")
  write("lib/toast.usage.md", "import { toast } from '@/lib/toast';\n")
})
afterEach(() => fs.rmSync(root, { recursive: true, force: true }))

async function pack(gives: (from: string, name: string) => boolean) {
  const { readGuide, writeGuide } = await import(pathToFileURL(BUILD).href) as Pages
  const guide = readGuide(at("ui/README.md"), resolve)
  const out = path.join(root, "out")
  const report = writeGuide(guide, { out, shipped: (file) => path.join(out, "src", path.relative(path.join(root, "kit"), file)), resolve, gives })
  return { guide, report, read: (file: string) => fs.readFileSync(path.join(out, file), "utf8") }
}

describe("the usage pages in an evaluation kit", () => {
  it("ships every page beside its source, importing the kit's parts from @kit/ui and leaving the app's own imports", async () => {
    const { guide, report, read } = await pack(() => true)
    expect(report).toEqual({ pages: 3, cut: [] })
    expect(guide.parts).toEqual([at("ui/dialog/confirm.tsx"), at("ui/toast/toaster.tsx"), at("lib/toast.tsx")])
    expect(read("src/ui/dialog/confirm.usage.md")).toBe("import { Confirm, type Tone as T } from \"@kit/ui\";\nimport { Link } from \"router\";\nimport { Mine } from \"@/ui/mine\";\n")
    expect(read("src/ui/toast/toaster.usage.md")).toContain("Sends come from `@kit/ui`. another kit's `default` is `plain`, and `npx shadcn@latest` adds it.")
    expect(read("src/lib/toast.usage.md")).toBe("import { toast } from '@kit/ui';\n")
  })

  it("reads a path written from the app's root as the kit's part, in code and in words", async () => {
    write("lib/toast.usage.md", "import { toast } from '@/lib/toast';\n// vite.config.ts, with import { Confirm } from \"./src/ui/dialog/confirm.tsx\":\nThen use `toast` from `lib/toast`, not `src/main.tsx`.\n")
    const { read } = await pack(() => true)
    expect(read("src/lib/toast.usage.md")).toBe("import { toast } from '@kit/ui';\n// vite.config.ts, with import { Confirm } from \"@kit/ui\":\nThen use `toast` from `@kit/ui`, not `src/main.tsx`.\n")
    await expect(pack((_from, name) => name !== "Confirm")).rejects.toThrow("../lib/toast.usage.md (no Confirm in the package)")
  })

  it("ends a paragraph before advice about a file the package doesn't ship, and reports the words", async () => {
    write("lib/toast-check.mjs", "")
    write("lib/toast.usage.md", "import { toast } from '@/lib/toast';\n\nSends a toast. The checker, `toast-check.mjs`, runs with `node src/lib/toast-check.mjs check`. It also fails in CI.\n\nProps:\n")
    const { report, read } = await pack(() => true)
    expect(read("src/lib/toast.usage.md")).toBe("import { toast } from '@kit/ui';\n\nSends a toast.\n\nProps:\n")
    expect(report.cut).toEqual([{ page: "toast.usage.md", words: "The checker, `toast-check.mjs`, runs with `node src/lib/toast-check.mjs check`. It also fails in CI." }])
  })

  it("never lets a comparison with another kit read as one with this kit", async () => {
    write("lib/toast.usage.md", "import { toast } from '@/lib/toast';\nUnlike shadcn's, it needs a title. Add it with `npx shadcn@latest add x`.\n")
    const { read } = await pack(() => true)
    expect(read("src/lib/toast.usage.md")).toContain("Unlike another kit's, it needs a title. Add it with `npx shadcn@latest add x`.")
  })

  it("lists the pages by job in the package's README.md, at their paths in the project, without the advice on adding parts", async () => {
    const { read } = await pack(() => true)
    const readme = read("README.md")
    expect(readme).toContain("## Overlays\n\n- node_modules/@kit/ui/src/ui/dialog/confirm.usage.md: Asks before an action\n")
    expect(readme).toContain("- node_modules/@kit/ui/src/ui/toast/toaster.usage.md: Shows what you send with `toast()` from `@kit/ui`\n- node_modules/@kit/ui/src/lib/toast.usage.md: Sends a toast\n")
    expect(readme).not.toContain("Add a missing one")
  })

  it("opens the package's index with where the parts and their pages are, and only when the kit has a guide", async () => {
    const { writeEntry } = await import(pathToFileURL(BUILD).href) as Pages
    const { guide, read } = await pack(() => true)
    const out = path.join(root, "out")
    const exported = 'export { toast } from "./lib/toast"'
    writeEntry(out, [exported], guide)
    const [note, ...rest] = read("src/index.ts").split("\n")
    expect(rest).toEqual([exported, ""])
    const named = [...note.matchAll(/\.\.?\/[\w./-]*\w/g)].map(([file]) => path.join("src", file))
    expect(named).toEqual(["README.md"])
    expect(read(named[0])).toContain("src/lib/toast.usage.md")
    expect(note).toContain(".usage.md file beside its source")
    writeEntry(out, [exported], undefined)
    expect(read("src/index.ts")).toBe(`${exported}\n`)
  })

  it("fails when a page names a part the package doesn't give, and says which", async () => {
    await expect(pack((_from, name) => name !== "Tone")).rejects.toThrow("dialog/confirm.usage.md (no Tone in the package)")
  })

  it("fails when a page's import doesn't lead to its own part, as when the pages' alias is wrong", async () => {
    write("lib/toast.usage.md", "import { toast } from \"@/elsewhere/toast\";\n")
    await expect(pack(() => true)).rejects.toThrow("../lib/toast.usage.md (it doesn't import its own part)")
  })

  it("refuses an index that names no page", async () => {
    write("ui/README.md", "# Parts\n\n## Overlays\n")
    await expect(pack(() => true)).rejects.toThrow("names no usage page")
  })
})
