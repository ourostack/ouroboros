// A kit's usage pages and the index that lists them by job, as `@kit/ui` ships them: each page beside its part's
// source, importing from `@kit/ui`, and the index as the package's README.md.
import fs from "node:fs"
import path from "node:path"

/** An index line: `- <page, relative to the index>.usage.md: <the job it does>`. */
const PAGE_LINE = /^- (\S+\.usage\.md): (.+)$/
/** A path in a page's code or words. */
const PATH = /[@.\w-]*(?:\/[@.\w-]+)*\/[@.\w-]*\w/g
const MODULE = /\.(tsx?|mts)$/

// The kit's own file a page's path leads to. Pages also write paths from the app's root, as `lib/x` or `./src/lib/x`.
const kitFile = (resolve, from, spec) => resolve(from, spec) ?? (/^(@|\.\.)/.test(spec) ? null : resolve(from, `@/${spec.replace(/^(\.\/)?(src\/)?/, "")}`))

/**
 * The index and its pages, with the files whose exports the pages name. `resolve(from, spec)` is the kit's own file
 * an import leads to, or null for anything else.
 */
export function readGuide(indexFile, resolve) {
  const lines = fs.readFileSync(indexFile, "utf8").split("\n")
  const pages = new Map()
  for (const name of lines.map((line) => PAGE_LINE.exec(line)?.[1]).filter(Boolean)) {
    const file = path.resolve(path.dirname(indexFile), name)
    const text = fs.readFileSync(file, "utf8")
    const imports = []
    for (const [, clause, spec] of text.matchAll(/\bimport\s+(?:type\s+)?\{([^}]*)\}\s*from\s*["']([^"']+)["']/g)) {
      const from = kitFile(resolve, file, spec)
      if (from) imports.push({ from, names: clause.split(",").map((part) => part.trim().replace(/^type\s+/, "").split(/\s+as\s+/)[0]).filter(Boolean) })
    }
    pages.set(name, { file, text, source: resolve(file, `./${path.basename(file, ".usage.md")}`), imports, named: (text.match(PATH) ?? []).map((spec) => kitFile(resolve, file, spec)).filter((named) => named && MODULE.test(named)) })
  }
  if (pages.size === 0) throw new Error(`${indexFile} names no usage page`)
  const parts = [...new Set([...pages.values()].flatMap((page) => [page.source, ...page.named]).filter(Boolean))]
  return { indexFile, lines, pages, parts }
}

/**
 * Writes the pages and the index into the package at `out`, each page where `shipped(file)` puts it, and returns how
 * many, with the words it cut because they are about a kit file the package doesn't ship. Fails when a page doesn't
 * import the part it is about, or names a part the package doesn't give (`gives(from, name)`): it would mislead a
 * builder, and without it the kit isn't the one an app installs.
 */
export function writeGuide({ indexFile, lines, pages }, { out, shipped, resolve, gives }) {
  const cut = []
  const fromKit = (file, text) => text.split("\n").map((line) => {
    // Advice about a file the package leaves out, such as a script to run, ends the paragraph before it.
    const absent = [...line.matchAll(PATH)].find(([spec]) => { const named = kitFile(resolve, file, spec); return named && !MODULE.test(named) })
    if (absent) {
      const start = [...line.slice(0, absent.index).matchAll(/[.!?]\s+(?=[A-Z])/g)].at(-1)
      const kept = start ? line.slice(0, start.index + 1) : ""
      cut.push({ page: path.basename(file), words: line.slice(kept.length).trim() })
      line = kept
    }
    return line.replace(PATH, (spec) => kitFile(resolve, file, spec) ? "@kit/ui" : spec)
      // Pages compare parts with shadcn's, which the brand rewrite would turn into claims about this kit's own.
      .replace(/(?<![@/\w-])shadcn(?![@/\w-])/g, "another kit")
  }).join("\n")
  const written = new Map()
  const wrong = []
  for (const [name, page] of pages) {
    const missing = page.imports.flatMap(({ from, names }) => names.filter((part) => !gives(from, part)))
    if (missing.length > 0 || !page.imports.some(({ from }) => from === page.source)) { wrong.push(`${name} (${missing.length > 0 ? `no ${missing.join(", ")} in the package` : "it doesn't import its own part"})`); continue }
    const target = shipped(page.file)
    fs.mkdirSync(path.dirname(target), { recursive: true })
    fs.writeFileSync(target, fromKit(page.file, page.text))
    written.set(name, path.relative(out, target))
  }
  if (wrong.length > 0) throw new Error(`usage pages that would mislead a builder: ${wrong.join("; ")}`)
  // The kit's own opening is about adding parts to an app, so the package has its own; the jobs are the kit's.
  const jobs = lines.slice(lines.findIndex((line) => line.startsWith("## "))).map((line) => {
    const [, name, job] = PAGE_LINE.exec(line) ?? []
    return name ? `- node_modules/@kit/ui/${written.get(name)}: ${fromKit(indexFile, job)}` : line
  })
  fs.writeFileSync(path.join(out, "README.md"), `# Find the part for a job

Find the job below, then read the page it names. Each page has the import, an example, every prop with its type, and when to use another part, so you don't need to read the source beside it. Import every part from \`@kit/ui\`.

${jobs.join("\n").trimEnd()}
`)
  return { pages: written.size, cut }
}

/**
 * Writes the package's own index, `src/index.ts`. With a guide it opens by saying where the parts are listed by job
 * and where each part's page is, because an agent that opens this file first may never look for the README.
 */
export function writeEntry(out, lines, guide) {
  const note = guide ? ["// To find the part for a job, read ../README.md. It names each part's usage page, the .usage.md file beside its source."] : []
  fs.writeFileSync(path.join(out, "src", "index.ts"), `${[...note, ...lines].join("\n")}\n`)
}
