#!/usr/bin/env node

import crypto from "node:crypto"
import fs from "node:fs"
import os from "node:os"
import path from "node:path"
import { fileURLToPath } from "node:url"

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url))
const DEFAULT_REPO_ROOT = path.resolve(SCRIPT_DIR, "..")

const PLUGIN_SCHEMA_ID = "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json"
const MCP_SCHEMA_ID = "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json"
const TREE_DIGEST_MAGIC = "ouro-plugin-tree/1\n"

const MAX_MANIFEST_BYTES = 1024 * 1024
const MAX_FILE_BYTES = 4 * 1024 * 1024
const MAX_TREE_FILES = 2000

const ALLOWED_PLUGIN_KEYS = new Set([
  "$schema",
  "name",
  "version",
  "description",
  "author",
  "homepage",
  "repository",
  "license",
  "keywords",
  "extensions",
])
const ALLOWED_AUTHOR_KEYS = new Set(["name", "email", "url"])
const ALLOWED_MCP_ROOT_KEYS = new Set(["$schema", "mcpServers"])
const ALLOWED_STDIO_KEYS = new Set(["type", "command", "args", "env", "cwd"])
const ALLOWED_HTTP_KEYS = new Set(["type", "url", "headers"])
const ALLOWED_SKILL_KEYS = new Set(["name", "description", "allowed-tools"])
const VALID_CONSENTS = new Set(["read", "write", "consequential", "person-only"])
const FORBIDDEN_MUTABLE_REFS = new Set(["main", "master", "head", "latest", "next", "canary"])

const KEBAB_NAME_RE = /^(?!.*--)[a-z0-9](?:[a-z0-9-]*[a-z0-9])?$/
const AGENT_PLUGIN_NAME_RE = /^(?!.*(?:--|\.\.))[a-z0-9](?:[a-z0-9.-]*[a-z0-9])?$/
const REVERSE_DOMAIN_RE = /^[a-z0-9-]+(?:\.[a-z0-9-]+)+$/
const CWD_PATTERN_RE = /^(?:\.\/|\$\{PLUGIN_ROOT\}(?:\/|$)|\$\{PLUGIN_DATA\}(?:\/|$))/
const SHA256_HEX_RE = /^[0-9a-f]{64}$/
const COMMIT_SHA_RE = /^[0-9a-f]{40}$/
const CONTRACT_RE = /^(?!.*--)[a-z0-9](?:[a-z0-9-]*[a-z0-9])?\/[0-9]+$/
const UUID_RE = /\b[0-9a-f]{8}-[0-9a-f]{4}-[1-5][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}\b/i

// Public-repo privacy & hygiene checks (zero personal/household/Microsoft-internal details or secrets).
// Every regex is strictly linear-time (no unbounded overlapping character classes before literal anchors).
const PRIVACY_RULES = [
  {
    name: "private-lan-or-tailscale-ip",
    pattern: /\b(?:10\.\d{1,3}\.\d{1,3}\.\d{1,3}|192\.168\.\d{1,3}\.\d{1,3}|172\.(?:1[6-9]|2\d|3[01])\.\d{1,3}\.\d{1,3}|100\.(?:6[4-9]|[7-9]\d|1[01]\d|12[0-7])\.\d{1,3}\.\d{1,3})\b/,
  },
  {
    name: "microsoft-internal-domain",
    pattern: /\b(?:corp\.microsoft\.com|microsoftonline\.internal|msft\.internal)\b/i,
  },
  {
    name: "microsoft-internal-reference",
    pattern: /\b(?:corpnet|msinternal|internal\.microsoft|eng\.ms|dev\.azure\.com\/mseng)\b/i,
  },
  {
    name: "real-secret-token",
    pattern: /\b(?:sk-ant-[A-Za-z0-9_-]{12,}|sk-proj-[A-Za-z0-9_-]{12,}|ghp_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|xox[baprs]-[A-Za-z0-9-]{10,}|AKIA[0-9A-Z]{16})\b/,
  },
  {
    name: "personal-email-address",
    pattern: /@(?:gmail\.com|icloud\.com|me\.com|yahoo\.com|hotmail\.com|outlook\.com|microsoft\.com|hey\.com)\b/i,
  },
  {
    name: "personal-phone-number",
    pattern: /\+1[-.\s]?\(?\d{3}\)?[-.\s]?\d{3}[-.\s]?\d{4}\b/,
  },
  {
    name: "hardcoded-user-home-path",
    pattern: /\/(?:Users|home)\/[a-zA-Z0-9._-]+\//,
  },
  {
    name: "session-uuid",
    pattern: UUID_RE,
  },
]

function isPlainObject(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value)
}

function deepEqual(a, b) {
  if (a === b) return true
  if (typeof a !== typeof b || a === null || b === null) return false
  if (Array.isArray(a) || Array.isArray(b)) {
    if (!Array.isArray(a) || !Array.isArray(b) || a.length !== b.length) return false
    return a.every((item, index) => deepEqual(item, b[index]))
  }
  if (isPlainObject(a) && isPlainObject(b)) {
    const keysA = Object.keys(a).sort()
    const keysB = Object.keys(b).sort()
    if (keysA.length !== keysB.length) return false
    return keysA.every((key, index) => key === keysB[index] && deepEqual(a[key], b[key]))
  }
  return false
}

function isWithinRoot(canonicalRoot, canonicalTarget) {
  const rel = path.relative(canonicalRoot, canonicalTarget)
  return rel === "" || (!rel.startsWith("..") && !path.isAbsolute(rel))
}

function assertContainedRelativePath(rootReal, relPath, context, errors, options = {}) {
  const { requireDotSlash = true, mustExist = true, expectedKind = "any" } = options
  if (typeof relPath !== "string" || relPath.length === 0) {
    errors.push(`${context}: path must be a non-empty string`)
    return null
  }
  if (relPath.includes("\0")) {
    errors.push(`${context}: path contains NUL byte`)
    return null
  }
  if (relPath.includes("\\")) {
    errors.push(`${context}: backslashes are forbidden in plugin paths (${relPath})`)
    return null
  }
  if (path.isAbsolute(relPath) || /^[A-Za-z]:/.test(relPath)) {
    errors.push(`${context}: absolute/drive-letter path violates Agent Plugins 1.0 §4.1 (${relPath})`)
    return null
  }
  if (requireDotSlash && !relPath.startsWith("./")) {
    errors.push(`${context}: plugin-relative path must start with "./" per §4.1 (${relPath})`)
    return null
  }
  const segments = relPath.split("/")
  if (segments.includes("..")) {
    errors.push(`${context}: path traversal ".." violates Agent Plugins 1.0 §4.1 (${relPath})`)
    return null
  }
  const resolved = path.resolve(rootReal, relPath)
  if (!isWithinRoot(rootReal, resolved)) {
    errors.push(`${context}: resolved path escapes containment root (${relPath})`)
    return null
  }
  if (!fs.existsSync(resolved)) {
    if (mustExist) {
      errors.push(`${context}: referenced path does not exist (${relPath})`)
    }
    return null
  }
  const realTarget = fs.realpathSync(resolved)
  if (!isWithinRoot(rootReal, realTarget)) {
    errors.push(`${context}: filesystem-resolved target escapes containment root per §4.1 (${relPath})`)
    return null
  }
  const stat = fs.lstatSync(resolved)
  if (stat.isSymbolicLink()) {
    errors.push(`${context}: symlinks are disallowed in pinned plugin trees (${relPath})`)
    return null
  }
  if (expectedKind === "file" && !stat.isFile()) {
    errors.push(`${context}: expected regular file at ${relPath}`)
    return null
  }
  if (expectedKind === "dir" && !stat.isDirectory()) {
    errors.push(`${context}: expected directory at ${relPath}`)
    return null
  }
  return realTarget
}

export function computeTreeDigest(pluginRoot) {
  const rootReal = fs.realpathSync(pluginRoot)
  const files = []

  function walk(dir, prefix) {
    const entries = fs.readdirSync(dir, { withFileTypes: true })
    for (const entry of entries) {
      if (prefix === "" && entry.name === ".git") continue
      const full = path.join(dir, entry.name)
      const lstat = fs.lstatSync(full)
      if (lstat.isSymbolicLink()) {
        throw new Error(`symlink not allowed in plugin tree: ${full}`)
      }
      const real = fs.realpathSync(full)
      if (!isWithinRoot(rootReal, real)) {
        throw new Error(`path escapes plugin root: ${full}`)
      }
      const rel = prefix ? `${prefix}/${entry.name}` : entry.name
      if (lstat.isDirectory()) {
        walk(full, rel)
      } else if (lstat.isFile()) {
        if (lstat.size > MAX_FILE_BYTES) {
          throw new Error(`file exceeds ${MAX_FILE_BYTES} byte limit: ${rel}`)
        }
        files.push([rel, full])
        if (files.length > MAX_TREE_FILES) {
          throw new Error(`plugin tree exceeds ${MAX_TREE_FILES} files`)
        }
      }
    }
  }

  walk(rootReal, "")
  files.sort((a, b) => Buffer.compare(Buffer.from(a[0], "utf8"), Buffer.from(b[0], "utf8")))

  const hash = crypto.createHash("sha256")
  hash.update(TREE_DIGEST_MAGIC, "utf8")
  for (const [rel, full] of files) {
    const fileHash = crypto.createHash("sha256").update(fs.readFileSync(full)).digest("hex")
    hash.update(rel, "utf8")
    hash.update(Buffer.from([0]))
    hash.update(fileHash, "utf8")
    hash.update("\n", "utf8")
  }
  return { sha256: hash.digest("hex"), fileCount: files.length, files }
}

function readJsonFile(filePath, context, errors) {
  let stat
  try {
    stat = fs.lstatSync(filePath)
  } catch (err) {
    errors.push(`${context}: missing file (${err.message})`)
    return null
  }
  if (stat.isSymbolicLink()) {
    errors.push(`${context}: symlinks are not allowed`)
    return null
  }
  if (!stat.isFile()) {
    errors.push(`${context}: expected a regular file`)
    return null
  }
  if (stat.size > MAX_MANIFEST_BYTES) {
    errors.push(`${context}: exceeds ${MAX_MANIFEST_BYTES} byte manifest limit`)
    return null
  }
  try {
    return JSON.parse(fs.readFileSync(filePath, "utf8"))
  } catch (err) {
    errors.push(`${context}: invalid JSON (${err.message})`)
    return null
  }
}

function validatePluginManifest(manifest, context, pluginRootReal, errors) {
  if (!isPlainObject(manifest)) {
    errors.push(`${context}: top-level value must be a JSON object`)
    return
  }
  for (const key of Object.keys(manifest)) {
    if (!ALLOWED_PLUGIN_KEYS.has(key)) {
      errors.push(`${context}: unknown top-level field "${key}" violates Agent Plugins 1.0.0 closed schema`)
    }
  }
  if (manifest.$schema !== PLUGIN_SCHEMA_ID) {
    errors.push(`${context}: $schema must be "${PLUGIN_SCHEMA_ID}"`)
  }
  if (
    typeof manifest.name !== "string" ||
    manifest.name.length < 1 ||
    manifest.name.length > 64 ||
    !AGENT_PLUGIN_NAME_RE.test(manifest.name) ||
    !KEBAB_NAME_RE.test(manifest.name)
  ) {
    errors.push(`${context}: invalid plugin name "${manifest.name}" (must be 1..64 char kebab-case)`)
  }
  if (typeof manifest.version !== "string" || manifest.version.trim().length === 0) {
    errors.push(`${context}: version must be a non-empty string`)
  }
  if (typeof manifest.description !== "string" || manifest.description.trim().length === 0) {
    errors.push(`${context}: description must be a non-empty string`)
  }
  if (manifest.author !== undefined) {
    if (!isPlainObject(manifest.author)) {
      errors.push(`${context}: author must be an object`)
    } else {
      for (const key of Object.keys(manifest.author)) {
        if (!ALLOWED_AUTHOR_KEYS.has(key)) {
          errors.push(`${context}: author contains disallowed key "${key}"`)
        } else if (typeof manifest.author[key] !== "string") {
          errors.push(`${context}: author.${key} must be a string`)
        }
      }
    }
  }
  for (const field of ["homepage", "repository", "license"]) {
    if (manifest[field] !== undefined && typeof manifest[field] !== "string") {
      errors.push(`${context}: ${field} must be a string`)
    }
  }
  if (manifest.keywords !== undefined) {
    if (!Array.isArray(manifest.keywords) || !manifest.keywords.every((k) => typeof k === "string" && k.length > 0)) {
      errors.push(`${context}: keywords must be an array of non-empty strings`)
    }
  }
  if (manifest.extensions !== undefined) {
    if (!isPlainObject(manifest.extensions)) {
      errors.push(`${context}: extensions must be an object`)
    } else {
      for (const [ns, value] of Object.entries(manifest.extensions)) {
        if (!REVERSE_DOMAIN_RE.test(ns)) {
          errors.push(`${context}: extension namespace "${ns}" must be reverse-domain format`)
        }
        if (!isPlainObject(value)) {
          errors.push(`${context}: extension "${ns}" value must be an object`)
        }
      }
      const ouroExt = manifest.extensions["bot.ouro.plugin"]
      if (isPlainObject(ouroExt)) {
        if (typeof ouroExt.contract !== "string" || !CONTRACT_RE.test(ouroExt.contract)) {
          errors.push(`${context}: extensions["bot.ouro.plugin"].contract must match "<kebab>/<n>"`)
        }
        for (const pathKey of ["toolContract", "capabilityProfiles", "migrationGuide", "readme"]) {
          if (ouroExt[pathKey] !== undefined) {
            assertContainedRelativePath(
              pluginRootReal,
              ouroExt[pathKey],
              `${context}: extensions["bot.ouro.plugin"].${pathKey}`,
              errors,
              { requireDotSlash: true, mustExist: true, expectedKind: "file" },
            )
          }
        }
        if (isPlainObject(ouroExt.upstream)) {
          if (typeof ouroExt.upstream.commit !== "string" || !COMMIT_SHA_RE.test(ouroExt.upstream.commit)) {
            errors.push(`${context}: upstream.commit must be a 40-char lowercase hex commit SHA`)
          }
        }
      }
    }
  }
}

function validateMcpJson(mcp, context, pluginRootReal, errors) {
  if (!isPlainObject(mcp)) {
    errors.push(`${context}: top-level value must be a JSON object`)
    return
  }
  for (const key of Object.keys(mcp)) {
    if (!ALLOWED_MCP_ROOT_KEYS.has(key)) {
      errors.push(`${context}: unknown top-level field "${key}" violates Agent Plugins 1.0.0 mcp.schema.json`)
    }
  }
  if (mcp.$schema !== MCP_SCHEMA_ID) {
    errors.push(`${context}: $schema must be "${MCP_SCHEMA_ID}"`)
  }
  if (!isPlainObject(mcp.mcpServers) || Object.keys(mcp.mcpServers).length === 0) {
    errors.push(`${context}: mcpServers must be a non-empty object`)
    return
  }
  for (const [serverName, spec] of Object.entries(mcp.mcpServers)) {
    const serverCtx = `${context} -> mcpServers.${serverName}`
    if (!isPlainObject(spec)) {
      errors.push(`${serverCtx}: server entry must be an object`)
      continue
    }
    if (spec.type === "stdio") {
      for (const key of Object.keys(spec)) {
        if (!ALLOWED_STDIO_KEYS.has(key)) {
          errors.push(`${serverCtx}: unknown stdio field "${key}"`)
        }
      }
      if (typeof spec.command !== "string" || spec.command.length === 0) {
        errors.push(`${serverCtx}: command must be a non-empty string`)
      } else {
        if (/\s/.test(spec.command)) {
          errors.push(`${serverCtx}: command must be a single executable token, not a shell string`)
        }
        if (spec.command.includes("${")) {
          errors.push(`${serverCtx}: command must not use placeholder expansion per §7.2.1`)
        }
        if (spec.command.startsWith(".") || spec.command.includes("/") || spec.command.includes("\\")) {
          assertContainedRelativePath(pluginRootReal, spec.command, `${serverCtx}.command`, errors, {
            requireDotSlash: true,
            mustExist: false,
          })
        }
      }
      if (spec.args !== undefined) {
        if (!Array.isArray(spec.args) || !spec.args.every((a) => typeof a === "string")) {
          errors.push(`${serverCtx}: args must be an array of strings`)
        }
      }
      if (spec.env !== undefined) {
        if (!isPlainObject(spec.env)) {
          errors.push(`${serverCtx}: env must be an object of strings`)
        } else {
          for (const [envKey, envVal] of Object.entries(spec.env)) {
            if (envKey === "PLUGIN_ROOT" || envKey === "PLUGIN_DATA") {
              errors.push(`${serverCtx}: env must not override reserved "${envKey}"`)
            }
            if (typeof envVal !== "string") {
              errors.push(`${serverCtx}: env.${envKey} must be a string`)
            }
          }
        }
      }
      if (spec.cwd !== undefined) {
        if (typeof spec.cwd !== "string" || !CWD_PATTERN_RE.test(spec.cwd)) {
          errors.push(`${serverCtx}: cwd must start with "./", "\${PLUGIN_ROOT}", or "\${PLUGIN_DATA}"`)
        } else if (spec.cwd.startsWith("./")) {
          assertContainedRelativePath(pluginRootReal, spec.cwd, `${serverCtx}.cwd`, errors, {
            requireDotSlash: true,
            mustExist: true,
            expectedKind: "dir",
          })
        } else if (spec.cwd.split("/").includes("..")) {
          errors.push(`${serverCtx}: cwd must not contain ".."`)
        }
      }
    } else if (spec.type === "streamable-http" || spec.type === "sse") {
      for (const key of Object.keys(spec)) {
        if (!ALLOWED_HTTP_KEYS.has(key)) {
          errors.push(`${serverCtx}: unknown ${spec.type} field "${key}"`)
        }
      }
      if (typeof spec.url !== "string" || spec.url.length === 0) {
        errors.push(`${serverCtx}: url must be a non-empty string`)
      } else {
        try {
          const parsed = new URL(spec.url)
          if (parsed.username || parsed.password || parsed.hash) {
            errors.push(`${serverCtx}: url must not contain credentials or fragment`)
          }
          const loopback =
            parsed.hostname === "localhost" ||
            parsed.hostname === "[::1]" ||
            /^127\.(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)\.(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)\.(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)$/.test(
              parsed.hostname,
            )
          if (parsed.protocol !== "https:" && !(parsed.protocol === "http:" && loopback)) {
            errors.push(`${serverCtx}: non-loopback endpoints must use https`)
          }
        } catch {
          errors.push(`${serverCtx}: invalid url "${spec.url}"`)
        }
      }
      if (spec.headers !== undefined) {
        if (!isPlainObject(spec.headers)) {
          errors.push(`${serverCtx}: headers must be an object of strings`)
        } else {
          const seenHeaders = new Set()
          for (const [k, v] of Object.entries(spec.headers)) {
            if (typeof v !== "string") errors.push(`${serverCtx}: header "${k}" must be a string`)
            const lower = k.toLowerCase()
            if (seenHeaders.has(lower)) errors.push(`${serverCtx}: duplicate case-insensitive header "${k}"`)
            seenHeaders.add(lower)
          }
        }
      }
    } else {
      errors.push(`${serverCtx}: unsupported transport type "${spec.type}"`)
    }
  }
}

function parseSkillFrontmatter(text, context, errors) {
  const clean = text.startsWith("\uFEFF") ? text.slice(1) : text
  const lines = clean.split(/\r?\n/)
  if (lines[0] !== "---") {
    errors.push(`${context}: SKILL.md must start with "---" on line 1`)
    return null
  }
  const fields = new Map()
  let closed = false
  let bodyStart = 0
  for (let i = 1; i < lines.length; i += 1) {
    const line = lines[i]
    if (line === "---") {
      closed = true
      bodyStart = i + 1
      break
    }
    if (line.trim() === "") continue
    const colon = line.indexOf(":")
    if (colon <= 0) {
      errors.push(`${context}: invalid frontmatter line "${line}"`)
      continue
    }
    const key = line.slice(0, colon).trim()
    const rawValue = line.slice(colon + 1).trim()
    if (!ALLOWED_SKILL_KEYS.has(key)) {
      errors.push(`${context}: unknown frontmatter key "${key}" (only name, description, allowed-tools allowed)`)
      continue
    }
    if (fields.has(key)) {
      errors.push(`${context}: duplicate frontmatter key "${key}"`)
      continue
    }
    if (["|", "|-", ">", ">-"].includes(rawValue)) {
      errors.push(`${context}: multi-line YAML block scalar on "${key}" is rejected by ouro-tools Skill::parse`)
      continue
    }
    let unquoted = rawValue
    if (rawValue.startsWith('"') || rawValue.startsWith("'")) {
      if (rawValue.length < 2 || !rawValue.endsWith(rawValue[0])) {
        errors.push(`${context}: unterminated or mismatched quoted value for "${key}"`)
        continue
      }
      unquoted = rawValue.slice(1, -1)
    } else if (/:\s/.test(rawValue)) {
      errors.push(`${context}: unquoted "${key}" contains ": " (quote the scalar)`)
    }
    fields.set(key, unquoted)
  }
  if (!closed) {
    errors.push(`${context}: frontmatter is not closed with "---"`)
    return null
  }
  const body = lines.slice(bodyStart).join("\n").trim()
  if (body.length === 0) {
    errors.push(`${context}: SKILL.md body must not be empty`)
  }
  return fields
}

function validateSkillsDir(pluginRootReal, pluginLabel, errors) {
  const skillsDir = path.join(pluginRootReal, "skills")
  if (!fs.existsSync(skillsDir)) {
    errors.push(`${pluginLabel}: missing skills/ directory`)
    return []
  }
  const skillsStat = fs.lstatSync(skillsDir)
  if (skillsStat.isSymbolicLink() || !skillsStat.isDirectory()) {
    errors.push(`${pluginLabel}: skills must be a regular directory`)
    return []
  }
  const foundSkills = []
  for (const entry of fs.readdirSync(skillsDir, { withFileTypes: true }).sort((a, b) => a.name.localeCompare(b.name))) {
    const childPath = path.join(skillsDir, entry.name)
    const childStat = fs.lstatSync(childPath)
    if (childStat.isSymbolicLink()) {
      errors.push(`${pluginLabel}/skills/${entry.name}: symlinks are forbidden`)
      continue
    }
    if (!childStat.isDirectory()) {
      errors.push(`${pluginLabel}/skills/${entry.name}: unexpected non-directory entry under skills/`)
      continue
    }
    const skillMd = path.join(childPath, "SKILL.md")
    if (!fs.existsSync(skillMd)) {
      errors.push(`${pluginLabel}/skills/${entry.name}: missing SKILL.md`)
      continue
    }
    const skillMdStat = fs.lstatSync(skillMd)
    if (skillMdStat.isSymbolicLink() || !skillMdStat.isFile()) {
      errors.push(`${pluginLabel}/skills/${entry.name}/SKILL.md: must be a regular file`)
      continue
    }
    // Agent Plugins 1.0 §7.1: no recursively nested SKILL.md files deeper than skills/<name>/SKILL.md.
    function checkNoDeepSkillMd(dir) {
      for (const sub of fs.readdirSync(dir, { withFileTypes: true })) {
        const subPath = path.join(dir, sub.name)
        if (sub.isDirectory()) {
          if (fs.existsSync(path.join(subPath, "SKILL.md"))) {
            errors.push(`${pluginLabel}: nested SKILL.md disallowed under ${path.relative(pluginRootReal, subPath)}`)
          }
          checkNoDeepSkillMd(subPath)
        }
      }
    }
    checkNoDeepSkillMd(childPath)

    const text = fs.readFileSync(skillMd, "utf8")
    const fields = parseSkillFrontmatter(text, `${pluginLabel}/skills/${entry.name}/SKILL.md`, errors)
    if (!fields) continue
    const name = fields.get("name")
    const description = fields.get("description")
    if (!name || name.length > 64 || !KEBAB_NAME_RE.test(name)) {
      errors.push(`${pluginLabel}/skills/${entry.name}/SKILL.md: missing or invalid kebab-case name (max 64 bytes)`)
    } else if (name !== entry.name) {
      errors.push(`${pluginLabel}/skills/${entry.name}/SKILL.md: name "${name}" must match directory "${entry.name}"`)
    }
    if (!description || description.trim().length === 0) {
      errors.push(`${pluginLabel}/skills/${entry.name}/SKILL.md: description must be non-empty`)
    } else if (description.length > 1024) {
      errors.push(`${pluginLabel}/skills/${entry.name}/SKILL.md: description exceeds 1024 characters`)
    }
    foundSkills.push(name ?? entry.name)
  }
  if (foundSkills.length === 0) {
    errors.push(`${pluginLabel}: skills/ contains no skills`)
  }
  return foundSkills
}

function validateToolContract(contractPath, pluginName, errors) {
  const context = `${pluginName}/contracts/mcp-tools.json`
  const contract = readJsonFile(contractPath, context, errors)
  if (!contract) return
  if (!isPlainObject(contract)) {
    errors.push(`${context}: root must be an object`)
    return
  }
  if (contract.plugin !== pluginName) {
    errors.push(`${context}: contract.plugin "${contract.plugin}" must match manifest name "${pluginName}"`)
  }
  if (!Array.isArray(contract.tools) || contract.tools.length === 0) {
    errors.push(`${context}: tools must be a non-empty array`)
    return
  }
  const seenIds = new Set()
  let consequentialCount = 0
  for (const tool of contract.tools) {
    const tctx = `${context} -> tool(${tool?.id ?? "unknown"})`
    if (!isPlainObject(tool)) {
      errors.push(`${tctx}: tool entry must be an object`)
      continue
    }
    for (const reqStr of ["id", "name", "label", "description", "agent", "when"]) {
      if (typeof tool[reqStr] !== "string" || tool[reqStr].trim().length === 0) {
        errors.push(`${tctx}: missing non-empty string "${reqStr}"`)
      }
    }
    if (tool.id && seenIds.has(tool.id)) {
      errors.push(`${tctx}: duplicate action id "${tool.id}"`)
    }
    if (tool.id) seenIds.add(tool.id)
    if (!VALID_CONSENTS.has(tool.consent)) {
      errors.push(`${tctx}: invalid consent "${tool.consent}"`)
      continue
    }
    if (tool.consent === "person-only") {
      errors.push(`${tctx}: person-only actions MUST NOT appear in tools[]; place them only in refusals[]`)
      continue
    }
    if (!isPlainObject(tool.inputSchema) || tool.inputSchema.type !== "object") {
      errors.push(`${tctx}: inputSchema must be a JSON Schema object`)
    }
    if (!isPlainObject(tool.annotations)) {
      errors.push(`${tctx}: annotations object is required`)
    } else {
      if (tool.consent === "read" && tool.annotations.readOnlyHint !== true) {
        errors.push(`${tctx}: read action must set annotations.readOnlyHint = true`)
      }
      if (tool.consent !== "read" && tool.annotations.readOnlyHint === true) {
        errors.push(`${tctx}: non-read action "${tool.consent}" must not set annotations.readOnlyHint = true`)
      }
      if (tool.consent === "consequential") {
        consequentialCount += 1
        if (typeof tool.confirm !== "string" || tool.confirm.trim().length === 0) {
          errors.push(`${tctx}: consequential action must declare non-empty "confirm" prompt`)
        }
        if (tool.annotations.destructiveHint !== true || tool.annotations.openWorldHint !== true) {
          errors.push(`${tctx}: consequential action must set destructiveHint=true and openWorldHint=true`)
        }
      } else if (tool.confirm !== undefined) {
        errors.push(`${tctx}: only consequential actions may declare "confirm"`)
      }
    }
    if (!Array.isArray(tool.errors) || tool.errors.length === 0) {
      errors.push(`${tctx}: errors[] must declare at least one concrete error card`)
    } else {
      const seenCodes = new Set()
      for (const errCard of tool.errors) {
        if (
          !isPlainObject(errCard) ||
          typeof errCard.code !== "string" ||
          typeof errCard.means !== "string" ||
          typeof errCard.fix !== "string" ||
          !errCard.code.trim() ||
          !errCard.means.trim() ||
          !errCard.fix.trim()
        ) {
          errors.push(`${tctx}: each error card must have non-empty code, means, and fix strings`)
          continue
        }
        if (errCard.code === "person-only") {
          errors.push(`${tctx}: error code "person-only" is reserved for person-only refusals`)
        }
        if (seenCodes.has(errCard.code)) {
          errors.push(`${tctx}: duplicate error code "${errCard.code}"`)
        }
        seenCodes.add(errCard.code)
      }
    }
  }

  let personOnlyCount = 0
  if (contract.refusals !== undefined) {
    if (!Array.isArray(contract.refusals)) {
      errors.push(`${context}: refusals must be an array`)
    } else {
      for (const item of contract.refusals) {
        const rctx = `${context} -> refusal(${item?.id ?? "unknown"})`
        if (!isPlainObject(item)) {
          errors.push(`${rctx}: refusal entry must be an object`)
          continue
        }
        if (seenIds.has(item.id)) {
          errors.push(`${rctx}: refusal id "${item.id}" collides with a tool or another refusal`)
        }
        seenIds.add(item.id)
        if (item.consent !== "person-only") {
          errors.push(`${rctx}: refusal consent must be "person-only"`)
        }
        personOnlyCount += 1
        if (
          !isPlainObject(item.personOnly) ||
          typeof item.personOnly.reason !== "string" ||
          typeof item.personOnly.how !== "string" ||
          !item.personOnly.reason.trim() ||
          !item.personOnly.how.trim()
        ) {
          errors.push(`${rctx}: personOnly must provide non-empty reason and how`)
        }
        if (
          !isPlainObject(item.refusal) ||
          item.refusal.outcome !== "refused" ||
          !isPlainObject(item.refusal.error) ||
          item.refusal.error.code !== "person-only" ||
          item.refusal.error.exit !== 2 ||
          item.refusal.error.fix !== null
        ) {
          errors.push(`${rctx}: refusal must match Ouro Actions typed refusal shape (code="person-only", exit=2, fix=null)`)
        }
      }
    }
  }

  if (pluginName === "commerce") {
    if (consequentialCount < 3) {
      errors.push(`${context}: commerce contract must declare consequential payment/booking tools`)
    }
    if (personOnlyCount < 2) {
      errors.push(`${context}: commerce contract must declare person-only payment refusals`)
    }
  }
}

function scanPrivacyHygiene(filesToScan, repoRoot, errors) {
  for (const absPath of filesToScan) {
    const rel = path.relative(repoRoot, absPath)
    const text = fs.readFileSync(absPath, "utf8")
    for (const rule of PRIVACY_RULES) {
      const match = text.match(rule.pattern)
      if (match) {
        errors.push(`privacy-hygiene (${rule.name}): forbidden pattern "${match[0]}" found in ${rel}`)
      }
    }
  }
}

function validateMarketplace(pluginsRootReal, discoveredPlugins, errors) {
  const marketplacePath = path.join(pluginsRootReal, "marketplace.json")
  const marketplace = readJsonFile(marketplacePath, "plugins/marketplace.json", errors)
  if (!marketplace) return
  if (!isPlainObject(marketplace)) {
    errors.push("plugins/marketplace.json: root must be an object")
    return
  }
  if (marketplace.schemaVersion !== 1) {
    errors.push("plugins/marketplace.json: schemaVersion must be 1")
  }
  if (!Array.isArray(marketplace.plugins) || marketplace.plugins.length === 0) {
    errors.push("plugins/marketplace.json: plugins must be a non-empty array")
    return
  }

  const seenDirs = new Set()
  const seenNames = new Set()

  for (const entry of marketplace.plugins) {
    const ectx = `plugins/marketplace.json -> plugin(${entry?.name ?? "unknown"})`
    if (!isPlainObject(entry)) {
      errors.push(`${ectx}: entry must be an object`)
      continue
    }
    if (typeof entry.name !== "string" || !KEBAB_NAME_RE.test(entry.name)) {
      errors.push(`${ectx}: invalid plugin name`)
      continue
    }
    if (seenNames.has(entry.name)) {
      errors.push(`${ectx}: duplicate plugin name`)
    }
    seenNames.add(entry.name)

    const resolvedDir = assertContainedRelativePath(pluginsRootReal, entry.source, `${ectx}.source`, errors, {
      requireDotSlash: true,
      mustExist: true,
      expectedKind: "dir",
    })
    if (!resolvedDir) continue
    const dirName = path.basename(resolvedDir)
    seenDirs.add(dirName)

    const discovered = discoveredPlugins.get(dirName)
    if (!discovered) {
      errors.push(`${ectx}: source "${entry.source}" does not match a discovered plugin directory`)
      continue
    }
    if (entry.name !== discovered.name) {
      errors.push(`${ectx}: name "${entry.name}" disagrees with plugin.json name "${discovered.name}"`)
    }
    if (entry.version !== discovered.version) {
      errors.push(`${ectx}: version "${entry.version}" disagrees with plugin.json version "${discovered.version}"`)
    }

    // Reject unpinned mutable branch/ref fields anywhere on the entry.
    for (const refKey of ["branch", "ref", "tag", "commit"]) {
      const val = entry[refKey]
      if (typeof val === "string" && FORBIDDEN_MUTABLE_REFS.has(val.toLowerCase())) {
        errors.push(`${ectx}: forbidden mutable ref "${val}" in field "${refKey}"`)
      }
      if (refKey === "commit" && val !== undefined && !COMMIT_SHA_RE.test(String(val))) {
        errors.push(`${ectx}: commit must be a 40-char lowercase hex SHA`)
      }
    }
    if (entry.upstreamPin !== undefined) {
      if (
        !isPlainObject(entry.upstreamPin) ||
        typeof entry.upstreamPin.commit !== "string" ||
        !COMMIT_SHA_RE.test(entry.upstreamPin.commit)
      ) {
        errors.push(`${ectx}: upstreamPin.commit must be a 40-char lowercase hex SHA`)
      }
    }
    if (typeof entry.repository === "string" && /\/tree\/(?:main|master|HEAD)\b/.test(entry.repository)) {
      errors.push(`${ectx}: repository URL must not point to mutable branch (${entry.repository})`)
    }

    if (!isPlainObject(entry.integrity)) {
      errors.push(`${ectx}: missing integrity block`)
    } else {
      if (entry.integrity.treeDigestFormat !== "ouro-plugin-tree/1") {
        errors.push(`${ectx}: integrity.treeDigestFormat must be "ouro-plugin-tree/1"`)
      }
      if (typeof entry.integrity.sha256 !== "string" || !SHA256_HEX_RE.test(entry.integrity.sha256)) {
        errors.push(`${ectx}: integrity.sha256 must be 64 lowercase hex chars`)
      } else if (entry.integrity.sha256 !== discovered.digest.sha256) {
        errors.push(
          `${ectx}: integrity.sha256 mismatch (marketplace=${entry.integrity.sha256}, actual=${discovered.digest.sha256})`,
        )
      }
      if (entry.integrity.fileCount !== discovered.digest.fileCount) {
        errors.push(
          `${ectx}: integrity.fileCount mismatch (marketplace=${entry.integrity.fileCount}, actual=${discovered.digest.fileCount})`,
        )
      }
    }
  }

  for (const dirName of discoveredPlugins.keys()) {
    if (!seenDirs.has(dirName)) {
      errors.push(`plugins/marketplace.json: missing catalog entry for plugin directory "${dirName}"`)
    }
  }
}

export function validateRepo(repoRoot = DEFAULT_REPO_ROOT, options = {}) {
  const { checkDocs = true } = options
  const errors = []
  const pluginsRoot = path.join(repoRoot, "plugins")
  if (!fs.existsSync(pluginsRoot) || !fs.lstatSync(pluginsRoot).isDirectory()) {
    return { ok: false, errors: ["missing plugins/ directory"], summary: null }
  }
  const pluginsRootReal = fs.realpathSync(pluginsRoot)
  const discoveredPlugins = new Map()
  const filesToPrivacyScan = []

  const entries = fs
    .readdirSync(pluginsRootReal, { withFileTypes: true })
    .sort((a, b) => a.name.localeCompare(b.name))

  for (const entry of entries) {
    const full = path.join(pluginsRootReal, entry.name)
    if (entry.isFile() && entry.name === "marketplace.json") {
      filesToPrivacyScan.push(full)
      continue
    }
    if (!entry.isDirectory()) continue

    const pluginLabel = `plugins/${entry.name}`
    const pluginRootReal = fs.realpathSync(full)
    if (!isWithinRoot(pluginsRootReal, pluginRootReal)) {
      errors.push(`${pluginLabel}: plugin directory escapes plugins/ root`)
      continue
    }

    const rootManifestPath = path.join(pluginRootReal, "plugin.json")
    const claudeManifestPath = path.join(pluginRootReal, ".claude-plugin", "plugin.json")
    const mcpPath = path.join(pluginRootReal, "mcp.json")
    const dotMcpPath = path.join(pluginRootReal, ".mcp.json")

    const rootManifest = readJsonFile(rootManifestPath, `${pluginLabel}/plugin.json`, errors)
    const claudeManifest = readJsonFile(claudeManifestPath, `${pluginLabel}/.claude-plugin/plugin.json`, errors)
    if (rootManifest) validatePluginManifest(rootManifest, `${pluginLabel}/plugin.json`, pluginRootReal, errors)
    if (claudeManifest) validatePluginManifest(claudeManifest, `${pluginLabel}/.claude-plugin/plugin.json`, pluginRootReal, errors)
    if (rootManifest && claudeManifest && !deepEqual(rootManifest, claudeManifest)) {
      errors.push(`${pluginLabel}: plugin.json and .claude-plugin/plugin.json must parse equal for ouro-tools compatibility`)
    }

    if (fs.existsSync(dotMcpPath)) {
      errors.push(`${pluginLabel}: do not ship duplicate .mcp.json alongside mcp.json (causes DuplicateMcpServer in ouro-tools)`)
    }
    const mcpJson = readJsonFile(mcpPath, `${pluginLabel}/mcp.json`, errors)
    if (mcpJson) {
      validateMcpJson(mcpJson, `${pluginLabel}/mcp.json`, pluginRootReal, errors)
      if (rootManifest?.name === "hackamore" && isPlainObject(mcpJson.mcpServers)) {
        if (Object.keys(mcpJson.mcpServers).length !== 1) {
          errors.push(`${pluginLabel}/mcp.json: hackamore bridge must declare exactly one MCP server`)
        }
      }
    }

    const skills = validateSkillsDir(pluginRootReal, pluginLabel, errors)

    const contractRel = rootManifest?.extensions?.["bot.ouro.plugin"]?.toolContract
    if (typeof contractRel === "string" && contractRel.startsWith("./")) {
      const contractPath = path.resolve(pluginRootReal, contractRel)
      if (fs.existsSync(contractPath) && isWithinRoot(pluginRootReal, fs.realpathSync(contractPath))) {
        validateToolContract(contractPath, rootManifest.name, errors)
      }
    } else {
      errors.push(`${pluginLabel}: missing extensions["bot.ouro.plugin"].toolContract`)
    }

    let digest
    try {
      digest = computeTreeDigest(pluginRootReal)
      for (const [, absFile] of digest.files) {
        filesToPrivacyScan.push(absFile)
      }
    } catch (err) {
      errors.push(`${pluginLabel}: tree digest failed (${err.message})`)
      continue
    }

    discoveredPlugins.set(entry.name, {
      dir: entry.name,
      name: rootManifest?.name ?? entry.name,
      version: rootManifest?.version ?? "",
      skills,
      digest,
    })
  }

  validateMarketplace(pluginsRootReal, discoveredPlugins, errors)

  if (checkDocs) {
    const cutoverDoc = path.join(repoRoot, "docs", "migrations", "v1-to-v2-cutover.md")
    if (!fs.existsSync(cutoverDoc)) {
      errors.push("missing docs/migrations/v1-to-v2-cutover.md")
    } else {
      filesToPrivacyScan.push(cutoverDoc)
    }
  }

  scanPrivacyHygiene(filesToPrivacyScan, repoRoot, errors)

  return {
    ok: errors.length === 0,
    errors,
    summary: {
      pluginCount: discoveredPlugins.size,
      plugins: [...discoveredPlugins.values()].map((p) => ({
        dir: p.dir,
        name: p.name,
        version: p.version,
        skills: p.skills,
        sha256: p.digest.sha256,
        fileCount: p.digest.fileCount,
      })),
      scannedFiles: filesToPrivacyScan.length,
    },
  }
}

function copyTree(src, dst) {
  fs.mkdirSync(dst, { recursive: true })
  for (const entry of fs.readdirSync(src, { withFileTypes: true })) {
    const from = path.join(src, entry.name)
    const to = path.join(dst, entry.name)
    if (entry.isDirectory()) copyTree(from, to)
    else if (entry.isFile()) fs.copyFileSync(from, to)
  }
}

function runSelfTest() {
  const cases = [
    {
      name: "rejects path traversal in extensions.bot.ouro.plugin.toolContract (§4.1)",
      mutate(tmp) {
        const p = path.join(tmp, "plugins", "rsvp", "plugin.json")
        const c = path.join(tmp, "plugins", "rsvp", ".claude-plugin", "plugin.json")
        const j = JSON.parse(fs.readFileSync(p, "utf8"))
        j.extensions["bot.ouro.plugin"].toolContract = "../outside.json"
        fs.writeFileSync(p, JSON.stringify(j, null, 2))
        fs.writeFileSync(c, JSON.stringify(j, null, 2))
      },
      expectMatch: /§4\.1|path traversal/i,
    },
    {
      name: "rejects unknown top-level field in plugin.json",
      mutate(tmp) {
        const p = path.join(tmp, "plugins", "rsvp", "plugin.json")
        const c = path.join(tmp, "plugins", "rsvp", ".claude-plugin", "plugin.json")
        const j = JSON.parse(fs.readFileSync(p, "utf8"))
        j.rogueField = true
        fs.writeFileSync(p, JSON.stringify(j, null, 2))
        fs.writeFileSync(c, JSON.stringify(j, null, 2))
      },
      expectMatch: /unknown top-level field "rogueField"/i,
    },
    {
      name: "rejects divergent plugin.json vs .claude-plugin/plugin.json",
      mutate(tmp) {
        const c = path.join(tmp, "plugins", "rsvp", ".claude-plugin", "plugin.json")
        const j = JSON.parse(fs.readFileSync(c, "utf8"))
        j.version = "9.9.9"
        fs.writeFileSync(c, JSON.stringify(j, null, 2))
      },
      expectMatch: /must parse equal/i,
    },
    {
      name: "rejects reserved PLUGIN_ROOT in mcp.json env",
      mutate(tmp) {
        const m = path.join(tmp, "plugins", "rsvp", "mcp.json")
        const j = JSON.parse(fs.readFileSync(m, "utf8"))
        j.mcpServers.rsvp.env = { PLUGIN_ROOT: "/tmp" }
        fs.writeFileSync(m, JSON.stringify(j, null, 2))
      },
      expectMatch: /must not override reserved "PLUGIN_ROOT"/i,
    },
    {
      name: "rejects person-only action leaked into tools[]",
      mutate(tmp) {
        const t = path.join(tmp, "plugins", "commerce", "contracts", "mcp-tools.json")
        const j = JSON.parse(fs.readFileSync(t, "utf8"))
        j.tools.push({
          id: "bad_person_only_tool",
          name: "bad_person_only_tool",
          label: "Bad",
          description: "Should never be in tools",
          agent: "Should never be in tools",
          consent: "person-only",
          when: "Never",
          inputSchema: { type: "object", properties: {} },
          annotations: { readOnlyHint: false },
          errors: [{ code: "x", means: "y", fix: "z" }],
        })
        fs.writeFileSync(t, JSON.stringify(j, null, 2))
      },
      expectMatch: /person-only actions MUST NOT appear in tools\[\]/i,
    },
    {
      name: "rejects corrupted SHA-256 digest in marketplace.json",
      mutate(tmp) {
        const m = path.join(tmp, "plugins", "marketplace.json")
        const j = JSON.parse(fs.readFileSync(m, "utf8"))
        j.plugins[0].integrity.sha256 = "0".repeat(64)
        fs.writeFileSync(m, JSON.stringify(j, null, 2))
      },
      expectMatch: /integrity\.sha256 mismatch/i,
    },
    {
      name: "rejects unpinned mutable branch ref in marketplace.json",
      mutate(tmp) {
        const m = path.join(tmp, "plugins", "marketplace.json")
        const j = JSON.parse(fs.readFileSync(m, "utf8"))
        j.plugins[0].branch = "main"
        fs.writeFileSync(m, JSON.stringify(j, null, 2))
      },
      expectMatch: /forbidden mutable ref "main"/i,
    },
    {
      name: "rejects SKILL.md directory/name mismatch and multi-line block scalar",
      mutate(tmp) {
        const s = path.join(tmp, "plugins", "rsvp", "skills", "rsvp-triage", "SKILL.md")
        fs.writeFileSync(s, "---\nname: wrong-name\ndescription: |\n  multiline\n---\nBody\n")
      },
      expectMatch: /multi-line YAML block scalar|must match directory/i,
    },
    {
      name: "rejects unterminated quoted scalar in SKILL.md frontmatter",
      mutate(tmp) {
        const s = path.join(tmp, "plugins", "rsvp", "skills", "rsvp-triage", "SKILL.md")
        fs.writeFileSync(s, "---\nname: rsvp-triage\ndescription: \"unterminated\n---\nBody\n")
      },
      expectMatch: /unterminated or mismatched quoted value/i,
    },
    {
      name: "accepts IPv6 loopback http://[::1] and rejects non-loopback http:// in mcp.json",
      mutate(tmp) {
        const m = path.join(tmp, "plugins", "rsvp", "mcp.json")
        const j = JSON.parse(fs.readFileSync(m, "utf8"))
        j.mcpServers.localIpv6 = { type: "streamable-http", url: "http://[::1]:8080/mcp" }
        j.mcpServers.badHttp = { type: "streamable-http", url: "http://example.com/mcp" }
        fs.writeFileSync(m, JSON.stringify(j, null, 2))
      },
      expectMatch: /mcpServers\.badHttp: non-loopback endpoints must use https/i,
      forbidMatch: /mcpServers\.localIpv6/i,
    },
    {
      name: "rejects privacy/internal-string leak",
      mutate(tmp) {
        const d = path.join(tmp, "docs", "migrations", "v1-to-v2-cutover.md")
        fs.appendFileSync(d, "\nDo not leak host 192.168.1.42 or corp.microsoft.com.\n")
      },
      expectMatch: /privacy-hygiene/i,
    },
  ]

  const failures = []
  for (const testCase of cases) {
    const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-v2-plugins-selftest-"))
    try {
      copyTree(path.join(DEFAULT_REPO_ROOT, "plugins"), path.join(tmp, "plugins"))
      copyTree(path.join(DEFAULT_REPO_ROOT, "docs", "migrations"), path.join(tmp, "docs", "migrations"))
      testCase.mutate(tmp)
      const res = validateRepo(tmp)
      if (res.ok) {
        failures.push(`FAIL [${testCase.name}]: expected validation failure but passed`)
      } else if (!res.errors.some((e) => testCase.expectMatch.test(e))) {
        failures.push(`FAIL [${testCase.name}]: unexpected errors: ${res.errors.join("; ")}`)
      } else if (testCase.forbidMatch && res.errors.some((e) => testCase.forbidMatch.test(e))) {
        failures.push(`FAIL [${testCase.name}]: forbidden error matched: ${res.errors.join("; ")}`)
      }
    } finally {
      fs.rmSync(tmp, { recursive: true, force: true })
    }
  }

  if (failures.length > 0) {
    for (const f of failures) process.stderr.write(`${f}\n`)
    process.exit(1)
  }
  process.stdout.write(`validate-v2-plugins self-test: PASS (${cases.length}/${cases.length} negative cases caught)\n`)
}

function main() {
  const args = process.argv.slice(2)
  if (args.includes("--self-test")) {
    runSelfTest()
    return
  }
  const result = validateRepo(DEFAULT_REPO_ROOT)
  if (args.includes("--json")) {
    process.stdout.write(`${JSON.stringify(result, null, 2)}\n`)
  } else if (result.ok) {
    process.stdout.write(
      `validate-v2-plugins: PASS (${result.summary.pluginCount} plugins, ${result.summary.scannedFiles} files verified)\n`,
    )
    for (const p of result.summary.plugins) {
      process.stdout.write(`  - ${p.dir} (${p.name}@${p.version}) sha256=${p.sha256.slice(0, 16)}... skills=[${p.skills.join(", ")}]\n`)
    }
  } else {
    process.stderr.write(`validate-v2-plugins: FAIL (${result.errors.length} errors)\n`)
    for (const err of result.errors) {
      process.stderr.write(`  - ${err}\n`)
    }
  }
  if (!result.ok) process.exit(1)
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  main()
}
