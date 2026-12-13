// Builds the vendored Ouro AX kit CLI programs (flows, surfaces, xray) into dist/ouro-ax/.
//
// The main tsconfig compiles CommonJS for the ouro CLI (including src/ouro-ax/help.ts -> dist/ouro-ax/help.js), while
// the three vendored kit programs are ES modules (import.meta, top-level await) whose .kit.mts bridges import
// `#ouro-ax/*.ts`. We compile those programs as ESM into dist/ouro-ax/esm/ (with its own {"type":"module"} package
// boundary so dist/ouro-ax/help.js stays CommonJS and Node prints no MODULE_TYPELESS_PACKAGE_JSON warning), rewrite
// `#ouro-ax/` to `./` in memory before TypeScript compiles so no `src/` alias remains in the shipped package, and emit
// CommonJS launchers at dist/ouro-ax/{flows,surfaces,xray}.js matching the doors declared in entry-points.ts.
const fs = require("fs")
const path = require("path")

const OURO_AX_PROGRAMS = [
  { name: "flows", quietPipes: true },
  { name: "surfaces", quietPipes: false },
  { name: "xray", quietPipes: true },
]

const SHIPPED_OURO_AX_PROGRAM_PATHS = [
  ...OURO_AX_PROGRAMS.map((program) => `dist/ouro-ax/${program.name}.js`),
  "dist/ouro-ax/esm/package.json",
  ...OURO_AX_PROGRAMS.map((program) => `dist/ouro-ax/esm/${program.name}.js`),
]

const OURO_AX_PROGRAM_SOURCES = Object.fromEntries([
  ...OURO_AX_PROGRAMS.map((program) => [`dist/ouro-ax/${program.name}.js`, `src/ouro-ax/${program.name}.ts`]),
  ["dist/ouro-ax/esm/package.json", "src/ouro-ax/xray.ts"],
  ...OURO_AX_PROGRAMS.map((program) => [`dist/ouro-ax/esm/${program.name}.js`, `src/ouro-ax/${program.name}.ts`]),
])

const OURO_AX_SUBPATH_RE = /(\bfrom\s+|\bimport\s*\(?\s*)(["'])#ouro-ax\/([^"']+)\2/g

function rewriteOuroAxSubpathImports(sourceText) {
  return sourceText.replace(OURO_AX_SUBPATH_RE, "$1$2./$3$2")
}

function hasTopLevelAwait(ts, sourceFile) {
  let found = false
  function visit(node) {
    if (found) return
    if (ts.isAwaitExpression(node)) {
      found = true
      return
    }
    if (ts.isFunctionLike(node) || ts.isClassLike(node)) return
    ts.forEachChild(node, visit)
  }
  ts.forEachChild(sourceFile, visit)
  return found
}

function valueExportNames(ts, checker, sourceFile) {
  const symbol = checker.getSymbolAtLocation(sourceFile)
  if (!symbol) return []
  return checker
    .getExportsOfModule(symbol)
    .filter((entry) => {
      const resolved = entry.flags & ts.SymbolFlags.Alias ? checker.getAliasedSymbol(entry) : entry
      return (resolved.flags & ts.SymbolFlags.Value) !== 0
    })
    .map((entry) => entry.getName())
    .filter((name) => /^[A-Za-z_$][A-Za-z0-9_$]*$/.test(name))
    .sort()
}

function renderLauncherSource(program, exportNames = []) {
  const esmPath = `./esm/${program.name}.js`
  const kitPath = `./esm/${program.name}.kit.mjs`
  const assignExports = (indent) => exportNames.map((name) => `${indent}exports.${name} = program.${name}`)

  const lines = ['"use strict"', "", "if (require.main === module) {"]
  if (program.quietPipes) {
    lines.push(
      `  Promise.all([import(${JSON.stringify(esmPath)}), import(${JSON.stringify(kitPath)})])`,
      "    .then(async ([program, kit]) => {",
      ...assignExports("      "),
      "      kit.quietPipes(process)",
      "      process.exitCode = await program.main(process.argv.slice(2))",
      "    })",
    )
  } else {
    lines.push(
      `  import(${JSON.stringify(esmPath)})`,
      "    .then(async (program) => {",
      ...assignExports("      "),
      "      process.exitCode = await program.main(process.argv.slice(2))",
      "    })",
    )
  }
  lines.push(
    "    .catch((error) => {",
    "      process.stderr.write(`${error instanceof Error ? error.stack || error.message : String(error)}\\n`)",
    "      process.exitCode = 1",
    "    })",
  )

  if (exportNames.length > 0) {
    lines.push(
      "} else {",
      `  const program = require(${JSON.stringify(esmPath)})`,
      ...assignExports("  "),
      "}",
    )
  } else {
    lines.push("}")
  }

  return `${lines.join("\n")}\n`
}

function formatDiagnostics(ts, diagnostics, repoRoot) {
  return diagnostics
    .map((diagnostic) => {
      const message = ts.flattenDiagnosticMessageText(diagnostic.messageText, "\n")
      if (!diagnostic.file || typeof diagnostic.start !== "number") {
        return `TS${diagnostic.code}: ${message}`
      }
      const position = diagnostic.file.getLineAndCharacterOfPosition(diagnostic.start)
      const relativeFile = path.relative(repoRoot, diagnostic.file.fileName).split(path.sep).join("/")
      return `${relativeFile}:${position.line + 1}:${position.character + 1} - error TS${diagnostic.code}: ${message}`
    })
    .join("\n")
}

function buildOuroAxPrograms(repoRoot, options = {}) {
  const ts = options.ts ?? require("typescript")
  const resolvedRoot = path.resolve(repoRoot)
  const srcDir = path.resolve(options.srcDir ?? path.join(resolvedRoot, "src", "ouro-ax"))
  const outDir = path.resolve(options.outDir ?? path.join(resolvedRoot, "dist", "ouro-ax"))
  const esmDir = path.join(outDir, "esm")

  const rootNames = OURO_AX_PROGRAMS.map((program) => path.join(srcDir, `${program.name}.ts`))
  const compilerOptions = {
    target: ts.ScriptTarget.ES2022,
    lib: ["lib.es2024.d.ts", "lib.dom.d.ts", "lib.dom.iterable.d.ts"],
    module: ts.ModuleKind.ES2022,
    moduleResolution: ts.ModuleResolutionKind.Bundler,
    outDir: esmDir,
    rootDir: srcDir,
    strict: true,
    removeComments: true,
    rewriteRelativeImportExtensions: true,
    resolveJsonModule: true,
    skipLibCheck: true,
  }

  const srcPrefix = `${srcDir}${path.sep}`
  const host = ts.createCompilerHost(compilerOptions)
  const originalGetSourceFile = host.getSourceFile.bind(host)
  host.getSourceFile = (fileName, languageVersionOrOptions, onError, shouldCreateNewSourceFile) => {
    const resolvedFile = path.resolve(fileName)
    if (resolvedFile.startsWith(srcPrefix)) {
      const text = host.readFile(fileName)
      if (text !== undefined) {
        return ts.createSourceFile(fileName, rewriteOuroAxSubpathImports(text), languageVersionOrOptions, true)
      }
    }
    return originalGetSourceFile(fileName, languageVersionOrOptions, onError, shouldCreateNewSourceFile)
  }

  const program = ts.createProgram(rootNames, compilerOptions, host)
  const preEmitDiagnostics = ts.getPreEmitDiagnostics(program)
  if (preEmitDiagnostics.length > 0) {
    throw new Error(`Ouro AX build failed:\n${formatDiagnostics(ts, preEmitDiagnostics, resolvedRoot)}`)
  }

  fs.rmSync(esmDir, { recursive: true, force: true })
  fs.mkdirSync(esmDir, { recursive: true })

  const emitResult = program.emit()
  if (emitResult.diagnostics.length > 0) {
    throw new Error(`Ouro AX emit failed:\n${formatDiagnostics(ts, emitResult.diagnostics, resolvedRoot)}`)
  }

  fs.writeFileSync(path.join(esmDir, "package.json"), '{\n  "type": "module"\n}\n')

  const checker = program.getTypeChecker()
  for (const entry of OURO_AX_PROGRAMS) {
    const sourceFile = program.getSourceFile(path.join(srcDir, `${entry.name}.ts`))
    const exportNames = sourceFile && !hasTopLevelAwait(ts, sourceFile)
      ? valueExportNames(ts, checker, sourceFile)
      : []
    fs.writeFileSync(path.join(outDir, `${entry.name}.js`), renderLauncherSource(entry, exportNames))
  }

  return OURO_AX_PROGRAMS.length
}

function defaultDeps() {
  return {
    defaultRepoRoot: path.resolve(__dirname, ".."),
    buildOuroAxPrograms,
    resolve: path.resolve,
    writeStderr: (text) => process.stderr.write(text),
    writeStdout: (text) => process.stdout.write(text),
  }
}

function runBuildOuroAxCli(argv = process.argv.slice(2), deps = defaultDeps()) {
  const repoRoot = deps.resolve(argv[0] ?? deps.defaultRepoRoot)
  try {
    const count = deps.buildOuroAxPrograms(repoRoot)
    deps.writeStdout(`built ${count} Ouro AX kit programs into dist/ouro-ax\n`)
    return 0
  } catch (error) {
    deps.writeStderr(`${error instanceof Error ? error.message : String(error)}\n`)
    return 1
  }
}

if (require.main === module) {
  process.exitCode = runBuildOuroAxCli()
}

module.exports = {
  OURO_AX_PROGRAMS,
  OURO_AX_PROGRAM_SOURCES,
  SHIPPED_OURO_AX_PROGRAM_PATHS,
  buildOuroAxPrograms,
  formatDiagnostics,
  hasTopLevelAwait,
  renderLauncherSource,
  rewriteOuroAxSubpathImports,
  runBuildOuroAxCli,
  valueExportNames,
}
