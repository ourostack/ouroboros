// A kit's usage pages and the index that lists them by job, as `@kit/ui` ships them: each page beside its part's
// source, importing from `@kit/ui`, and the index as the package's README.md.
import fs from "node:fs"
import path from "node:path"

/** An index line: `- <page, relative to the index>.usage.md: <the job it does>`. */
const PAGE_LINE = /^- (\S+\.usage\.md): (.+)$/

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
      const from = resolve(file, spec)
      if (from) imports.push({ from, names: clause.split(",").map((part) => part.trim().replace(/^type\s+/, "").split(/\s+as\s+/)[0]).filter(Boolean) })
    }
    pages.set(name, { file, text, source: resolve(file, `./${path.basename(file, ".usage.md")}`), imports })
  }
  if (pages.size === 0) throw new Error(`${indexFile} names no usage page`)
  const parts = [...new Set([...pages.values()].flatMap((page) => [page.source, ...page.imports.map(({ from }) => from)]).filter(Boolean))]
  return { indexFile, lines, pages, parts }
}

/**
 * Writes the pages and the index into the package at `out`, each page where `shipped(file)` puts it, and returns how
 * many. Fails when a page doesn't import the part it is about, or names a part the package doesn't give
 * (`gives(from, name)`): it would mislead a builder, and without it the kit isn't the one an app installs.
 */
export function writeGuide({ indexFile, lines, pages }, { out, shipped, resolve, gives }) {
  // Pages compare parts with shadcn's, which the brand rewrite would turn into claims about this kit's own.
  const fromKit = (file, text) => text.replace(/(["'`])([@.][^"'`\s]*)\1/g, (all, quote, spec) => resolve(file, spec) ? `${quote}@kit/ui${quote}` : all)
    .replace(/\bshadcn\b(?=(?:'s)?\s)/g, "another kit")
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
  return written.size
}
