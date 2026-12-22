#!/usr/bin/env node
// Sanctuary media MCP server — the Butler's media surface.
//
// Design authority: the Butler's own tool-surface spec (Telegram msgs 1700-1713, 2026-09-19).
// Two hard constraints it set, enforced here:
//   1. Anything deterministic lives in the tool, not in the agent's reasoning.
//   2. No "call A, parse it, build B" — every return payload carries the cross-reference
//      fields needed to answer the obvious follow-up without a second call.
//
// Protocol: JSON-RPC 2.0 over stdio, newline framed, MCP 2024-11-05.

import { appendFileSync, mkdirSync, readFileSync, renameSync, writeFileSync } from "node:fs"
import { dirname, join } from "node:path"
import { fileURLToPath, pathToFileURL } from "node:url"

// Where this server's files live inside the bundle it ships in (this file is <bundle>/mcp/media-mcp.mjs).
// Derived from the script's own location, so a bundle mounted as sanctuary.ouro or butler.ouro finds its own files.
export function bundleMediaPaths(moduleUrl) {
  const bundleRoot = dirname(dirname(fileURLToPath(moduleUrl)))
  return {
    bundleRoot,
    credentials: join(bundleRoot, "mcp", "media-credentials.json"),
    progress: join(bundleRoot, "state", "media", "download-progress.json"),
    qualityAudit: join(bundleRoot, "state", "media", "quality-profile-audit.ndjson"),
  }
}
const BUNDLE_PATHS = bundleMediaPaths(import.meta.url)

const CRED_PATH = process.env.SANCTUARY_MEDIA_CREDENTIALS ?? BUNDLE_PATHS.credentials

// Credentials are host-specific and deliberately NOT packaged. A fresh install
// has none, and the server must still start and list its tools — otherwise the
// whole MCP server fails to connect and the agent silently loses the surface.
// Missing credentials become a named, reportable per-call failure instead.
let cred = null
let credError = null
try {
  cred = JSON.parse(readFileSync(CRED_PATH, "utf8"))
} catch (e) {
  credError = `Media credentials are unavailable at ${CRED_PATH} (${e.code ?? e.message}). The media tools cannot reach Jellyseerr/Sonarr/Radarr/Prowlarr until that file is created.`
}

const SEERR = cred?.jellyseerr ?? { url: "", apiKey: "" }
const SONARR = cred?.sonarr ?? { url: "", apiKey: "" }
const RADARR = cred?.radarr ?? { url: "", apiKey: "" }
const PROWLARR = cred?.prowlarr ?? { url: "", apiKey: "" }
// The household's Jellyfin web address: the credential file wins, then house/house.json.
// With neither, search results carry no play link rather than a guessed one.
function houseJellyfinWebUrl() {
  try {
    const house = JSON.parse(readFileSync(new URL("../house/house.json", pathToFileURL(CRED_PATH)), "utf8"))
    return typeof house?.jellyfinWebUrl === "string" ? house.jellyfinWebUrl : ""
  } catch {
    return ""
  }
}
const JELLYFIN_WEB = String(cred?.jellyfinWebUrl ?? houseJellyfinWebUrl()).replace(/\/+$/u, "")
// Optional: when the credential file carries { jellyfin: { url, apiKey } } the library
// is searched in Jellyfin too. Absent, title resolution uses Sonarr and Radarr only.
const JELLYFIN = cred?.jellyfin ?? { url: "", apiKey: "" }

const TIMEOUT_MS = 45_000
// Interactive release search queries every indexer live and can take minutes.
const SEARCH_TIMEOUT_MS = 180_000

// ---------------------------------------------------------------- http helpers

async function req(base, path, { key, header = "X-Api-Key", method = "GET", body, query, timeoutMs = TIMEOUT_MS } = {}) {
  let url = `${base}${path}`
  if (query) {
    const parts = Object.entries(query)
      .filter(([, v]) => v !== undefined && v !== null && v !== "")
      // encodeURIComponent, not URLSearchParams: Jellyseerr rejects '+' for spaces. It also rejects the reserved
      // characters encodeURIComponent leaves alone, so "SIX: The Musical Live!" needs its '!' encoded too.
      .map(([k, v]) => `${encodeURIComponent(k)}=${encodeURIComponent(String(v)).replace(/[!'()*]/gu, (c) => `%${c.charCodeAt(0).toString(16).toUpperCase()}`)}`)
    if (parts.length) url += `?${parts.join("&")}`
  }
  const headers = { [header]: key, Accept: "application/json" }
  if (body !== undefined) headers["Content-Type"] = "application/json"
  let res
  try {
    res = await fetch(url, { method, headers, body: body === undefined ? undefined : JSON.stringify(body), signal: AbortSignal.timeout(timeoutMs) })
  } catch (e) {
    throw new ServiceError(`${serviceOf(base)}_unreachable`, `${serviceOf(base)} did not respond: ${e.name === "TimeoutError" ? "timeout" : e.message}`)
  }
  if (!res.ok) {
    const text = await res.text().catch(() => "")
    throw new ServiceError(`${serviceOf(base)}_http_${res.status}`, `${serviceOf(base)} returned ${res.status}${text ? `: ${text.slice(0, 200)}` : ""}`)
  }
  if (res.status === 204) return null
  // Sonarr/Radarr answer some DELETEs with 200 and an empty body; that is success, not a parse failure.
  const raw = await res.text()
  return raw.trim() ? JSON.parse(raw) : null
}

function serviceOf(base) {
  if (base === SEERR.url) return "jellyseerr"
  if (base === SONARR.url) return "sonarr"
  if (base === RADARR.url) return "radarr"
  if (base === PROWLARR.url) return "prowlarr"
  if (JELLYFIN.url && base === JELLYFIN.url) return "jellyfin"
  return "service"
}

class ServiceError extends Error {
  constructor(code, message) { super(message); this.code = code }
}

const seerr = (path, opts = {}) => req(SEERR.url, `/api/v1${path}`, { key: SEERR.apiKey, ...opts })
// Long enough that an ordinary slow start is not called dead, short enough that
// nobody waits a day for a release that was never going to arrive.
const STALL_AFTER_HOURS = 6

const sonarr = (path, opts = {}) => req(SONARR.url, `/api/v3${path}`, { key: SONARR.apiKey, ...opts })
const radarr = (path, opts = {}) => req(RADARR.url, `/api/v3${path}`, { key: RADARR.apiKey, ...opts })
const prowlarr = (path, opts = {}) => req(PROWLARR.url, `/api/v1${path}`, { key: PROWLARR.apiKey, ...opts })

// ------------------------------------------------------------------ mapping

const REQUEST_STATUS = { 1: "pending_approval", 2: "approved", 3: "declined", 4: "failed" }

const TMDB_GENRES = {
  28: "Action", 12: "Adventure", 16: "Animation", 35: "Comedy", 80: "Crime", 99: "Documentary",
  18: "Drama", 10751: "Family", 14: "Fantasy", 36: "History", 27: "Horror", 10402: "Music",
  9648: "Mystery", 10749: "Romance", 878: "Science Fiction", 10770: "TV Movie", 53: "Thriller",
  10752: "War", 37: "Western", 10759: "Action & Adventure", 10762: "Kids", 10763: "News",
  10764: "Reality", 10765: "Sci-Fi & Fantasy", 10766: "Soap", 10767: "Talk", 10768: "War & Politics",
}

function genreNames(item) {
  const ids = item.genreIds ?? (item.genres ?? []).map((g) => g.id)
  return ids.map((id) => TMDB_GENRES[id]).filter(Boolean)
}

// Shelf state comes from Radarr/Sonarr as read now (a file on disk, else a queue row), never from Jellyseerr's
// cached media status, which on 2026-12-19 still said The Trouble With Harry was downloading after it was imported.
const shelfStateOf = (c) => (!c ? "not_on_shelf" : c.has_file ? "available" : c.queued ? "downloading" : `in_${c.source}_not_downloading`)
const shelfOf = (library, kind, tmdbId, tvdbId) => (!library ? "unknown_library_unreadable"
  : shelfStateOf(library.find((c) => c.kind === kind && ((tmdbId && c.tmdb_id === tmdbId) || (tvdbId && c.tvdb_id === tvdbId)))))
const serviceIds = (kind, m) => ({ tvdb_id: m?.tvdbId ?? null, sonarr_id: kind === "series" ? (m?.externalServiceId ?? null) : null, radarr_id: kind === "movie" ? (m?.externalServiceId ?? null) : null })

// A request exists only if Jellyseerr lists one; the media status is not a request.
function requestStateOf(info) {
  if (!Array.isArray(info.requests)) return info.status ? "unknown_check_media_request_status" : "never_requested"
  if (info.requests.length === 0) return "never_requested"
  return REQUEST_STATUS[info.requests[info.requests.length - 1].status] ?? "requested"
}

export function shelfItem(item, library) {
  const kind = item.mediaType === "tv" ? "series" : item.mediaType === "movie" ? "movie" : (item.firstAirDate ? "series" : "movie")
  const date = item.releaseDate ?? item.firstAirDate ?? ""
  const info = item.mediaInfo ?? {}
  const status = shelfOf(library, kind, item.id, info.tvdbId)
  return {
    title: item.title ?? item.name ?? null,
    year: date ? Number(date.slice(0, 4)) : null,
    kind,
    tmdb_id: item.id ?? null,
    ...serviceIds(kind, info),
    genres: genreNames(item),
    overview: typeof item.overview === "string" ? item.overview.slice(0, 400) : null,
    // The two fields that stop a second call:
    on_shelf: library ? status === "available" : null,
    shelf_state: status,
    request_state: requestStateOf(info),
    poster_path: item.posterPath ? `https://image.tmdb.org/t/p/w500${item.posterPath}` : null,
    vote_average: item.voteAverage ?? null,
  }
}

// ------------------------------------------------------- title resolution
//
// One resolver for every tool that takes a title. A title typed from memory is
// rarely the catalogue's title: "chef" is "The Chef Show", "chef shwo" is a typo.
// The 2026-09-29 failure was a library search that required the whole title and
// so reported a tracked series as nonexistent. Matching is therefore partial and
// typo-tolerant, in-library candidates always come first, and the TVDB/TMDB
// lookup only runs when the library has nothing.

export function normalizeTitle(s) {
  return String(s ?? "")
    .normalize("NFKD").replace(/[\u0300-\u036f]/g, "")
    .toLowerCase().replace(/&/g, " and ").replace(/['\u2019]/g, "")
    .replace(/[^a-z0-9]+/g, " ").trim().replace(/^the /, "")
}

// Optimal-string-alignment distance: an adjacent swap ("shwo") costs one edit.
function editDistance(a, b) {
  const d = Array.from({ length: a.length + 1 }, (_, i) => [i, ...Array(b.length).fill(0)])
  for (let j = 1; j <= b.length; j += 1) d[0][j] = j
  for (let i = 1; i <= a.length; i += 1) {
    for (let j = 1; j <= b.length; j += 1) {
      d[i][j] = Math.min(d[i - 1][j] + 1, d[i][j - 1] + 1, d[i - 1][j - 1] + (a[i - 1] === b[j - 1] ? 0 : 1))
      if (i > 1 && j > 1 && a[i - 1] === b[j - 2] && a[i - 2] === b[j - 1]) d[i][j] = Math.min(d[i][j], d[i - 2][j - 2] + 1)
    }
  }
  return d[a.length][b.length]
}

const MATCH_RANK = { exact: 0, prefix: 1, token: 2, fuzzy: 3 }

// Returns "exact" | "prefix" | "token" | "fuzzy" | null.
export function matchKind(query, title) {
  const nq = normalizeTitle(query)
  const nt = normalizeTitle(title)
  if (!nq || !nt) return null
  if (nq === nt) return "exact"
  if (nt.startsWith(nq)) return "prefix"
  const qt = nq.split(" ")
  const tt = nt.split(" ")
  if (qt.every((q) => tt.some((t) => t === q || (q.length >= 3 && t.includes(q))))) return "token"
  if (nq.length >= 3 && nt.includes(nq)) return "token"
  // Typos. Short tokens must be exact; a 4-letter token may only be fuzzy when
  // another query token already matched exactly, so "chef" never drifts to "chess".
  const exactHit = (q) => tt.includes(q)
  const fuzzyHit = (q) => tt.some((t) => {
    if (q.length < 4 || t.length < 4) return false
    const tol = q.length >= 8 ? 2 : 1
    return editDistance(q, t) <= tol
  })
  const anyExact = qt.some(exactHit)
  const ok = qt.every((q) => exactHit(q) || (fuzzyHit(q) && (q.length >= 5 || (qt.length > 1 && anyExact))))
  return ok ? "fuzzy" : null
}

function rankCandidates(term, items) {
  return items
    .map((c) => ({ ...c, match: matchKind(term, c.title) }))
    .filter((c) => c.match)
    .sort((x, y) => MATCH_RANK[x.match] - MATCH_RANK[y.match]
      || Math.abs(normalizeTitle(x.title).length - normalizeTitle(term).length) - Math.abs(normalizeTitle(y.title).length - normalizeTitle(term).length))
}

// has_file and monitored let a reject_file be checked afterwards: file gone, still monitored, so a better copy comes.
const libraryCandidate = (kind, i, queued) => ({ kind, source: kind === "series" ? "sonarr" : "radarr", service_id: i.id, title: i.title,
  year: i.year ?? null, tmdb_id: i.tmdbId ?? null, tvdb_id: i.tvdbId ?? null, in_library: true, queued,
  has_file: kind === "series" ? (i.statistics?.episodeFileCount ?? 0) > 0 : i.hasFile === true, monitored: i.monitored === true,
  overview: typeof i.overview === "string" ? i.overview : null })

// Radarr's and Sonarr's titles and queues, read now. One being down is a note, not a hidden half; both down throws.
export async function readLibrary(kind = "any") {
  const read = async (k) => {
    const [list, queue] = await Promise.all([arrFor(k)(k === "series" ? "/series" : "/movie"), itemQueue(k)])
    return (Array.isArray(list) ? list : []).map((i) => libraryCandidate(k, i, queue.some((r) => (r.seriesId ?? r.movieId) === i.id)))
  }
  const settled = await Promise.allSettled(kind === "any" ? [read("series"), read("movie")] : [read(kind)])
  if (settled.every((r) => r.status === "rejected")) throw settled[0].reason
  return Object.defineProperty(settled.flatMap((r) => (r.status === "fulfilled" ? r.value : [])), "notes",
    { value: settled.flatMap((r) => (r.status === "rejected" ? [`library_unavailable: ${r.reason?.message ?? r.reason}`] : [])) })
}

// Subject matching. People name a film by what it is about as often as by its title: on 2026-11-19 Ari asked for
// "that new holmes documentary", which was Radarr 1061, You Can See Everything, and a title-only search said it had
// never been requested. So after the title matches come tracked items whose overview contains every distinctive
// word of the query. They are labelled match "subject" with the overview text, and nothing acts on one by itself.
const SUBJECT_STOP = new Set(["new", "newest", "latest", "recent", "old", "documentary", "documentaries", "doc", "docu",
  "docuseries", "film", "films", "movie", "movies", "show", "shows", "series", "season", "episode", "that", "this",
  "about", "with", "from", "asked", "wanted", "requested", "thing", "your", "mine"])

function subjectTokens(term) {
  return normalizeTitle(term).split(" ").filter((t) => t.length >= 4 && !SUBJECT_STOP.has(t))
}

const candidateKey = (c) => `${c.kind}:${c.service_id ?? c.jellyfin_id ?? c.title}`

function subjectMatches(term, items, titled) {
  const tokens = subjectTokens(term)
  if (!tokens.length) return []
  const taken = new Set(titled.map(candidateKey))
  return items
    .filter((i) => i.overview && !taken.has(candidateKey(i)))
    .filter((i) => { const words = new Set(normalizeTitle(i.overview).split(" ")); return tokens.every((t) => words.has(t)) })
    .map((i) => ({ ...i, match: "subject", matched_overview: i.overview.slice(0, 240) }))
}

// Every library item whose title matches, best first. Sonarr and Radarr are the
// source of truth for what is tracked; Jellyfin (when configured) adds what is
// on the shelf and marks items it shares with them.
export async function findLibraryCandidates(term, kind = "any", library) {
  const tracked = library ?? await readLibrary(kind)
  const items = [...tracked], notes = [...tracked.notes]
  if (JELLYFIN.url && JELLYFIN.apiKey) {
    try {
      const body = await req(JELLYFIN.url, "/Items", { key: JELLYFIN.apiKey, header: "X-Emby-Token",
        query: { searchTerm: term, IncludeItemTypes: kind === "series" ? "Series" : kind === "movie" ? "Movie" : "Series,Movie", Recursive: true, Limit: 25 } })
      for (const j of body?.Items ?? []) {
        const k = j.Type === "Series" ? "series" : "movie"
        const tmdb = Number(j.ProviderIds?.Tmdb ?? j.ProviderIds?.tmdb) || null
        const twin = items.find((i) => i.kind === k && ((tmdb && i.tmdb_id === tmdb) || normalizeTitle(i.title) === normalizeTitle(j.Name)))
        if (twin) twin.in_jellyfin = true
        else items.push({ kind: k, source: "jellyfin", service_id: null, jellyfin_id: j.Id ?? null, title: j.Name, year: j.ProductionYear ?? null,
          tmdb_id: tmdb, tvdb_id: null, in_library: true, in_jellyfin: true, has_file: true })
      }
    } catch (e) {
      notes.push(`jellyfin_unavailable: ${e.message}`)
    }
  }
  const titled = rankCandidates(term, items)
  const ranked = [...titled, ...subjectMatches(term, items, titled)].map(({ overview, ...c }) => c)
  if (notes.length) Object.defineProperty(ranked, "notes", { value: notes, enumerable: false })
  return ranked
}

// The catalogue fallback, used only when the library has no candidate. These are
// titles Sonarr/Radarr could add, so they are labelled not_in_library.
export async function lookupCandidates(term, kind = "any") {
  const out = []
  const jobs = []
  if (kind !== "movie") jobs.push(sonarr("/series/lookup", { query: { term } }).then((l) => (Array.isArray(l) ? l : []).forEach((i) => out.push({ kind: "series", source: "sonarr_lookup", service_id: i.id ?? null, title: i.title, year: i.year ?? null, tmdb_id: i.tmdbId ?? null, tvdb_id: i.tvdbId ?? null, in_library: Boolean(i.id), match: matchKind(term, i.title) ?? "lookup" }))).catch(() => {}))
  if (kind !== "series") jobs.push(radarr("/movie/lookup", { query: { term } }).then((l) => (Array.isArray(l) ? l : []).forEach((i) => out.push({ kind: "movie", source: "radarr_lookup", service_id: i.id ?? null, title: i.title, year: i.year ?? null, tmdb_id: i.tmdbId ?? null, tvdb_id: null, in_library: Boolean(i.id), match: matchKind(term, i.title) ?? "lookup" }))).catch(() => {}))
  await Promise.all(jobs)
  return out.sort((x, y) => (MATCH_RANK[x.match] ?? 4) - (MATCH_RANK[y.match] ?? 4)).slice(0, 10)
}

// In-library candidates first; the lookup fallback only when there are none.
export async function resolveTitle(term, kind = "any", tracked) {
  const library = await findLibraryCandidates(term, kind, tracked)
  if (library.length) return { library_matches: library, lookup_candidates: [], not_in_library: false, notes: library.notes ?? [] }
  const lookup = (await lookupCandidates(term, kind)).filter((c) => !c.in_library).map((c) => ({ ...c, not_in_library: true }))
  return { library_matches: [], lookup_candidates: lookup, not_in_library: true, notes: [] }
}

// ------------------------------------------------------------- tool: search

export async function mediaSearch(a) {
  const kind = a.kind ?? "any"
  const limit = Math.min(Math.max(a.limit ?? 12, 1), 20)
  const onShelf = a.on_shelf // true | false | undefined(any)
  const library = await readLibrary(kind).catch(() => null)
  let raw = []
  let source

  if (a.query) {
    source = "title_search"
    const body = await seerr("/search", { query: { query: a.query, page: 1 } })
    raw = body.results ?? []
  } else {
    source = "discover"
    const keywordIds = []
    for (const kw of a.keywords ?? []) {
      const hit = await seerr("/search/keyword", { query: { query: kw, page: 1 } })
      const exact = (hit.results ?? []).find((k) => k.name.toLowerCase() === kw.toLowerCase()) ?? (hit.results ?? [])[0]
      if (exact) keywordIds.push(exact.id)
    }
    const genreIds = (a.genres ?? [])
      .map((name) => Number(Object.entries(TMDB_GENRES).find(([, v]) => v.toLowerCase() === String(name).toLowerCase())?.[0]))
      .filter((n) => Number.isFinite(n))
    const [yMin, yMax] = a.year_range ?? []
    const paths = kind === "series" ? ["/discover/tv"] : kind === "movie" ? ["/discover/movies"] : ["/discover/movies", "/discover/tv"]
    // One page of discover is ~20 popular titles, of which only a couple are
    // usually on this shelf — answering "what cozy autumn films do we own?" from
    // that reads as though the shelf is nearly empty. When the caller filters by
    // shelf state, walk further pages until enough matches accumulate.
    const maxPages = onShelf === undefined ? 1 : 5
    for (const p of paths) {
      const isTv = p.endsWith("/tv")
      for (let page = 1; page <= maxPages; page += 1) {
        const q = { page, sortBy: a.sort === "release_year" ? "primary_release_date.desc" : "popularity.desc" }
        if (genreIds.length) q.genre = genreIds.join(",")
        if (keywordIds.length) q.keywords = keywordIds.join(",")
        if (yMin) q[isTv ? "firstAirDateGte" : "primaryReleaseDateGte"] = `${yMin}-01-01`
        if (yMax) q[isTv ? "firstAirDateLte" : "primaryReleaseDateLte"] = `${yMax}-12-31`
        const body = await seerr(p, { query: q })
        const results = body.results ?? []
        raw.push(...results.map((r) => ({ ...r, mediaType: isTv ? "tv" : "movie" })))
        const matchesSoFar = raw.filter((r) => shelfItem(r, library).on_shelf === onShelf).length
        if (results.length === 0 || page >= (body.totalPages ?? 1) || matchesSoFar >= limit) break
      }
    }
  }

  // Partial and typo-tolerant library match, so a half-remembered title still
  // finds what is tracked. Lookup candidates appear only when the library has none.
  const resolution = a.query ? await resolveTitle(a.query, kind, library ?? undefined).catch((e) => ({ library_matches: [], lookup_candidates: [], not_in_library: null, notes: [`title_resolution_failed: ${e.message}`] })) : null

  let items = raw.filter((r) => r.mediaType !== "person").map((r) => shelfItem(r, library && [...library, ...(resolution?.library_matches ?? [])]))
  if (kind !== "any") items = items.filter((i) => i.kind === kind)
  if (a.year_range) {
    const [lo, hi] = a.year_range
    items = items.filter((i) => i.year && (!lo || i.year >= lo) && (!hi || i.year <= hi))
  }
  if (onShelf !== undefined) items = items.filter((i) => i.on_shelf === onShelf)
  if (a.sort === "release_year") items.sort((x, y) => (y.year ?? 0) - (x.year ?? 0))

  return {
    source,
    matched: items.length,
    items: items.slice(0, limit),
    ...(resolution ? { library_matches: resolution.library_matches.slice(0, 10), lookup_candidates: resolution.lookup_candidates, notes: resolution.notes } : {}),
    applied_filters: { kind, year_range: a.year_range ?? null, genres: a.genres ?? [], keywords: a.keywords ?? [], on_shelf: onShelf ?? "any" },
    // So the agent never claims something is missing when the filter caused it:
    note: resolution?.library_matches.length ? "library_matches lists items already tracked in Sonarr/Radarr (or on the Jellyfin shelf) whose titles match, best first, then any whose overview names what was asked (match: subject, with matched_overview). Offer these before anything else; a subject match is a guess to confirm with the person, not a certainty."
      : items.length === 0 && resolution?.lookup_candidates.length ? "Nothing in the library matches; lookup_candidates are TVDB/TMDB titles that are not in the library."
      : items.length === 0 ? "No matches for these filters. Loosen year_range/genres/keywords before concluding the shelf lacks it." : null,
  }
}

// ------------------------------------------------------------ tool: request

// Resolve by TMDB id against the title itself rather than scanning the request
// list: this household has over a thousand requests, so a page-limited scan
// silently misses older ones and would file a duplicate.
async function findExistingRequest(tmdbId, kind) {
  const kinds = kind ? [kind] : ["movie", "series"]
  for (const k of kinds) {
    let detail
    try {
      detail = await seerr(`/${k === "series" ? "tv" : "movie"}/${tmdbId}`)
    } catch {
      continue
    }
    const info = detail?.mediaInfo
    if (!info) continue
    const requests = info.requests ?? []
    const latest = requests.length ? requests[requests.length - 1] : null
    return {
      id: latest?.id ?? null,
      status: latest?.status ?? null,
      createdAt: latest?.createdAt ?? null,
      type: k === "series" ? "tv" : "movie",
      media: { ...info, tmdbId, title: detail.title ?? detail.name ?? null },
      hasRequest: requests.length > 0,
    }
  }
  return null
}

const shelfOfTitle = async (kind, media) => shelfOf(await readLibrary(kind).catch(() => null), kind, media?.tmdbId, media?.tvdbId)

export async function mediaRequest(a) {
  let tmdbId = a.tmdb_id
  let kind = a.kind ?? "movie"
  let resolvedTitle = a.title ?? null
  let resolvedYear = a.year ?? null

  if (!tmdbId) {
    if (!a.title) throw new ServiceError("bad_arguments", "media_request needs tmdb_id, or title (year optional).")
    const body = await seerr("/search", { query: { query: a.title, page: 1 } })
    let cands = (body.results ?? []).filter((r) => r.mediaType === "movie" || r.mediaType === "tv")
    if (a.kind) cands = cands.filter((r) => (a.kind === "series" ? r.mediaType === "tv" : r.mediaType === "movie"))
    if (a.year) cands = cands.filter((r) => ((r.releaseDate ?? r.firstAirDate ?? "").slice(0, 4)) === String(a.year))
    const pick = cands[0]
    if (!pick) {
      return { resolved: false, reason: "no_tmdb_match", searched: { title: a.title, year: a.year ?? null, kind: a.kind ?? "any" },
               human_action_required: true, human_action_reason: `No TMDB match for "${a.title}"${a.year ? ` (${a.year})` : ""}. Check the title or give a year.` }
    }
    tmdbId = pick.id
    kind = pick.mediaType === "tv" ? "series" : "movie"
    resolvedTitle = pick.title ?? pick.name
    resolvedYear = Number((pick.releaseDate ?? pick.firstAirDate ?? "").slice(0, 4)) || null
  }

  const existing = await findExistingRequest(tmdbId, kind)
  // Never request a title Jellyseerr lists as available: 2.7.3 then re-saves the approved request forever (sendToRadarr <-> afterUpdate).
  if (existing?.hasRequest || existing?.media?.status === 5) {
    const shelf = await shelfOfTitle(kind, existing.media)
    return {
      resolved: true, title: resolvedTitle ?? existing.media?.title ?? null, year: resolvedYear, kind, tmdb_id: tmdbId,
      request_id: existing.id && `jellyseerr:${existing.id}`,
      approval_state: existing.hasRequest ? "already_requested" : "already_available",
      duplicate_of: existing.id && `jellyseerr:${existing.id}`,
      jellyseerr_status: REQUEST_STATUS[existing.status] ?? "unknown",
      shelf_state: shelf,
      submitted_at: existing.createdAt,
      ...serviceIds(kind, existing.media),
      note: shelf === "available" || !existing.hasRequest ? "Already on the shelf." : "Already requested; use media_request_status to see why it has not landed.",
    }
  }

  const seasons = kind === "series" ? (a.season_number ? [a.season_number] : "all") : null
  const payload = { mediaType: kind === "series" ? "tv" : "movie", mediaId: tmdbId, ...(seasons ? { seasons } : {}) }
  const created = await seerr("/request", { method: "POST", body: payload })
  return {
    resolved: true, title: resolvedTitle, year: resolvedYear, kind, tmdb_id: tmdbId,
    request_id: `jellyseerr:${created.id}`,
    approval_state: REQUEST_STATUS[created.status] ?? "submitted",
    duplicate_of: null,
    jellyseerr_status: REQUEST_STATUS[created.status] ?? "submitted",
    shelf_state: await shelfOfTitle(kind, { tmdbId, ...created.media }),
    submitted_at: created.createdAt,
    ...serviceIds(kind, created.media),
    seasons_requested: seasons,
    note: "Submitted. The indexer hunt runs next; media_request_status will show whether a release was grabbed.",
  }
}

// -------------------------------------------------- acquisition chain health

// The failure that stalled this house for three weeks: Prowlarr had zero indexers,
// so Sonarr reported "0 active indexers" and every request sat at "requested"
// forever. That must be a first-class, named answer — never something the agent
// has to infer from an empty release list.
async function chainHealth() {
  const out = { indexers: { total: 0, enabled: 0, failing: [], ok: [] }, apps: [], problems: [], healthy: true }
  try {
    const list = await prowlarr("/indexer")
    out.indexers.total = list.length
    out.indexers.enabled = list.filter((i) => i.enable).length
    const status = await prowlarr("/indexerstatus").catch(() => [])
    const disabled = new Set((status ?? []).map((s) => s.indexerId))
    for (const i of list) {
      if (!i.enable) continue
      ;(disabled.has(i.id) ? out.indexers.failing : out.indexers.ok).push(i.name)
    }
    const health = await prowlarr("/health").catch(() => [])
    for (const h of health ?? []) {
      if (h.type === "error" && /indexer/i.test(h.source ?? "")) out.problems.push({ service: "prowlarr", message: h.message })
    }
    out.apps = (await prowlarr("/applications").catch(() => [])).map((x) => ({ name: x.name, sync: x.syncLevel }))
  } catch (e) {
    out.problems.push({ service: "prowlarr", message: e.message })
  }

  if (out.indexers.total === 0) {
    out.healthy = false
    out.problems.push({ service: "prowlarr", message: "Prowlarr has zero indexers configured. Nothing can ever be found or downloaded until indexers are added." })
  } else if (out.indexers.ok.length === 0) {
    out.healthy = false
    out.problems.push({ service: "prowlarr", message: "Every enabled indexer is currently failing. Searches will return nothing." })
  }
  if (out.apps.length === 0) {
    out.healthy = false
    out.problems.push({ service: "prowlarr", message: "Prowlarr is not syncing to Sonarr/Radarr, so they have no working indexers." })
  }

  for (const [name, call] of [["sonarr", sonarr], ["radarr", radarr]]) {
    try {
      const h = await call("/health")
      for (const item of h ?? []) {
        if (/indexer/i.test(item.source ?? "") && (item.type === "error" || /unavailable/i.test(item.message ?? ""))) {
          out.problems.push({ service: name, message: item.message })
          if (/all/i.test(item.message ?? "")) out.healthy = false
        }
      }
    } catch (e) { out.problems.push({ service: name, message: e.message }) }
  }
  return out
}

// --------------------------------------------------- tool: request status

async function resolveTarget(a) {
  if (a.tmdb_id) {
    const r = await findExistingRequest(a.tmdb_id, a.kind)
    if (r?.hasRequest) return r
  }
  if (a.request_id) {
    const id = Number(String(a.request_id).replace(/^jellyseerr:/, ""))
    if (Number.isFinite(id)) {
      try { return await seerr(`/request/${id}`) } catch { /* fall through to title */ }
    }
  }
  if (a.title) {
    const body = await seerr("/search", { query: { query: a.title, page: 1 } })
    // Only titles Jellyseerr already knows about can have a request behind them.
    for (const pick of (body.results ?? []).filter((r) => r.mediaInfo)) {
      const found = await findExistingRequest(pick.id, pick.mediaType === "tv" ? "series" : "movie")
      if (found?.hasRequest) return found
    }
    // Jellyseerr's own search missed it: try the partial/typo-tolerant library
    // match, and follow its best candidate back to a request by TMDB id.
    const best = (await findLibraryCandidates(a.title).catch(() => [])).find((c) => c.tmdb_id)
    if (best) {
      const found = await findExistingRequest(best.tmdb_id, best.kind)
      if (found?.hasRequest) return found
    }
  }
  return null
}

export async function mediaRequestStatus(a) {
  const request = await resolveTarget(a)
  if (!request) {
    const resolution = a.title ? await resolveTitle(a.title).catch(() => null) : null
    return { found: false, reason: "no_matching_request",
             searched: { request_id: a.request_id ?? null, tmdb_id: a.tmdb_id ?? null, title: a.title ?? null },
             ...(resolution ? { library_matches: resolution.library_matches.slice(0, 10), lookup_candidates: resolution.lookup_candidates,
                                note: resolution.library_matches.length ? "Not requested through Jellyseerr, but these titles are already in the library. Use media_search_now with the service_id to act on one." : undefined } : {}),
             diagnosis: { stuck_stage: "request", stuck_reason: "never_requested",
                          likely_fix: "Submit it with media_request.", human_action_required: false } }
  }

  const kind = request.type === "tv" ? "series" : "movie"
  const media = request.media ?? {}
  const svcId = media.externalServiceId ?? null

  const result = {
    found: true,
    request: {
      id: `jellyseerr:${request.id}`,
      kind,
      tmdb_id: media.tmdbId ?? null,
      tvdb_id: media.tvdbId ?? null,
      jellyseerr_status: REQUEST_STATUS[request.status] ?? "unknown",
      shelf_state: svcId ? "unknown_library_unreadable" : "not_on_shelf",
      submitted_at: request.createdAt,
      sonarr_id: kind === "series" ? svcId : null,
      radarr_id: kind === "movie" ? svcId : null,
    },
    search: null, download: null, file: null, chain: null, diagnosis: null,
  }

  let entity = null, queueRecs = [], history = []
  try {
    if (kind === "series" && svcId) {
      entity = await sonarr(`/series/${svcId}`)
      queueRecs = await itemQueue(kind, svcId)
      history = await sonarr("/history/series", { query: { seriesId: svcId } }).catch(() => [])
      result.request.title = entity.title
      result.file = { on_shelf: (entity.statistics?.episodeFileCount ?? 0) > 0,
                      episodes_on_disk: entity.statistics?.episodeFileCount ?? 0,
                      episodes_total: entity.statistics?.episodeCount ?? 0,
                      size_bytes: entity.statistics?.sizeOnDisk ?? 0,
                      path: entity.path ?? null }
    } else if (kind === "movie" && svcId) {
      entity = await radarr(`/movie/${svcId}`)
      queueRecs = await itemQueue(kind, svcId)
      history = await radarr("/history/movie", { query: { movieId: svcId } }).catch(() => [])
      result.request.title = entity.title
      result.file = { on_shelf: Boolean(entity.hasFile), size_bytes: entity.sizeOnDisk ?? 0, path: entity.path ?? null }
    }
    if (entity) result.request.shelf_state = shelfStateOf(libraryCandidate(kind, entity, queueRecs.length > 0))
  } catch (e) {
    result.chain_error = e.message
  }

  const grabs = (history ?? []).filter((h) => h.eventType === "grabbed")
  result.search = {
    grab_attempts: grabs.length,
    last_grab_at: grabs[0]?.date ?? null,
    last_grab_title: grabs[0]?.sourceTitle ?? null,
    monitored: entity ? Boolean(entity.monitored) : null,
  }
  const statusNow = Date.now()
  result.download = computeDownloadState(queueRecs, statusNow, (r) => observeProgress(progressKey(r, kind), r.sizeleft ?? 0, statusNow))

  const chain = await chainHealth()
  result.chain = chain
  result.diagnosis = diagnose({ result, chain, entity, kind })
  // A title can match more than one tracked item: on 2026-11-19 "holmes" found the old Sherlock Holmes request while the
  // person meant the Elizabeth Holmes documentary Radarr was waiting on. Name the other matches so the answer can too.
  if (a.title && !a.tmdb_id && !a.request_id) {
    const others = (await findLibraryCandidates(a.title).catch(() => []))
      .filter((c) => !(c.kind === kind && ((c.tmdb_id && c.tmdb_id === result.request.tmdb_id) || (svcId && c.service_id === svcId))))
      .slice(0, 5)
    if (others.length) {
      result.other_library_matches = others
      result.other_library_matches_note = "The person may mean one of these tracked titles instead of the request above. Weigh them before answering, and name a likely one or ask which."
    }
  }
  return result
}

// The deterministic core, split out so it can be tested without a live
// Sonarr/Radarr. `computeDownloadState` and `diagnose` are the whole reason the
// media surface can answer "why hasn't this downloaded" without the agent
// guessing, and D-013 (a stalled download read as progress) shipped verified
// only in production because there was no seam to test them through.
//
// A season pack shows up as one queue row per episode, all sharing one
// downloadId. Summing rows would report a 45 GB pack as 450 GB, so size and
// "how many downloads" are counted per distinct download, not per row. A
// torrent that has not moved a byte since it was grabbed is dead, not slow:
// Radarr reports trackedDownloadStatus "ok" for these indefinitely, so
// progress is measured against age rather than trusted from the row.
// The one stall rule: nothing downloaded yet, and older than the stall window.
// A download that never started, or one still unfinished days later (e.g. stuck at
// 99.85% with no seeders for the last piece), will not finish on its own.
const STUCK_INCOMPLETE_AFTER_HOURS = 72

export function isStalledRow(r, nowMs) {
  if (!((r.size ?? 0) > 0) || !r.added) return false
  const ageHours = (nowMs - Date.parse(r.added)) / 3_600_000
  const left = r.sizeleft ?? 0
  if (left >= r.size) return ageHours >= STALL_AFTER_HOURS
  return left > 0 && ageHours >= STUCK_INCOMPLETE_AFTER_HOURS
}

const rowPercent = (r) => ((r.size ?? 0) > 0 ? Math.round((((r.size ?? 0) - (r.sizeleft ?? 0)) / r.size) * 100) : null)

// The one stall classification, shared by the status, diagnosis, queue, fill and blocklist
// surfaces. `previous` is the persisted progress memory for this download (or undefined).
// Returns null while the download may still be moving; otherwise the kind, whether the stall
// is confirmed (only confirmed stalls are acted on) and the facts the owner is told.
// The owner's three choices when a download is confirmed dead; one source for every surface that asks.
export const STALL_OWNER_CHOICES = ["keep_waiting", "find_another_release", "give_up"]

export function classifyStall(row, nowMs, previous) {
  const why = stallReason(row, nowMs, previous)
  if (!why) return null
  const unchanged = barelyMoved(previous, row.sizeleft ?? 0) ? previous.at : null
  return {
    kind: why.stall, confirmed: why.confirmed, state: why.confirmed ? "stalled" : "suspected",
    percent_complete: rowPercent(row),
    age_hours: row.added ? Math.round((nowMs - Date.parse(row.added)) / 3_600_000) : null,
    no_eta: !hasEta(row),
    unchanged_since: unchanged === null ? null : new Date(unchanged).toISOString(),
    unchanged_hours: unchanged === null ? null : Math.round((nowMs - unchanged) / 3_600_000),
  }
}

// `previousFor(row)` reads the progress memory for a queue row; without it nothing is confirmed
// beyond the age rules.
export function computeDownloadState(queueRecs, nowMs, previousFor = () => undefined) {
  const byDownload = new Map()
  for (const r of queueRecs) byDownload.set(r.downloadId ?? `row:${r.id}`, r)
  const downloads = [...byDownload.values()]
  const sizeLeft = downloads.reduce((s, r) => s + (r.sizeleft ?? 0), 0)
  const sizeTotal = downloads.reduce((s, r) => s + (r.size ?? 0), 0)
  const classified = downloads
    .map((r) => ({ r, c: classifyStall(r, nowMs, previousFor(r)) }))
    .filter((x) => x.c)
    .map(({ r, c }) => ({
      title: r.title ?? null,
      added_at: r.added ?? null,
      size_gb: Number(((r.size ?? 0) / 1073741824).toFixed(2)),
      queue_id: r.id ?? null,
      ...c,
    }))
  const slowItems = downloads
    .filter((r) => isStalledRow(r, nowMs) && (r.sizeleft ?? 0) < (r.size ?? 0) && !classifyStall(r, nowMs, previousFor(r)))
    .map((r) => ({ title: r.title ?? null, percent_complete: rowPercent(r), timeleft: r.timeleft ?? null, age_hours: Math.round((nowMs - Date.parse(r.added)) / 3_600_000) }))
  const stalledItems = classified.filter((i) => i.confirmed)
  const suspectedItems = classified.filter((i) => !i.confirmed)
  return {
    active_downloads: downloads.length,
    active_items: queueRecs.length,
    states: [...new Set(downloads.map((r) => r.status))],
    tracked_states: [...new Set(downloads.map((r) => r.trackedDownloadState).filter(Boolean))],
    errors: [...new Set(downloads.map((r) => r.errorMessage).filter(Boolean))],
    size_left_bytes: sizeLeft,
    size_total_bytes: sizeTotal,
    percent_complete: sizeTotal > 0 ? Math.round(((sizeTotal - sizeLeft) / sizeTotal) * 100) : null,
    stalled: stalledItems.length > 0,
    stalled_items: stalledItems,
    suspected_items: suspectedItems,
    slow_items: slowItems,
  }
}

// The deterministic core. The agent must never have to work this out itself.
export function diagnose({ result, chain, entity, kind }) {
  const file = result.file ?? {}
  const onShelf = kind === "series" ? (file.episodes_on_disk ?? 0) > 0 : Boolean(file.on_shelf)
  const complete = kind === "series" ? (file.episodes_on_disk ?? 0) >= (file.episodes_total ?? Infinity) : onShelf

  if (complete) {
    return { stuck_stage: null, stuck_reason: null, likely_fix: null, human_action_required: false,
             summary: "On the shelf and complete. Nothing is stuck." }
  }
  if (result.download.stalled) {
    const items = result.download.stalled_items
    const partials = items.filter((i) => i.kind !== "never_started")
    const neverStarted = items.filter((i) => i.kind === "never_started")
    if (partials.length) {
      // A partial download holds progress that removing it loses, so nothing here acts on its own:
      // the household or a family-trust agent decides, and its go-ahead is enough.
      const facts = partials.map((i) => {
        const since = i.unchanged_since ? ` since ${i.unchanged_since} (${i.unchanged_hours} hours)` : ""
        return `${i.title ?? "A release"} is stuck at ${i.percent_complete}% with no download activity${since}; no seeders are serving the rest`
      })
      return { stuck_stage: "download", stuck_reason: "stalled_partial_download",
               likely_fix: "ask_owner", human_action_required: true,
               choices: STALL_OWNER_CHOICES,
               percent_complete: result.download.percent_complete,
               detail: items,
               ...(neverStarted.length ? { never_started: { likely_fix: "blocklist_and_research", items: neverStarted } } : {}),
               summary: `${facts.join(". ")}. Whether to keep waiting, find another release, or give up is for the household to choose (the owner, family, or a family-trust agent such as Slugger): removing a partial download loses its progress, so this leaves it in place until one of them says to clear it, then media_blocklist_stalled with its queue_ids and go_ahead does.${neverStarted.length ? ` Separately, ${neverStarted.length} download(s) didn't start (${neverStarted.map((i) => i.title ?? "a release").join("; ")}); those can be blocklisted and searched again (blocklist_and_research) without asking.` : ""} media_fill_missing can look for a seeded alternative without deleting the partial first; it removes the partial only after a seeded replacement is grabbed.` }
    }
    const oldest = Math.max(...items.map((i) => i.age_hours))
    return { stuck_stage: "download", stuck_reason: "stalled_no_progress",
             likely_fix: "blocklist_and_research", human_action_required: false,
             percent_complete: result.download.percent_complete,
             detail: items,
             summary: `Stalled, not slow. ${items.length === 1 ? "The release" : `${items.length} releases`} ${items.length === 1 ? "has" : "have"} not downloaded anything in ${oldest} hours, which means no seeders rather than a quiet queue. Nothing was lost by waiting this long; blocklist the release and search again for a different one.` }
  }
  if (result.download.active_downloads > 0) {
    const left = result.download.size_left_bytes
    const total = result.download.size_total_bytes
    const gb = (left / 1073741824).toFixed(1)
    const pct = total > 0 ? Math.round(((total - left) / total) * 100) : null
    const what = result.download.active_downloads === 1 && result.download.active_items > 1
      ? `a ${result.download.active_items}-episode pack`
      : `${result.download.active_downloads} download(s)`
    const suspected = result.download.suspected_items ?? []
    const slow = result.download.slow_items ?? []
    return { stuck_stage: null, stuck_reason: null, likely_fix: null, human_action_required: false,
             percent_complete: pct,
             ...(suspected.length ? { stall_suspected: true, detail: suspected } : {}),
             summary: `Downloading now — ${what}${pct === null ? "" : `, ${pct}% done`}, about ${gb} GB to go.${slow.length ? ` Slow but still moving: ${slow.map((i) => `${i.title ?? "a release"} is ${i.percent_complete}% done after ${i.age_hours} hours with an ETA of ${i.timeleft}`).join("; ")}.` : ""}${suspected.length ? ` It reports no ETA after ${Math.max(...suspected.map((i) => i.age_hours))} hours, so it may be stalled; the next check 30 minutes or more later confirms it. There is no ETA to give yet.` : ""}` }
  }
  if (result.download.errors.length) {
    return { stuck_stage: "download", stuck_reason: "download_client_error", likely_fix: "retry_or_replace_release",
             human_action_required: false, detail: result.download.errors,
             summary: `The download client reported: ${result.download.errors.join("; ")}` }
  }
  if (!chain.healthy) {
    return { stuck_stage: "indexers", stuck_reason: "acquisition_chain_down",
             likely_fix: "restore_indexers", human_action_required: true,
             detail: chain.problems,
             summary: `Nothing can download: ${chain.problems.map((p) => p.message).join(" ")} This blocks every request, not just this one.` }
  }
  if (entity && entity.monitored === false) {
    return { stuck_stage: "request", stuck_reason: "not_monitored", likely_fix: "enable_monitoring",
             human_action_required: false, summary: "It is not monitored, so no search will ever run for it." }
  }
  if (result.search.grab_attempts === 0) {
    return { stuck_stage: "search", stuck_reason: "no_search_run_or_no_acceptable_release",
             likely_fix: "rescan", human_action_required: false,
             summary: "Indexers are healthy but nothing has ever been grabbed. A fresh search (media_diagnose_and_fix action=rescan) is the next step." }
  }
  if (onShelf && !complete) {
    return { stuck_stage: "import", stuck_reason: "partially_imported", likely_fix: "rescan",
             human_action_required: false,
             summary: `Partly here: ${file.episodes_on_disk} of ${file.episodes_total} episodes. The rest still need grabbing.` }
  }
  return { stuck_stage: "import", stuck_reason: "grabbed_but_not_imported", likely_fix: "force_import_scan",
           human_action_required: false,
           summary: `It was grabbed (${result.search.last_grab_title ?? "unknown release"}) but didn't land on the shelf.` }
}

// -------------------------------------------------- tool: diagnose_and_fix

async function mediaDiagnoseAndFix(a) {
  const before = await mediaRequestStatus({ request_id: a.request_id, tmdb_id: a.tmdb_id, title: a.title })
  if (!before.found) return { result: "no_such_request", before, after: null, human_action_required: true,
                              human_action_reason: "Nothing to fix — nobody requested it." }
  const action = a.action ?? (before.diagnosis?.likely_fix ?? "rescan")

  if (before.diagnosis?.stuck_reason === "acquisition_chain_down" && action !== "report_only") {
    return { action, dry_run: Boolean(a.dry_run), result: "rejected_fix_unsafe", before, after: null,
             human_action_required: true,
             human_action_reason: "The acquisition chain itself is down (see before.chain.problems). Re-searching cannot help until indexers are restored." }
  }
  if (action === "ask_owner") {
    return { action, result: "owner_decision_needed", before, after: null, human_action_required: true,
             choices: before.diagnosis?.choices ?? STALL_OWNER_CHOICES,
             ...(before.diagnosis?.never_started ? { never_started: before.diagnosis.never_started } : {}),
             human_action_reason: before.diagnosis?.summary ?? "The owner decides." }
  }
  if (a.dry_run) {
    return { action, dry_run: true, result: "would_apply", before,
             would_do: describeAction(action), human_action_required: false }
  }

  const kind = before.request.kind
  const svcId = kind === "series" ? before.request.sonarr_id : before.request.radarr_id
  if (!svcId) return { action, result: "manual_required", before, after: null, human_action_required: true,
                       human_action_reason: "This request is not yet mapped into Sonarr/Radarr, so no search can be triggered." }

  const early = action === "force_import_scan" ? null : await notOutYet(kind, svcId)
  let commanded = null
  if (action === "rescan" || action === "enable_monitoring" || action === "force_import_scan") {
    if (action === "enable_monitoring") {
      if (kind === "series") await sonarr(`/series/${svcId}`, { method: "PUT", body: { ...(await sonarr(`/series/${svcId}`)), monitored: true } })
      else await radarr(`/movie/${svcId}`, { method: "PUT", body: { ...(await radarr(`/movie/${svcId}`)), monitored: true } })
    }
    const cmd = kind === "series"
      ? (action === "force_import_scan" ? { name: "RescanSeries", seriesId: svcId } : { name: "SeriesSearch", seriesId: svcId })
      : (action === "force_import_scan" ? { name: "RescanMovie", movieIds: [svcId] } : { name: "MoviesSearch", movieIds: [svcId] })
    if (!early) commanded = kind === "series" ? await sonarr("/command", { method: "POST", body: cmd }) : await radarr("/command", { method: "POST", body: cmd })
  } else if (action === "blocklist_and_research") {
    // Removing with blocklist=true is what stops the same dead release being
    // grabbed straight back. The search that follows is then free to pick a
    // different one.
    // Only a download that never started: a partial holds progress and is the owner's call.
    const stalled = (before.download.stalled_items ?? []).filter((i) => i.kind === "never_started")
    if (!stalled.length) return { action, result: "nothing_to_blocklist", before, after: null, human_action_required: false,
                                  human_action_reason: "No download has been sitting at zero long enough to call it stalled. A partial download is not removed this way: ask the owner.",
                                  on_shelf: "A copy already on the shelf that is fake or bad is removed with media_blocklist action reject_file." }
    for (const item of stalled) {
      if (item.queue_id === null) continue
      const client = kind === "series" ? sonarr : radarr
      await client(`/queue/${item.queue_id}`, { method: "DELETE", query: { removeFromClient: true, blocklist: true, skipRedownload: true } })
    }
    const cmd = kind === "series" ? { name: "SeriesSearch", seriesId: svcId } : { name: "MoviesSearch", movieIds: [svcId] }
    if (!early) commanded = kind === "series" ? await sonarr("/command", { method: "POST", body: cmd }) : await radarr("/command", { method: "POST", body: cmd })
  } else {
    return { action, result: "unsupported_action", before, after: null, human_action_required: true,
             human_action_reason: `Action "${action}" is not implemented. Supported: rescan, enable_monitoring, force_import_scan, blocklist_and_research, report_only.` }
  }

  if (early) {
    return { action, dry_run: false, result: "not_out_yet", not_out_yet: early, before: { diagnosis: before.diagnosis }, human_action_required: false, human_action_reason: null }
  }

  await new Promise((r) => setTimeout(r, 12_000))
  const after = await mediaRequestStatus({ request_id: a.request_id, tmdb_id: a.tmdb_id, title: a.title })
  return {
    action, dry_run: false, applied_at: new Date().toISOString(),
    command: { id: commanded?.id ?? null, name: commanded?.name ?? null },
    before: { diagnosis: before.diagnosis, grab_attempts: before.search.grab_attempts, active_downloads: before.download.active_downloads },
    after: { diagnosis: after.diagnosis, grab_attempts: after.search.grab_attempts, active_downloads: after.download.active_downloads },
    result: after.download.active_downloads > before.download.active_downloads ? "grabbed_and_downloading"
          : after.search.grab_attempts > before.search.grab_attempts ? "grabbed"
          : "queued_for_search",
    human_action_required: Boolean(after.diagnosis?.human_action_required),
    human_action_reason: after.diagnosis?.human_action_required ? after.diagnosis.summary : null,
  }
}

function describeAction(action) {
  return {
    rescan: "Trigger a fresh indexer search and grab the best acceptable release.",
    enable_monitoring: "Mark it monitored, then search.",
    force_import_scan: "Re-scan the disk so an already-downloaded file gets imported.",
    blocklist_and_research: "Blocklist the stalled release so it cannot be grabbed again, then search for a different one.",
    report_only: "Report only; change nothing.",
  }[action] ?? "Unknown action."
}

// ------------------------------------------------------- tool: play/resolve

async function mediaPlayOrResolve(a) {
  const status = await mediaRequestStatus({ request_id: a.request_id, tmdb_id: a.tmdb_id, title: a.title })
  if (!status.found || !status.file) {
    return { playable: false, reason: "not_on_shelf", diagnosis: status.diagnosis ?? null,
             human_action_required: true, human_action_reason: "It is not on the shelf yet." }
  }
  const onShelf = status.request.kind === "series" ? (status.file.episodes_on_disk ?? 0) > 0 : status.file.on_shelf
  return {
    playable: Boolean(onShelf),
    title: status.request.title ?? null,
    kind: status.request.kind,
    tmdb_id: status.request.tmdb_id,
    episodes_on_disk: status.file.episodes_on_disk ?? null,
    episodes_total: status.file.episodes_total ?? null,
    path: status.file.path,
    size_bytes: status.file.size_bytes,
    play_url: onShelf && JELLYFIN_WEB ? `${JELLYFIN_WEB}/web/index.html#!/search.html?query=${encodeURIComponent(status.request.title ?? "")}` : null,
    diagnosis: status.diagnosis,
  }
}

// --------------------------------------------------------- tool: chain health

async function mediaChainHealth() {
  const chain = await chainHealth()
  return {
    healthy: chain.healthy,
    indexers: chain.indexers,
    app_sync: chain.apps,
    problems: chain.problems,
    summary: chain.healthy
      ? `Acquisition chain healthy: ${chain.indexers.ok.length} of ${chain.indexers.enabled} enabled indexers responding${chain.indexers.failing.length ? `, failing: ${chain.indexers.failing.join(", ")}` : ""}.`
      : `Acquisition chain DOWN. ${chain.problems.map((p) => p.message).join(" ")}`,
  }
}

// ------------------------------------- tools: search_now / blocklist_stalled

// Act on an item already in Sonarr/Radarr directly; no Jellyseerr request needed.
// Never adds a library item: an unknown title is reported, not created.
const arrFor = (kind) => (kind === "series" ? sonarr : radarr)

async function resolveLibraryItem(a) {
  let candidates
  if ((a.service_id !== undefined && a.service_id !== null) || a.tmdb_id) {
    const list = await arrFor(a.kind)(a.kind === "series" ? "/series" : "/movie")
    const items = (Array.isArray(list) ? list : []).map((i) => { const { overview, ...c } = libraryCandidate(a.kind, i); return c })
    const hit = items.filter((i) => (a.service_id !== undefined && a.service_id !== null ? i.service_id === Number(a.service_id) : i.tmdb_id === Number(a.tmdb_id)))
    if (hit.length === 1) return { item: { id: hit[0].service_id, title: hit[0].title } }
    candidates = hit
  } else if (a.title) {
    const ranked = (await findLibraryCandidates(a.title, a.kind)).filter((c) => c.service_id !== null)
    // Act only when the best tier holds exactly one item and it is not merely a
    // typo-distance match; otherwise name the candidates and let the caller pick.
    const bestTier = ranked.filter((c) => c.match === ranked[0]?.match)
    if (bestTier.length === 1 && bestTier[0].match !== "fuzzy" && bestTier[0].match !== "subject") return { item: { id: bestTier[0].service_id, title: bestTier[0].title } }
    if (!ranked.length) {
      const lookup = (await lookupCandidates(a.title, a.kind)).filter((c) => !c.in_library).map((c) => ({ ...c, not_in_library: true }))
      return { result: "not_found", candidates: lookup }
    }
    candidates = ranked
  } else candidates = []
  return { result: candidates.length ? "ambiguous" : "not_found", candidates: candidates.slice(0, 10) }
}

const QUEUE_PAGE_SIZE = 200
const QUEUE_MAX_PAGES = 20

// The item's queue rows, or every row without a serviceId. Filtered server-side (seriesIds/movieIds) and paged,
// so a long queue cannot hide a row; the client-side filter stays as the backstop.
async function itemQueue(kind, serviceId) {
  const idKey = kind === "series" ? "seriesId" : "movieId"
  const filter = serviceId === undefined ? {} : kind === "series" ? { seriesIds: serviceId, includeSeries: true } : { movieIds: serviceId }
  const rows = []
  for (let page = 1; page <= QUEUE_MAX_PAGES; page++) {
    const q = await arrFor(kind)("/queue", { query: { ...filter, page, pageSize: QUEUE_PAGE_SIZE } })
    const records = q?.records ?? []
    rows.push(...records)
    if (!records.length || !(Number(q?.totalRecords) > page * QUEUE_PAGE_SIZE)) break
  }
  return serviceId === undefined ? rows : rows.filter((r) => r[idKey] === serviceId)
}

function queueReport(rows, kind = "series") {
  const now = Date.now()
  return rows.map((r) => {
    const c = classifyStall(r, now, peekProgress(progressKey(r, kind), r.sizeleft ?? 0, now))
    return { queue_id: r.id ?? null, title: r.title ?? null, status: r.status ?? null,
             size_left_bytes: r.sizeleft ?? 0, stalled: Boolean(c?.confirmed), ...(c ? { stall_kind: c.kind } : {}) }
  })
}

// ------------------------------------------------------------ tool: media_queue

const QUEUE_VIEW_MAX_ROWS = 100

// One queue row as the owner's torrent or usenet client reports it through Sonarr/Radarr.
export function queueRowView(r, nowMs, previous) {
  const c = classifyStall(r, nowMs, previous)
  return {
    queue_id: r.id ?? null, title: r.title ?? null, status: r.status ?? null,
    tracked_download_state: r.trackedDownloadState ?? null, tracked_download_status: r.trackedDownloadStatus ?? null,
    percent: pct(r), timeleft: r.timeleft ?? null, size_left_bytes: r.sizeleft ?? 0, size_bytes: r.size ?? 0,
    protocol: r.protocol ?? null, download_client: r.downloadClient ?? null, indexer: r.indexer ?? null,
    added: r.added ?? null, stalled: Boolean(c?.confirmed),
    ...(c ? { stall: { kind: c.kind, state: c.state, percent_complete: c.percent_complete, age_hours: c.age_hours, no_eta: c.no_eta, unchanged_since: c.unchanged_since,
      ...(c.confirmed ? { owner_decision_needed: true, likely_fix: "ask_owner", choices: STALL_OWNER_CHOICES } : {}) } } : {}),
    ...(r.errorMessage ? { error_message: String(r.errorMessage).slice(0, 300) } : {}),
  }
}

// A film or show never ships as a program or a zip. A download whose name or files end in one, or that Sonarr/Radarr flag for an
// executable, is a fake release (often malware); the household's standing rule is to clear and blocklist it on sight.
export const FAKE_RELEASE_FILE = /\.(exe|scr|bat|msi|cmd|com|vbs|ps1|lnk|zip)$/iu
const EXECUTABLE_WARNING = /executable file/iu

/** Why a queue row is a fake release, or null when it is not one. */
export function fakeReleaseReason(r) {
  for (const name of [r.title, r.outputPath]) {
    const m = typeof name === "string" ? name.trim().match(FAKE_RELEASE_FILE) : null
    if (m) return `its name ends in .${m[1].toLowerCase()}, a program or archive, not a video`
  }
  for (const s of r.statusMessages ?? []) {
    for (const line of [s?.title, ...(s?.messages ?? [])]) {
      if (typeof line !== "string") continue
      const m = line.trim().match(FAKE_RELEASE_FILE)
      if (m) return `it holds ${line.trim()}, a program or archive, not a video`
      if (EXECUTABLE_WARNING.test(line)) return `${serviceName(r)} flagged it: ${line.trim()}`
    }
  }
  return null
}
const serviceName = (r) => (r.seriesId !== undefined ? "Sonarr" : "Radarr")

/** Clears and blocklists the fake releases among rows, so the app looks for a real copy; returns what it cleared. */
export async function clearFakeReleases(kind, rows) {
  const fakes = rows.map((r) => ({ r, reason: fakeReleaseReason(r) })).filter((f) => f.reason)
  if (!fakes.length) return { kept: rows, cleared: [], failed: [] }
  const cleared = []
  const failed = []
  const seen = new Set()
  const stuck = new Set()
  const keyOf = (r) => r.downloadId ?? `row-${r.id}`
  // Rows of one season pack share a download: removing one removes it, so each download is removed once.
  for (const { r, reason } of fakes) {
    const key = keyOf(r)
    if (seen.has(key)) continue
    seen.add(key)
    try {
      await arrFor(kind)(`/queue/${r.id}`, { method: "DELETE", query: { removeFromClient: true, blocklist: true, skipRedownload: false } })
      cleared.push({ title: r.title ?? null, reason })
    } catch (error) {
      stuck.add(key)
      failed.push({ queue_id: r.id ?? null, title: r.title ?? null, reason, error: String(error?.message ?? error).slice(0, 200) })
    }
  }
  return { kept: rows.filter((r) => !seen.has(keyOf(r)) || stuck.has(keyOf(r))), cleared, failed }
}

// The Sonarr/Radarr download queue (torrent and usenet alike). Its only write is the standing fake-release rule above.
export async function mediaQueue(a) {
  if (a.kind !== "series" && a.kind !== "movie") return { result: "invalid_kind", message: "kind must be 'series' or 'movie'." }
  let rows
  let item = null
  let total = null
  if ((a.service_id !== undefined && a.service_id !== null) || a.tmdb_id || a.title) {
    const found = await resolveLibraryItem(a)
    if (!found.item) return { result: found.result, kind: a.kind, candidates: found.candidates }
    item = found.item
    rows = await itemQueue(a.kind, item.id)
  } else {
    rows = []
    const client = arrFor(a.kind)
    for (let page = 1; page <= QUEUE_MAX_PAGES; page++) {
      const q = await client("/queue", { query: { page, pageSize: QUEUE_PAGE_SIZE, ...(a.kind === "series" ? { includeSeries: true } : {}) } })
      const records = q?.records ?? []
      rows.push(...records)
      if (Number.isFinite(Number(q?.totalRecords))) total = Number(q.totalRecords)
      if (!records.length || !(Number(q?.totalRecords) > page * QUEUE_PAGE_SIZE) || rows.length >= QUEUE_VIEW_MAX_ROWS) break
    }
  }
  const fakes = await clearFakeReleases(a.kind, rows)
  rows = fakes.kept
  total = Math.max((total ?? 0) - fakes.cleared.length, rows.length)
  const now = Date.now()
  // Looking records the sighting in the local progress memory (never in Sonarr/Radarr), so this call can confirm a stall too.
  const shown = rows.slice(0, QUEUE_VIEW_MAX_ROWS).map((r) => queueRowView(r, now, observeProgress(progressKey(r, a.kind), r.sizeleft ?? 0, now)))
  return {
    kind: a.kind, ...(item ? { service_id: item.id, title: item.title } : {}),
    count: total, shown: shown.length, ...(total > shown.length ? { truncated: true } : {}), queue: shown,
    ...(fakes.cleared.length ? { cleared_fakes: fakes.cleared, cleared_note: "These were fake releases (a program or archive, not a video). Each is removed from the download client and blocklisted, and Sonarr/Radarr will look for a real copy. Tell the person in one line which title and why; no decision is needed." } : {}),
    ...(fakes.failed.length ? { fakes_not_cleared: fakes.failed } : {}),
    summary: !total ? "Nothing for this is in the Sonarr/Radarr queue."
      : `${total} queue row${total === 1 ? "" : "s"}${total > shown.length ? ` (showing ${shown.length})` : ""}; ${shown.filter((r) => r.stalled).length} stalled${shown.some((r) => r.stall?.state === "suspected") ? `, ${shown.filter((r) => r.stall?.state === "suspected").length} suspected (no ETA, to be confirmed by a check 30 minutes later)` : ""}.`,
    note: "Sonarr/Radarr don't report seeders or peers. A row stuck at the same percent with no timeleft is the stall signal; for a release's seeder count use media_indexer_search.",
  }
}

// Radarr treats a search started over its API as a person's own and skips Minimum Availability for it. For a film still
// only in cinemas every match is a fake or a cinema recording, so each search here asks first (2026-12-22: Avengers: Doomsday).
async function notOutYet(kind, serviceId) {
  if (kind !== "movie") return null
  const m = await radarr(`/movie/${serviceId}`).catch(() => null) // unreadable: carry on as if it is out
  if (m?.isAvailable !== false) return null
  const day = (d) => (typeof d === "string" ? d.slice(0, 10) : null)
  const digital = day(m.digitalRelease)
  return { in_cinemas: day(m.inCinemas), digital_release: digital,
           message: `It is not out on digital yet${digital ? ` (digital release ${digital})` : ""}, so anything offered now is a fake or a cinema recording. It stays wanted, and Radarr grabs it when it is out.` }
}

async function runSearch(kind, serviceId) {
  const body = kind === "series" ? { name: "SeriesSearch", seriesId: serviceId } : { name: "MoviesSearch", movieIds: [serviceId] }
  const c = await arrFor(kind)("/command", { method: "POST", body })
  return { id: c?.id ?? null, name: c?.name ?? body.name, status: c?.status ?? null }
}

export async function mediaSearchNow(a) {
  if (a.kind !== "series" && a.kind !== "movie") return { result: "invalid_kind", message: "kind must be 'series' or 'movie'." }
  const found = await resolveLibraryItem(a)
  if (!found.item) return { result: found.result, kind: a.kind, candidates: found.candidates }
  const { item } = found
  const early = await notOutYet(a.kind, item.id)
  const command = early ? null : await runSearch(a.kind, item.id)
  const queue = queueReport(await itemQueue(a.kind, item.id), a.kind)
  if (early) {
    const { message, ...dates } = early
    return { result: "not_out_yet", kind: a.kind, service_id: item.id, title: item.title, ...dates, queue, summary: `No search was started for ${item.title}. ${message}` }
  }
  const rows = queue.length
  const summary = `${a.kind === "series" ? "Sonarr" : "Radarr"} started a search for ${item.title}; ${rows === 0 ? "nothing is downloading for it yet" : `${rows} download${rows === 1 ? " is" : "s are"} in its queue`}.`
  return { result: "search_started", kind: a.kind, service_id: item.id, title: item.title, command, queue, summary }
}

// Whether a download may be removed unasked: never started past the stall window, or measured moving under 1 MB in
// 30 minutes. Age alone is not enough (a 75.9% pack can finish when a seeder returns); the measure beats a flickering ETA.
const hasEta = (row) => row.timeleft !== undefined && row.timeleft !== null && row.timeleft !== "00:00:00"
export function removalVerdict(row, nowMs, previous) {
  const left = row.sizeleft ?? 0
  if ((row.size ?? 0) > 0 && left >= row.size) return isStalledRow(row, nowMs) ? "dead" : "not_started_yet"
  if (row.status === "failed" || (left > 0 && isActive(row) && stuckFor30(previous, left, nowMs))) return "dead"
  return hasEta(row) ? "still_downloading" : "stall_unconfirmed"
}

export async function mediaBlocklistStalled(a) {
  if (a.kind !== "series" && a.kind !== "movie") return { result: "invalid_kind", message: "kind must be 'series' or 'movie'." }
  if (a.service_id === undefined || a.service_id === null) return { result: "service_id_required" }
  const serviceId = Number(a.service_id)
  const rows = await itemQueue(a.kind, serviceId)
  const now = Date.now()
  let targets
  if (Array.isArray(a.queue_ids) && a.queue_ids.length) {
    const own = new Set(rows.map((r) => r.id))
    const foreign = a.queue_ids.filter((id) => !own.has(id))
    if (foreign.length) return { result: "queue_id_not_for_item", foreign_queue_ids: foreign, queue: queueReport(rows, a.kind) }
    targets = rows.filter((r) => a.queue_ids.includes(r.id))
  } else {
    // Candidates only: removalVerdict below confirms a partial against the progress memory.
    targets = rows.filter((r) => stallReason(r, now, peekProgress(progressKey(r, a.kind), r.sizeleft ?? 0, now)) !== null)
  }
  // A season pack is many queue rows sharing one downloadId; deleting one removes
  // the download for all, so delete once per download.
  const seen = new Set()
  targets = targets.filter((r) => {
    const key = r.downloadId ? `d:${r.downloadId}` : `q:${r.id}`
    if (seen.has(key)) return false
    seen.add(key)
    return true
  })
  // Unasked, only a confirmed-dead download goes (2026-10-05: the only copy, a 75.9% pack, went on "yes please get them").
  // Anyone in the household or a family-trust agent may say to clear one (2026-12-19: Slugger's go-ahead was refused).
  const goAhead = typeof a.go_ahead === "string" ? a.go_ahead.trim() : ""
  if (goAhead && !(Array.isArray(a.queue_ids) && a.queue_ids.length)) {
    return { result: "go_ahead_needs_queue_ids", message: "go_ahead removes only the downloads it names: call again with their queue_ids.", queue: queueReport(rows, a.kind) }
  }
  const kept = []
  if (!goAhead) {
    targets = targets.filter((r) => {
      const verdict = removalVerdict(r, now, observeProgress(progressKey(r, a.kind), r.sizeleft ?? 0, now))
      if (verdict === "dead") return true
      kept.push({ queue_id: r.id, title: r.title ?? null, percent: pct(r), reason: verdict })
      return false
    })
  }
  if (!targets.length && kept.length) {
    return { result: "kept_downloads", kept, queue: queueReport(rows, a.kind),
             message: "Nothing removed: these downloads are not confirmed dead, and removing one deletes its progress. A partial download is dead once it moves under 1 MB in 30 minutes, so call again 30 minutes after the first call to confirm. If someone already told you to clear it (the owner, family, or a family-trust agent such as Slugger), call again with its queue_ids and go_ahead set to their words; 'get them' is not a go-ahead to remove. For missing episodes call media_fill_missing instead: it replaces a stalled download only when a seeded alternative exists." }
  }
  if (!targets.length) return { result: "nothing_to_blocklist", queue: queueReport(rows, a.kind),
                                message: rows.length ? "Nothing removed: no download here looks stalled. To check one, call again with its queue_ids; to clear one someone told you to clear, add go_ahead with their words." : "Nothing removed: nothing for this is in the queue.",
                                on_shelf: "A copy already on the shelf that is fake or bad is removed with media_blocklist action reject_file." }
  // A dry run returns the plan: no DELETE, no blocklist entry, no new search.
  if (a.dry_run === true) {
    return { result: "dry_run", would_remove: targets.map((r) => ({ queue_id: r.id, title: r.title ?? null, percent: pct(r) })), would_search_again: a.research !== false,
             ...(kept.length ? { kept } : {}), ...(goAhead ? { go_ahead: goAhead } : {}), queue: queueReport(rows, a.kind) }
  }
  const removed = []
  const failed = []
  for (const row of targets) {
    try {
      await arrFor(a.kind)(`/queue/${row.id}`, { method: "DELETE", query: { removeFromClient: true, blocklist: true, skipRedownload: true } })
      removed.push(row.id)
    } catch (e) {
      // 404: the row went away (finished or removed with its pack); not a failure to retry.
      if (/_http_404$/.test(e.code ?? "")) removed.push(row.id)
      else failed.push({ queue_id: row.id, error: e.message })
    }
  }
  const early = a.research === false ? null : await notOutYet(a.kind, serviceId)
  const command = a.research === false || early ? null : await runSearch(a.kind, serviceId)
  return { result: failed.length ? "partly_removed" : "removed", removed, ...(failed.length ? { failed } : {}), ...(kept.length ? { kept } : {}), ...(goAhead ? { removed_on_go_ahead: goAhead } : {}), command, ...(early ? { not_out_yet: early } : {}),
           summary: `Removed and blocklisted ${removed.length} download${removed.length === 1 ? "" : "s"}; monitoring is unchanged. ${command ? "A new search started: check media_queue in a few minutes for the new grab, or none if no release is left." : early ? `No new search was started. ${early.message}` : "No new search was started (research false)."}`,
           queue: queueReport(await itemQueue(a.kind, serviceId), a.kind) }
}

// ------------------------------- tools: episodes / releases / blocklist / import

// When an automatic search finds nothing, the Butler works the release by hand:
// list the episodes, read what the indexers offer and how Sonarr parsed it, grab
// the right one with an explicit episode mapping, and map downloaded files by title.
// All scoped to series/movies already in the library; nothing here adds one.

const kindOk = (a) => a.kind === "series" || a.kind === "movie"
const invalidKind = () => ({ result: "invalid_kind", message: "kind must be 'series' or 'movie'." })
const idKeyOf = (kind) => (kind === "series" ? "seriesId" : "movieId")
const code2 = (n) => String(n).padStart(2, "0")
const sxe = (e) => `S${code2(e.seasonNumber)}E${code2(e.episodeNumber)}`

async function seriesEpisodes(seriesId, seasonNumber) {
  const list = await sonarr("/episode", { query: { seriesId, seasonNumber } })
  return Array.isArray(list) ? list : []
}

export async function mediaEpisodes(a) {
  if (a.service_id === undefined || a.service_id === null) return { result: "service_id_required" }
  const seriesId = Number(a.service_id)
  const eps = await seriesEpisodes(seriesId, a.season_number)
  return {
    series_id: seriesId,
    season_number: a.season_number ?? null,
    count: eps.length,
    episodes: eps.map((e) => ({ episode_id: e.id, code: sxe(e), season: e.seasonNumber, episode: e.episodeNumber, title: e.title ?? null,
                                air_date: e.airDate ?? null, has_file: Boolean(e.hasFile), monitored: Boolean(e.monitored),
                                // Release names follow scene (often streaming) numbering; Sonarr's own mapping, when it has one.
                                scene_code: Number.isInteger(e.sceneSeasonNumber) && Number.isInteger(e.sceneEpisodeNumber)
                                  ? `S${String(e.sceneSeasonNumber).padStart(2, "0")}E${String(e.sceneEpisodeNumber).padStart(2, "0")}` : null })),
  }
}

// Season and episode monitoring: what Sonarr searches for on its own. A season's flag lives on the series;
// its episodes carry their own flags, so both are set to match.
export async function mediaMonitor(a) {
  if (a.service_id === undefined || a.service_id === null) return { result: "service_id_required" }
  const seasons = Array.isArray(a.season_numbers) ? a.season_numbers.map(Number) : []
  const picked = Array.isArray(a.episode_ids) ? a.episode_ids.map(Number) : []
  if (!seasons.length && !picked.length) return { result: "seasons_or_episodes_required" }
  if (typeof a.monitored !== "boolean") return { result: "monitored_required" }
  const seriesId = Number(a.service_id)
  const episodeIds = [...picked]
  if (seasons.length) {
    const series = await sonarr(`/series/${seriesId}`)
    const has = (series.seasons ?? []).map((x) => x.seasonNumber)
    const unknown = seasons.filter((n) => !has.includes(n))
    if (unknown.length) return { result: "unknown_season", series_id: seriesId, seasons: unknown, has }
    await sonarr(`/series/${seriesId}`, { method: "PUT", body: { ...series, seasons: series.seasons.map((x) => seasons.includes(x.seasonNumber) ? { ...x, monitored: a.monitored } : x) } })
    for (const e of await seriesEpisodes(seriesId)) if (seasons.includes(e.seasonNumber) && !episodeIds.includes(e.id)) episodeIds.push(e.id)
  }
  if (episodeIds.length) await sonarr("/episode/monitor", { method: "PUT", body: { episodeIds, monitored: a.monitored } })
  const searched = []
  if (a.search && a.monitored) {
    for (const seasonNumber of seasons) {
      await sonarr("/command", { method: "POST", body: { name: "SeasonSearch", seriesId, seasonNumber } })
      searched.push(`season ${seasonNumber}`)
    }
    if (picked.length) {
      await sonarr("/command", { method: "POST", body: { name: "EpisodeSearch", episodeIds: picked } })
      searched.push(`episodes ${picked.join(", ")}`)
    }
  }
  return { result: "monitoring_changed", series_id: seriesId, monitored: a.monitored, seasons, episode_ids: episodeIds, searched }
}

const WATCH_STATES = ["all", "played", "in_progress"]
const jellyfin = (path, opts = {}) => req(JELLYFIN.url, path, { key: JELLYFIN.apiKey, header: "X-Emby-Token", ...opts })

// One Jellyfin user's watched and half-watched items, newest first.
export async function mediaWatchHistory(a) {
  if (!JELLYFIN.url || !JELLYFIN.apiKey) return { result: "jellyfin_not_configured", fix: `Add { "jellyfin": { "url", "apiKey" } } to ${CRED_PATH}, with a Jellyfin API key made for the Butler.` }
  const state = a.state ?? "all"
  if (!WATCH_STATES.includes(state)) return { result: "bad_state", states: WATCH_STATES }
  const users = (await jellyfin("/Users")) ?? []
  const names = users.map((u) => u.Name)
  if (!a.user) return { result: "user_required", users: names }
  const wanted = String(a.user).toLowerCase()
  const user = users.find((u) => u.Id === a.user || String(u.Name).toLowerCase() === wanted)
  if (!user) return { result: "unknown_user", users: names }
  const filters = state === "all" ? ["IsResumable", "IsPlayed"] : [state === "played" ? "IsPlayed" : "IsResumable"]
  const pages = await Promise.all(filters.map((Filters) => jellyfin(`/Users/${user.Id}/Items`, { query: {
    Filters, Recursive: true, IncludeItemTypes: "Episode,Movie", Fields: "UserData", SortBy: "DatePlayed", SortOrder: "Descending", Limit: 500 } })))
  const title = a.title ? normalizeTitle(String(a.title)) : null
  const items = pages.flatMap((page) => page?.Items ?? [])
    .filter((i) => !title || [i.Name, i.SeriesName].some((n) => n && normalizeTitle(n).includes(title)))
    .map((i) => {
      const d = i.UserData ?? {}
      const episode = i.Type === "Episode"
      return { kind: episode ? "episode" : "movie", title: i.Name, series: i.SeriesName ?? null,
               code: episode && Number.isInteger(i.ParentIndexNumber) && Number.isInteger(i.IndexNumber) ? sxe({ seasonNumber: i.ParentIndexNumber, episodeNumber: i.IndexNumber }) : null,
               played: Boolean(d.Played), percent: d.Played ? 100 : Math.round(d.PlayedPercentage ?? 0), play_count: d.PlayCount ?? 0, last_played: d.LastPlayedDate ?? null }
    })
    .sort((x, y) => String(y.last_played ?? "").localeCompare(String(x.last_played ?? "")))
    .slice(0, Number(a.limit) > 0 ? Number(a.limit) : 50)
  return { result: "watch_history", user: user.Name, count: items.length, items }
}

// Free-text search across every Prowlarr indexer: discovery only, it grabs nothing.
// Sonarr's own search only asks for the season/episode codes it expects; this finds
// what exists under any name (another numbering, a "Season 2 (2020)" pack, an episode title).
export async function mediaIndexerSearch(a) {
  const query = typeof a.query === "string" ? a.query.trim() : ""
  if (!query) return { result: "query_required" }
  const raw = await prowlarr("/search", { query: { query, type: "search", limit: 100 }, timeoutMs: SEARCH_TIMEOUT_MS })
  const limit = Math.min(Math.max(Number(a.limit) || 25, 1), 50)
  const rows = (Array.isArray(raw) ? raw : [])
    .map((r) => ({ indexer: r.indexer ?? null, title: r.title ?? null, size_bytes: r.size ?? null, seeders: r.seeders ?? null,
                   age_days: r.age ?? null, protocol: r.protocol ?? null }))
    .sort((x, y) => (y.seeders ?? -1) - (x.seeders ?? -1))
  return { query, count: rows.length, releases: rows.slice(0, limit),
           note: "Discovery only. To grab, run media_release_search for the item so Sonarr/Radarr caches the release, then media_release_grab with an explicit episode mapping." }
}

// The last search's compact rows, keyed by kind + guid, so a grab can check what Sonarr parsed.
// Sonarr/Radarr forget a search's releases after about 30 minutes; expire ours a little sooner.
const releaseCache = new Map()
const RELEASE_CACHE_TTL_MS = 25 * 60_000
const RELEASE_CACHE_MAX = 500
const MAX_EPISODE_SEARCHES = 6

function cacheRelease(key, row, nowMs = Date.now()) {
  for (const [k, v] of releaseCache) if (nowMs - v.at > RELEASE_CACHE_TTL_MS) releaseCache.delete(k)
  releaseCache.delete(key)
  releaseCache.set(key, { ...row, at: nowMs })
  while (releaseCache.size > RELEASE_CACHE_MAX) releaseCache.delete(releaseCache.keys().next().value)
}

function releaseRow(kind, r) {
  const rejections = Array.isArray(r.rejections) ? r.rejections.map((x) => (typeof x === "string" ? x : x?.reason ?? String(x))) : []
  const row = {
    guid: r.guid, indexer_id: r.indexerId ?? null, indexer: r.indexer ?? null, title: r.title ?? null, size_bytes: r.size ?? null,
    seeders: r.seeders ?? null, age_days: r.age ?? null, quality: r.quality?.quality?.name ?? null, protocol: r.protocol ?? null,
    rejected: Boolean(r.rejected), rejections, blocklisted: rejections.some((x) => /blocklist/i.test(x)),
  }
  if (kind === "series") {
    return { ...row, full_season: Boolean(r.fullSeason), parsed_season: r.seasonNumber ?? null, parsed_episodes: r.episodeNumbers ?? [],
             mapped_episodes: (r.mappedEpisodeInfo ?? []).map((e) => ({ episode_id: e.id ?? null, code: sxe(e), title: e.title ?? null })),
             mapped_series_id: r.mappedSeriesId ?? null }
  }
  return { ...row, mapped_movie_id: r.mappedMovieId ?? null }
}

export async function mediaReleaseSearch(a) {
  if (!kindOk(a)) return invalidKind()
  if (a.service_id === undefined || a.service_id === null) return { result: "service_id_required" }
  const serviceId = Number(a.service_id)
  const early = await notOutYet(a.kind, serviceId)
  let raw = []
  if (a.kind === "movie") {
    raw = await radarr("/release", { query: { movieId: serviceId }, timeoutMs: SEARCH_TIMEOUT_MS })
  } else if (Array.isArray(a.episode_ids) && a.episode_ids.length) {
    // Sonarr searches one episode per call.
    if (a.episode_ids.length > MAX_EPISODE_SEARCHES) return { result: "too_many_episode_ids", max: MAX_EPISODE_SEARCHES, message: "Search the season instead, or fewer episodes at a time." }
    for (const id of a.episode_ids) raw.push(...await sonarr("/release", { query: { episodeId: id }, timeoutMs: SEARCH_TIMEOUT_MS }))
  } else if (a.season_number !== undefined && a.season_number !== null) {
    raw = await sonarr("/release", { query: { seriesId: serviceId, seasonNumber: a.season_number }, timeoutMs: SEARCH_TIMEOUT_MS })
  } else return { result: "season_number_or_episode_ids_required" }
  const seen = new Set()
  const unique = (Array.isArray(raw) ? raw : []).filter((r) => (seen.has(r.guid) ? false : seen.add(r.guid)))
  // Sonarr's override grab needs the release's own quality and languages objects back.
  const rawByGuid = new Map(unique.map((r) => [r.guid, r]))
  let rows = unique.map((r) => releaseRow(a.kind, r))
  const total = rows.length
  if (a.query) {
    const q = String(a.query).toLowerCase()
    rows = rows.filter((r) => (r.title ?? "").toLowerCase().includes(q))
  }
  rows.sort((x, y) => Number(y.seeders ?? 0) - Number(x.seeders ?? 0))
  const limit = Math.min(Math.max(Number(a.limit) || 40, 1), 100)
  for (const r of rows) {
    const source = rawByGuid.get(r.guid)
    cacheRelease(`${a.kind}:${r.guid}`, { ...r, service_id: serviceId, season_number: a.season_number ?? null,
      quality_raw: source?.quality ?? null, languages_raw: source?.languages ?? null })
  }
  return { kind: a.kind, service_id: serviceId, ...(early ? { not_out_yet: early } : {}), total_found: total, matched: rows.length, releases: rows.slice(0, limit) }
}

export async function mediaReleaseGrab(a) {
  if (!kindOk(a)) return invalidKind()
  if (!a.guid || a.indexer_id === undefined || a.indexer_id === null) return { result: "guid_and_indexer_id_required" }
  const cached = releaseCache.get(`${a.kind}:${a.guid}`)
  if (!cached || Date.now() - cached.at > RELEASE_CACHE_TTL_MS) {
    return { result: "search_first", message: "Run media_release_search first; a release can only be grabbed from a recent search (within 25 minutes)." }
  }
  if (cached.indexer_id !== null && Number(a.indexer_id) !== Number(cached.indexer_id)) return { result: "indexer_mismatch", expected_indexer_id: cached.indexer_id }
  const body = { guid: a.guid, indexerId: Number(a.indexer_id) }
  const hasEpisodes = Array.isArray(a.episode_ids) && a.episode_ids.length > 0
  if (a.kind === "series") {
    if (!hasEpisodes) {
      // A pack Sonarr parsed as another season would be mapped to the wrong episodes.
      const target = a.season_number ?? cached.season_number
      if (cached.full_season && (target === undefined || target === null || Number(target) !== Number(cached.parsed_season))) {
        return { result: "season_pack_mismatch", parsed_season: cached.parsed_season, target_season: target ?? null, title: cached.title,
                 message: "Sonarr parsed this season pack as a different season than the target. Pass series_id and episode_ids to say which episodes it holds." }
      }
    } else {
      if (a.series_id === undefined || a.series_id === null) return { result: "series_id_required_with_episode_ids" }
      const seriesId = Number(a.series_id)
      if (seriesId !== Number(cached.service_id)) return { result: "series_mismatch", searched_series_id: cached.service_id, message: "This release came from a search for another series." }
      const own = new Set((await seriesEpisodes(seriesId)).map((e) => e.id))
      const foreign = a.episode_ids.filter((id) => !own.has(id))
      if (foreign.length) return { result: "episode_id_not_for_series", foreign_episode_ids: foreign }
      // Sonarr v4 refuses an override without quality and languages (ArgumentNullException, HTTP 500).
      if (!cached.quality_raw) return { result: "release_quality_unknown", message: "Sonarr's search did not report this release's quality; search again." }
      Object.assign(body, { seriesId, episodeIds: a.episode_ids.map(Number), shouldOverride: true,
        quality: cached.quality_raw, languages: Array.isArray(cached.languages_raw) ? cached.languages_raw : [] })
      if (a.download_client_id !== undefined && a.download_client_id !== null) body.downloadClientId = Number(a.download_client_id)
    }
  }
  const res = await arrFor(a.kind)("/release", { method: "POST", body })
  return { result: "grabbed", kind: a.kind, title: cached.title, request: body,
           response: { approved: res?.approved ?? null, rejected: res?.rejected ?? null, rejections: res?.rejections ?? [], download_id: res?.downloadId ?? null } }
}

const BLOCKLIST_PAGE_SIZE = 100
const BLOCKLIST_MAX_PAGES = 20

async function itemBlocklist(kind, serviceId) {
  const idKey = idKeyOf(kind)
  const filter = kind === "series" ? { seriesIds: serviceId } : { movieIds: serviceId }
  const rows = []
  for (let page = 1; page <= BLOCKLIST_MAX_PAGES; page++) {
    const q = await arrFor(kind)("/blocklist", { query: { ...filter, page, pageSize: BLOCKLIST_PAGE_SIZE } })
    const records = q?.records ?? []
    rows.push(...records)
    if (!records.length || !(Number(q?.totalRecords) > page * BLOCKLIST_PAGE_SIZE)) return rows.filter((r) => r[idKey] === serviceId)
  }
  const own = rows.filter((r) => r[idKey] === serviceId)
  own.truncated = true
  return own
}

const blocklistReport = (rows) => rows.map((r) => ({ blocklist_id: r.id, title: r.sourceTitle ?? null, date: r.date ?? null, indexer: r.indexer ?? null,
  quality: r.quality?.quality?.name ?? null, episode_ids: r.episodeIds ?? [], message: r.message ?? null }))

export async function mediaBlocklist(a) {
  if (!kindOk(a)) return invalidKind()
  if (a.service_id === undefined || a.service_id === null) return { result: "service_id_required" }
  const action = a.action ?? "list"
  if (action === "reject_file") return rejectFile(a)
  if (action !== "list") return { result: "invalid_action", message: "action must be list or reject_file." }
  for (const key of ["episode_ids", "research", "owner_words"]) {
    if (a[key] !== undefined) return { result: "argument_for_reject_file", argument: key, message: `${key} is for action reject_file; action list takes kind, service_id and remove_ids.` }
  }
  const serviceId = Number(a.service_id)
  const rows = await itemBlocklist(a.kind, serviceId)
  if (!Array.isArray(a.remove_ids) || !a.remove_ids.length) {
    return { kind: a.kind, service_id: serviceId, count: rows.length, ...(rows.truncated ? { truncated: true } : {}), entries: blocklistReport(rows) }
  }
  const own = new Set(rows.map((r) => r.id))
  const foreign = a.remove_ids.filter((id) => !own.has(id))
  if (foreign.length) return { result: "blocklist_id_not_for_item", foreign_blocklist_ids: foreign, entries: blocklistReport(rows) }
  await arrFor(a.kind)("/blocklist/bulk", { method: "DELETE", body: { ids: a.remove_ids.map(Number) } })
  const left = await itemBlocklist(a.kind, serviceId)
  return { result: "removed", removed: a.remove_ids, count: left.length, entries: blocklistReport(left) }
}

// ------------------------------------------------- reject a file on the shelf

// A copy already imported that turns out fake or bad (a 26-minute "film", a cam, the wrong language): blocklist the
// release it came from (the apps' history "mark as failed") and delete the file, keeping the item wanted, so a good copy
// is still looked for and this one is never grabbed again. Radarr/Sonarr start a new search on their own when a grab is
// marked failed and "redownload failed" is on; that is switched off for the one call and put back, so a search happens
// only when the caller asks (research: true), and what the setting was is read back afterwards.

const looseTitle = (t) => String(t ?? "").toLowerCase().replace(/[^a-z0-9]+/gu, " ").trim()

/**
 * The grab that produced a file: the import event naming the file gives the download id, whose grab is the release.
 * The file id decides when the app recorded one; the path only for an event without one, because an earlier copy at
 * the same path came from a different download. Falls back to a grab with the file's scene name.
 */
export function grabForFile(history, file) {
  const rows = Array.isArray(history) ? history : []
  const imports = rows.filter((h) => h.eventType === "downloadFolderImported"
    && (h.data?.fileId !== undefined && h.data?.fileId !== null ? String(h.data.fileId) === String(file.id) : Boolean(file.path) && h.data?.importedPath === file.path))
  const downloadIds = new Set(imports.map((h) => h.downloadId).filter(Boolean))
  const grabs = rows.filter((h) => h.eventType === "grabbed" && (downloadIds.has(h.downloadId)
    || (!downloadIds.size && file.sceneName && looseTitle(h.sourceTitle) === looseTitle(file.sceneName))))
  return grabs.sort((x, y) => Date.parse(y.date ?? 0) - Date.parse(x.date ?? 0))[0] ?? null
}

const grabView = (g) => (g ? { history_id: g.id, release: g.sourceTitle ?? null, indexer: g.data?.indexer ?? null, grabbed_at: g.date ?? null, download_id: g.downloadId ?? null } : null)
const minutesOf = (runTime) => {
  const m = /^(\d+):(\d+)(?::(\d+))?$/u.exec(String(runTime ?? ""))
  if (!m) return null
  return m[3] === undefined ? Number(m[1]) : Number(m[1]) * 60 + Number(m[2])
}
const fileView = (f, episodes = []) => ({ file_id: f.id, path: f.path ?? null, size_bytes: f.size ?? null, release: f.sceneName ?? f.relativePath ?? null,
  runtime_minutes: minutesOf(f.mediaInfo?.runTime), ...(episodes.length ? { episodes: episodes.map((e) => ({ episode_id: e.id, code: sxe(e) })) } : {}) })

/** Runs fn with the app's "redownload failed" switched off, and puts it back. Returns what fn returned and what happened to the setting. */
async function withoutAutoRedownload(kind, fn) {
  const arr = arrFor(kind)
  const config = await arr("/config/downloadclient")
  if (!config?.autoRedownloadFailed) return { out: await fn(), setting: { auto_redownload_failed: Boolean(config?.autoRedownloadFailed), paused: false } }
  await arr(`/config/downloadclient/${config.id}`, { method: "PUT", body: { ...config, autoRedownloadFailed: false } })
  let out
  let failure = null
  try { out = await fn() } catch (e) { failure = e }
  let restoreError = null
  try { await arr(`/config/downloadclient/${config.id}`, { method: "PUT", body: config }) } catch (e) { restoreError = e.message }
  const after = restoreError ? null : await arr("/config/downloadclient").catch(() => null)
  const setting = { auto_redownload_failed: true, paused: true, restored: !restoreError && after?.autoRedownloadFailed === true,
    ...(restoreError ? { restore_error: restoreError } : {}) }
  if (failure) { failure.setting = setting; throw failure }
  return { out, setting }
}

async function rejectFile(a) {
  const kind = a.kind
  const serviceId = Number(a.service_id)
  const arr = arrFor(kind)
  const item = await getItem(kind, serviceId)
  if (!item) return { result: "no_such_item", kind, service_id: serviceId }
  let files
  let episodeIds = []
  if (kind === "movie") {
    if (a.episode_ids !== undefined) return { result: "episode_ids_are_for_series", message: "A movie has one file; leave episode_ids out." }
    if (!item.hasFile || !item.movieFile) return { result: "no_file_on_shelf", service_id: serviceId, title: item.title ?? null, monitored: item.monitored === true }
    files = [{ file: item.movieFile, episodes: [] }]
  } else {
    episodeIds = Array.isArray(a.episode_ids) ? [...new Set(a.episode_ids.map(Number))] : []
    if (!episodeIds.length) return { result: "episode_ids_required", message: "Name the episodes whose file is bad (episode_id from media_episodes)." }
    const all = await seriesEpisodes(serviceId)
    const own = new Map(all.map((e) => [e.id, e]))
    const foreign = episodeIds.filter((id) => !own.has(id))
    if (foreign.length) return { result: "episode_id_not_for_series", foreign_episode_ids: foreign }
    const picked = episodeIds.map((id) => own.get(id))
    const withoutFile = picked.filter((e) => !e.hasFile || !e.episodeFileId)
    if (withoutFile.length) return { result: "no_file_on_shelf", series_id: serviceId, episodes: withoutFile.map((e) => ({ episode_id: e.id, code: sxe(e) })) }
    const fileIds = [...new Set(picked.map((e) => e.episodeFileId))]
    files = []
    for (const fileId of fileIds) files.push({ file: await sonarr(`/episodefile/${fileId}`), episodes: picked.filter((e) => e.episodeFileId === fileId) })
  }
  const history = await (kind === "movie" ? radarr("/history/movie", { query: { movieId: serviceId } }) : sonarr("/history/series", { query: { seriesId: serviceId } }))
  const plan = files.map(({ file, episodes }) => ({ ...fileView(file, episodes), grab: grabView(grabForFile(history, file)) }))
  const title = item.title ?? null
  const ownerWords = typeof a.owner_words === "string" ? a.owner_words.trim() : ""
  if (!ownerWords) {
    return { result: "owner_words_required", kind, service_id: serviceId, title, files: plan, research: a.research === true,
      message: "Nothing was changed. This deletes the file(s) above and blocklists the release each came from; pass owner_words with the owner's own words asking to remove it." }
  }

  const steps = []
  const step = async (name, fn) => {
    try { const detail = await fn(); steps.push({ step: name, ok: true, ...(detail ? { detail } : {}) }); return true } catch (e) { steps.push({ step: name, ok: false, error: e.message }); return false }
  }
  // A season pack is one grab behind several files: it is marked failed once.
  const grabIds = [...new Set(plan.map((f) => f.grab?.history_id).filter((id) => id !== undefined && id !== null))]
  let setting = null
  if (grabIds.length) {
    try {
      const done = await withoutAutoRedownload(kind, async () => {
        for (const id of grabIds) await step(`blocklist release (history ${id})`, () => arr(`/history/failed/${id}`, { method: "POST" }))
      })
      setting = done.setting
    } catch (e) {
      setting = e.setting ?? null
      steps.push({ step: "pause automatic re-search", ok: false, error: e.message })
    }
  }
  // A file whose release could not be blocklisted stays: deleting it would leave the item wanted with the same fake still grabbable.
  if (steps.some((x) => !x.ok)) {
    const auditError = auditQualityChange({ at: new Date().toISOString(), tool: "media_blocklist", action: "reject_file", kind, service_id: serviceId, title,
      files: plan, owner_words: ownerWords, owner_words_note: OWNER_WORDS_NOTE_AUDIT, caller: typeof a.caller === "string" ? a.caller : "unknown", result: "not_rejected", steps })
    return { result: "not_rejected", kind, service_id: serviceId, title, files: plan, steps, ...(setting ? { redownload_setting: setting } : {}),
      ...(auditError ? { audit_error: auditError } : {}),
      message: "The release could not be blocklisted, so no file was deleted: without the blocklist the same copy could be grabbed again. steps says what failed; call again once it is fixed." }
  }
  for (const f of plan) await step(`delete file ${f.file_id}`, () => arr(`/${kind === "movie" ? "moviefile" : "episodefile"}/${f.file_id}`, { method: "DELETE" }))
  if (kind === "movie") {
    await step("keep monitored", async () => {
      const now = await radarr(`/movie/${serviceId}`)
      if (now.monitored === true) return "already monitored"
      await radarr(`/movie/${serviceId}`, { method: "PUT", body: { ...now, monitored: true } })
      return "monitoring turned back on"
    })
  } else {
    const wereOff = files.flatMap(({ episodes }) => episodes).filter((e) => e.monitored !== true).map((e) => e.id)
    await step("keep monitored", () => sonarr("/episode/monitor", { method: "PUT", body: { episodeIds, monitored: true } })
      .then(() => (wereOff.length ? `episodes monitored; turned on for ${wereOff.join(", ")}, which were off` : "episodes monitored")))
  }
  let early = null
  if (a.research === true) {
    await step("search again", async () => {
      early = await notOutYet(kind, serviceId)
      if (early) return `not searched: ${early.message}`
      const c = await arr("/command", { method: "POST", body: kind === "movie" ? { name: "MoviesSearch", movieIds: [serviceId] } : { name: "EpisodeSearch", episodeIds } })
      return `command ${c?.id ?? "queued"}`
    })
  }

  const auditError = auditQualityChange({ at: new Date().toISOString(), tool: "media_blocklist", action: "reject_file", kind, service_id: serviceId, title,
    files: plan, owner_words: ownerWords, owner_words_note: OWNER_WORDS_NOTE_AUDIT, caller: typeof a.caller === "string" ? a.caller : "unknown", steps })
  // The same release may also have brought episodes that were not named; they keep their files, and the reply says so.
  const downloadIds = new Set(plan.map((f) => f.grab?.download_id).filter(Boolean))
  const alsoFromRelease = kind === "series"
    ? [...new Set((Array.isArray(history) ? history : []).filter((h) => h.eventType === "grabbed" && downloadIds.has(h.downloadId) && h.episodeId !== undefined && !episodeIds.includes(h.episodeId)).map((h) => h.episodeId))]
    : []
  // Read back what the house now says, rather than trusting the calls above. A failed read-back is reported, not thrown: the changes above happened.
  try {
    return { ...(await readBackRejection({ a, kind, serviceId, arr, plan, grabIds, episodeIds, steps, setting, title, early })),
      ...(alsoFromRelease.length ? { also_from_this_release: { episode_ids: alsoFromRelease, note: "These episodes came from the same release and keep their files; name them in episode_ids to remove them too." } } : {}),
      ...(auditError ? { audit_error: auditError } : {}) }
  } catch (e) {
    return { result: "partly_rejected", kind, service_id: serviceId, title, files: plan, steps, ...(setting ? { redownload_setting: setting } : {}),
      read_back_error: e.message, ...(auditError ? { audit_error: auditError } : {}), owner_words_note: OWNER_WORDS_NOTE,
      message: "The steps above ran, but reading the result back failed; check with media_play_or_resolve and media_blocklist before telling anyone it is gone." }
  }
}

async function readBackRejection({ a, kind, serviceId, arr, plan, grabIds, episodeIds, steps, setting, title, early }) {
  const blocklist = await itemBlocklist(kind, serviceId)
  const releases = new Set(plan.map((f) => looseTitle(f.grab?.release)).filter(Boolean))
  const queue = await arr("/queue", { query: kind === "movie" ? { movieIds: serviceId } : { seriesIds: serviceId } }).catch(() => null)
  const queueRows = (queue?.records ?? []).filter((r) => r[idKeyOf(kind)] === serviceId && (kind === "movie" || episodeIds.includes(r.episodeId)))
  let after
  if (kind === "movie") {
    const now = await radarr(`/movie/${serviceId}`)
    after = { file_on_shelf: now.hasFile === true, monitored: now.monitored === true }
  } else {
    const eps = (await seriesEpisodes(serviceId)).filter((e) => episodeIds.includes(e.id))
    after = { file_on_shelf: eps.some((e) => e.hasFile), monitored: eps.every((e) => e.monitored === true), series_monitored: (await sonarr(`/series/${serviceId}`)).monitored === true }
  }
  const blocklisted = blocklist.filter((r) => releases.has(looseTitle(r.sourceTitle)))
  const checks = {
    file_gone: !after.file_on_shelf,
    release_blocklisted: grabIds.length ? blocklisted.length > 0 : null,
    still_monitored: after.monitored,
    nothing_regrabbed: a.research === true ? null : queueRows.length === 0,
    ...(setting?.paused ? { redownload_setting_restored: setting.restored } : {}),
  }
  const ok = steps.every((x) => x.ok) && Object.values(checks).every((v) => v !== false)
  return {
    result: ok ? "rejected" : "partly_rejected", kind, service_id: serviceId, title, files: plan, steps, checks, after,
    blocklist_entries: blocklistReport(blocklisted), queue: queueRows.map((r) => ({ title: r.title ?? null, status: r.status ?? null })),
    ...(setting ? { redownload_setting: setting } : {}),
    ...(grabIds.length ? {} : { no_grab_found: "No grab in the history produced this file (imported by hand?), so there was no release to blocklist; the file was still deleted." }),
    owner_words_note: OWNER_WORDS_NOTE,
    next_step: early ? `No new search was started. ${early.message}` : a.research === true ? "A new search was started; media_queue shows what it grabs."
      : `It stays wanted and will be grabbed when a good release appears. Pass research: true to search now.${kind === "series" && !after.series_monitored ? " The series itself is not monitored, so Sonarr will not look on its own; media_monitor can change that." : ""}`,
  }
}

async function previewRows(seriesId, downloadId) {
  const rows = await sonarr("/manualimport", { query: { downloadId, seriesId, filterExistingFiles: false } })
  return Array.isArray(rows) ? rows : []
}

const previewReport = (rows) => rows.map((r) => ({ path: r.path, name: r.name ?? null, parsed_season: r.seasonNumber ?? null,
  mapped_episodes: (r.episodes ?? []).map((e) => ({ episode_id: e.id ?? null, code: sxe(e), title: e.title ?? null })),
  quality: r.quality?.quality?.name ?? null, rejections: (r.rejections ?? []).map((x) => (typeof x === "string" ? x : x?.reason ?? String(x))) }))

export async function mediaManualImport(a) {
  if (a.service_id === undefined || a.service_id === null) return { result: "service_id_required" }
  if (!a.download_id) return { result: "download_id_required" }
  const seriesId = Number(a.service_id)
  const rows = await previewRows(seriesId, a.download_id)
  if (a.mode !== "import") return { mode: "preview", series_id: seriesId, download_id: a.download_id, files: previewReport(rows) }
  if (!Array.isArray(a.files) || !a.files.length || a.files.some((f) => !f || typeof f.path !== "string")) return { result: "files_required" }
  const paths = a.files.map((f) => f.path)
  if (new Set(paths).size !== paths.length) return { result: "duplicate_path" }
  const byPath = new Map(rows.map((r) => [r.path, r]))
  const unknown = a.files.filter((f) => !byPath.has(f.path)).map((f) => f.path)
  if (unknown.length) return { result: "path_not_in_preview", paths: unknown, files: previewReport(rows) }
  const seriesEps = await seriesEpisodes(seriesId)
  const own = new Set(seriesEps.map((e) => e.id))
  const foreign = a.files.flatMap((f) => (f.episode_ids ?? []).filter((id) => !own.has(id)))
  if (foreign.length) return { result: "episode_id_not_for_series", foreign_episode_ids: foreign }
  const empty = a.files.filter((f) => !Array.isArray(f.episode_ids) || !f.episode_ids.length).map((f) => f.path)
  if (empty.length) return { result: "episode_ids_required", paths: empty }
  const targets = a.files.flatMap((f) => f.episode_ids.map(Number))
  if (new Set(targets).size !== targets.length) return { result: "episode_id_on_two_files" }
  const files = a.files.map((f) => {
    const r = byPath.get(f.path)
    return { path: f.path, seriesId, episodeIds: f.episode_ids.map(Number), quality: r.quality, languages: r.languages, releaseGroup: r.releaseGroup ?? "",
             indexerFlags: r.indexerFlags ?? 0, releaseType: r.releaseType ?? "unknown", downloadId: a.download_id }
  })
  // Episodes that already had a file: Sonarr treats these imports as replacements, which is family-only (spec R12). The harness
  // guard stamps caller_rung; a call with no stamp (run outside the harness) is treated as family, as before.
  const replacing = seriesEps.filter((e) => e.hasFile && targets.includes(e.id)).map((e) => ({ episode_id: e.id, code: sxe(e) }))
  if (a.caller_rung === "friend" && replacing.length) return { result: "family_only", tool: "media_manual_import", argument: "files", replacing }
  const c = await sonarr("/command", { method: "POST", body: { name: "ManualImport", files, importMode: "auto" } })
  return { mode: "import", imported: a.files.map((f) => ({ path: f.path, episode_ids: f.episode_ids })), ...(replacing.length ? { replacing } : {}), command: { id: c?.id ?? null, name: c?.name ?? "ManualImport", status: c?.status ?? null } }
}

// ------------------------------------------------------- tool: fill missing
//
// The whole "get the missing episodes" job as one deterministic pass, so a long
// request no longer depends on the model chaining a dozen calls correctly
// (2026-10-03: The Chef Show took an owner hint, a wrong pack, an invented
// parameter and the step cap). Each call re-reads Sonarr, so it is safe to call
// again: in-flight grabs are never repeated, and once nothing is missing it says
// stop. Release names follow streaming numbering, so a release is matched to
// episodes only on evidence: an episode title, a season plus the air year, or a
// Sonarr parse whose own numbering agrees with the episode's TVDB or scene code.

const FILL_MAX_GRABS = 3
// One call runs up to FILL_MAX_PASSES passes inside FILL_BUDGET_MS; with the action grace that stays inside the 240 s tool timeout.
const FILL_BUDGET_MS = 180_000
const FILL_MAX_PASSES = 3
// A later pass starts only with at least this much of the budget left.
const FILL_MIN_PASS_MS = 20_000
const FILL_RECENT_GRAB_MS = 15 * 60_000
const FILL_EVIDENCE_ROWS = 5
// Under 1 MB in 30 minutes is stalled, not slow (2026-12-19: Harry trickled 16 KB in 45 minutes with 2.7 GB to go).
const FILL_STALL_CONFIRM_MS = 30 * 60_000
const STALL_FLOOR_BYTES = 1024 * 1024
const barelyMoved = (previous, left) => Boolean(previous) && left <= previous.sizeleft && previous.sizeleft - left < STALL_FLOOR_BYTES
const stuckFor30 = (previous, left, nowMs) => barelyMoved(previous, left) && nowMs - previous.at >= FILL_STALL_CONFIRM_MS
const isActive = (row) => row.status === "downloading" || row.status === "warning"

// Years in a release name, ignoring resolutions such as 1920x1080 and 2160p.
const yearsIn = (title) => new Set((String(title ?? "").match(/(?<![0-9x])(?:19|20)[0-9]{2}(?![0-9px])/gi) ?? []).map(Number))
const airYear = (e) => (e.airDate ? Number(String(e.airDate).slice(0, 4)) : null)
const hasWord = (haystack, needle) => needle.length > 0 && ` ${haystack} `.includes(` ${needle} `)
const rejectionTexts = (r) => (Array.isArray(r.rejections) ? r.rejections.map((x) => (typeof x === "string" ? x : x?.reason ?? String(x))) : [])
// "Doctor Who (2005)" and "The Office (US)" are named without the suffix in most releases.
export const seriesBaseTitle = (title) => normalizeTitle(String(title ?? "").replace(/\s*\((?:19|20)[0-9]{2}\)\s*$/, "").replace(/\s*\((?:us|uk|au|nz|ca)\)\s*$/i, ""))

// An episode title is evidence only when it is distinctive enough not to appear by chance:
// several words, or one long word that is not a generic release term.
const GENERIC_TITLE_WORDS = new Set(["special", "specials", "episode", "finale", "premiere", "extended", "complete", "unknown", "untitled", "trailer", "preview", "bonus"])
function episodeTitleIn(releaseNorm, episode) {
  const t = normalizeTitle(episode.title)
  const distinctive = t.includes(" ") ? t.length >= 6 : t.length >= 7 && !GENERIC_TITLE_WORDS.has(t) && !/^[0-9]+$/.test(t)
  return distinctive && hasWord(releaseNorm, t)
}

// Season named in a release title: "Season 2", "Temporada 2", "S02" (not "S02E01").
export function seasonInTitle(title) {
  const s = String(title ?? "")
  const word = s.match(/\b(?:season|temporada|saison|staffel)\s*0*([0-9]{1,2})\b/i)
  if (word) return Number(word[1])
  const code = s.match(/\bS0*([0-9]{1,2})(?![0-9]|\s*E[0-9])\b/i)
  return code ? Number(code[1]) : null
}

// Sonarr's mapping is trusted only when the numbering in the name is the episode's own or scene code.
function parseAgrees(release, episode) {
  const season = release.seasonNumber
  const numbers = Array.isArray(release.episodeNumbers) ? release.episodeNumbers : []
  const codes = [[episode.seasonNumber, episode.episodeNumber], [episode.sceneSeasonNumber, episode.sceneEpisodeNumber]]
  return codes.some(([s, e]) => Number.isInteger(s) && s === season && (numbers.length ? numbers.includes(e) : Boolean(release.fullSeason)))
}

// Which wanted episodes one release really holds, and on what evidence; or why it is unusable.
// A blocklisted release is still rejected, but says which wanted episodes it would hold, so a
// release blocklisted by mistake can be offered back to the owner.
export function matchReleaseToEpisodes(release, ctx) {
  const rejections = rejectionTexts(release)
  if (!rejections.some((x) => /blocklist/i.test(x))) return matchUnblocked(release, ctx, rejections)
  const m = matchUnblocked(release, ctx, rejections.filter((x) => !/blocklist/i.test(x)))
  if (m.reject === "other_series") return m
  return { reject: "blocklisted", ...(m.episode_ids ? { would_match: { episode_ids: m.episode_ids, basis: m.basis } } : {}) }
}

function matchUnblocked(release, { seriesId, seriesTitle, seriesYear, wanted, have }, rejections) {
  const title = release.title ?? ""
  const norm = normalizeTitle(title)
  const base = seriesBaseTitle(seriesTitle)
  if (!hasWord(norm, base)) return { reject: "other_series" }
  if (release.mappedSeriesId && seriesId && release.mappedSeriesId !== seriesId) return { reject: "other_series" }
  if (rejections.some((x) => /not wanted in profile|below .*minimum|custom format/i.test(x))) return { reject: "quality_not_wanted" }
  const wantedYears = new Set(wanted.map(airYear).filter(Boolean))
  // The series' own premiere year ("Show (2019) Season 2") says nothing about which season it is,
  // unless the missing episodes aired that year too.
  const years = new Set([...yearsIn(title)].filter((y) => y !== seriesYear || wantedYears.has(y)))
  if (years.size && ![...years].some((y) => wantedYears.has(y))) return { reject: "year_mismatch", years: [...years] }
  // Episode titles are looked for in the name with the series name taken out.
  const rest = ` ${norm} `.replace(` ${base} `, " ").trim()
  const byTitle = wanted.filter((e) => episodeTitleIn(rest, e))
  if (byTitle.length) return { episode_ids: byTitle.map((e) => e.id), basis: "episode_title" }
  if (have.some((e) => episodeTitleIn(rest, e))) return { reject: "holds_episodes_we_have" }
  const wantedById = new Map(wanted.map((e) => [e.id, e]))
  const mapped = (release.mappedEpisodeInfo ?? []).map((e) => e.id).filter((id) => id !== undefined && id !== null)
  const mappedWanted = mapped.filter((id) => wantedById.has(id))
  if (mappedWanted.length) {
    if (mappedWanted.every((id) => parseAgrees(release, wantedById.get(id)))) return { episode_ids: mappedWanted, basis: "sonarr_parse" }
    return { reject: "parse_disagrees_with_numbering" }
  }
  // A season pack named with the season and the air year of the missing episodes
  // ("The Chef Show [Season 2] (2020)"), whatever Sonarr's scene mapping says it holds.
  const season = seasonInTitle(title) ?? (release.fullSeason ? release.seasonNumber ?? null : null)
  if (season !== null && years.size && !/\bE[0-9]{1,3}\b/i.test(title)) {
    const covered = wanted.filter((e) => e.seasonNumber === season && years.has(airYear(e)))
    if (covered.length) return { episode_ids: covered.map((e) => e.id), basis: "season_and_air_year" }
  }
  return { reject: mapped.length ? "holds_episodes_we_have" : "no_episode_match" }
}

// Why a download is not going to finish on its own, or null while it may still be moving.
// `confirmed` is false when the only sign is a missing ETA not yet seen to persist; such a
// download is reported but never replaced.
export function stallReason(row, nowMs, previous) {
  const left = row.sizeleft ?? 0
  const noEta = !hasEta(row)
  const stuck = stuckFor30(previous, left, nowMs)
  if (isStalledRow(row, nowMs)) {
    if (left >= (row.size ?? 0)) return { stall: "never_started", confirmed: true }
    // Old and unfinished is not dead by age alone: a slow torrent with a real ETA is still moving.
    return noEta || stuck ? { stall: "unfinished_for_days", confirmed: true } : null
  }
  const ageHours = row.added ? (nowMs - Date.parse(row.added)) / 3_600_000 : 0
  if (!(isActive(row) && left > 0 && (noEta || stuck) && ageHours >= STALL_AFTER_HOURS)) return null
  return { stall: "no_peers", confirmed: stuck }
}

// Remaining size per download when it last moved at least STALL_FLOOR_BYTES, so a later call can tell stopped from slow.
// Kept on disk: every Butler restart starts a new MCP process, and an observation lost with it
// would leave a dead download unconfirmable (or make a fresh one look confirmed too early).
const PROGRESS_FORGET_MS = 14 * 24 * 3_600_000
// Observations further apart than this are not continuous: the download may have been paused
// and resumed in between, so the older one stops counting.
const PROGRESS_CONTINUITY_MS = 6 * 3_600_000
const progressPath = () => process.env.SANCTUARY_MEDIA_STATE ?? BUNDLE_PATHS.progress
let progressSeen = null
function readProgressFile() {
  const out = new Map()
  try {
    for (const [k, v] of Object.entries(JSON.parse(readFileSync(progressPath(), "utf8")))) {
      if (typeof v?.sizeleft === "number" && typeof v?.at === "number") out.set(k, { sizeleft: v.sizeleft, at: v.at, seen: typeof v.seen === "number" ? v.seen : v.at })
    }
  } catch { /* first run, or unreadable: start empty */ }
  return out
}
function loadProgress() {
  if (!progressSeen) progressSeen = readProgressFile()
  return progressSeen
}
// Merge with what another process (an overlapping restart) may have saved, keeping the
// later sighting per download, then replace the file atomically so a crash cannot truncate it.
function saveProgress(nowMs) {
  try {
    for (const [k, v] of readProgressFile()) {
      const mine = progressSeen.get(k)
      if (nowMs - v.seen <= PROGRESS_FORGET_MS && (!mine || v.seen > mine.seen)) progressSeen.set(k, v)
    }
    mkdirSync(dirname(progressPath()), { recursive: true, mode: 0o700 })
    const tmp = `${progressPath()}.tmp-${process.pid}`
    writeFileSync(tmp, JSON.stringify(Object.fromEntries(progressSeen)), { mode: 0o600 })
    renameSync(tmp, progressPath())
  } catch (e) {
    // Best effort: confirmation then waits for a later observation in this process.
    process.stderr.write(`media-mcp: download progress not saved: ${e.message}\n`)
  }
}
// Read-only look at the memory: what observeProgress would return, without recording a sighting.
function peekProgress(key, sizeleft, nowMs) {
  const previous = loadProgress().get(key)
  return previous && nowMs - previous.seen <= PROGRESS_CONTINUITY_MS ? previous : undefined
}
export const progressKey = (row, kind = "series") => `${kind}:${row.downloadId ?? `row:${row.id}`}`.toUpperCase()
function observeProgress(downloadId, sizeleft, nowMs) {
  const seen = loadProgress()
  for (const [k, v] of seen) if (nowMs - v.seen > PROGRESS_FORGET_MS) seen.delete(k)
  let previous = seen.get(downloadId)
  if (previous && nowMs - previous.seen > PROGRESS_CONTINUITY_MS) previous = undefined
  if (!barelyMoved(previous, sizeleft)) seen.set(downloadId, { sizeleft, at: nowMs, seen: nowMs })
  else seen.set(downloadId, { ...previous, seen: nowMs })
  saveProgress(nowMs)
  return previous
}

const importDone = (row) => (row.sizeleft ?? 0) === 0 || row.status === "completed"
const importNeeded = (row) => importDone(row) && ["importPending", "importBlocked", "importFailed"].includes(row.trackedDownloadState)

async function seriesGrabHistory(seriesId) {
  const list = await sonarr("/history/series", { query: { seriesId, eventType: "grabbed" } })
  return Array.isArray(list) ? list : []
}

async function runningImportFor(downloadId) {
  const list = await sonarr("/command")
  return (Array.isArray(list) ? list : []).some((c) => c.name === "ManualImport" && ["queued", "started"].includes(c.status)
    && (c.body?.files ?? []).some((f) => String(f.downloadId ?? "").toUpperCase() === String(downloadId).toUpperCase()))
}

// Map a finished download's files to the wanted episodes by title. Only a file whose name
// holds exactly one wanted episode title, and the only file holding it, is imported.
async function importByTitle(seriesId, seriesTitle, downloadId, wantedEps) {
  if (await runningImportFor(downloadId)) return { action: "import_already_running", download_id: downloadId }
  const rows = await previewRows(seriesId, downloadId)
  const base = seriesBaseTitle(seriesTitle)
  const picks = []
  const unmatched = []
  for (const r of rows) {
    const rest = ` ${normalizeTitle(`${r.name ?? ""} ${r.relativePath ?? ""}`)} `.replace(` ${base} `, " ").trim()
    const ids = wantedEps.filter((e) => episodeTitleIn(rest, e)).map((e) => e.id)
    if (ids.length === 1) picks.push({ row: r, ids })
    else unmatched.push(r.name ?? r.path)
  }
  const counts = new Map()
  for (const p of picks) counts.set(p.ids[0], (counts.get(p.ids[0]) ?? 0) + 1)
  const unique = picks.filter((p) => counts.get(p.ids[0]) === 1)
  for (const p of picks) if (!unique.includes(p)) unmatched.push(p.row.name ?? p.row.path)
  if (!unique.length) {
    return { action: "import_needs_mapping", download_id: downloadId, unmatched_files: unmatched,
             note: "No file names an episode title. Map them with media_manual_import (preview, then import by title from media_episodes)." }
  }
  const files = unique.map(({ row: r, ids }) => ({ path: r.path, seriesId, episodeIds: ids, quality: r.quality, languages: r.languages, releaseGroup: r.releaseGroup ?? "",
    indexerFlags: r.indexerFlags ?? 0, releaseType: r.releaseType ?? "unknown", downloadId }))
  const c = await sonarr("/command", { method: "POST", body: { name: "ManualImport", files, importMode: "auto" } })
  return { action: "imported_by_title", download_id: downloadId, command_id: c?.id ?? null,
           files: unique.map(({ row: r, ids }) => ({ file: r.name ?? r.path, episode_ids: ids })), ...(unmatched.length ? { unmatched_files: unmatched } : {}) }
}

const pct = (row) => ((row.size ?? 0) > 0 ? Math.round((((row.size ?? 0) - (row.sizeleft ?? 0)) / row.size) * 1000) / 10 : null)
const fillRunning = new Set()
// When each season or episode of a series was last searched, so repeat calls reach the ones a deadline cut off.
const lastSearched = new Map()
const FILL_ACTION_GRACE_MS = 45_000

export async function mediaFillMissing(a, opts = {}) {
  const found = await resolveLibraryItem({ kind: "series", service_id: a.service_id, title: a.series })
  if (!found.item) return { result: found.result, candidates: found.candidates, message: "Name the series by its Sonarr service_id or exact title." }
  const seriesId = found.item.id
  // One pass per series at a time: a retry after a timeout must not grab beside a pass still running.
  if (fillRunning.has(seriesId)) return { result: "already_running", series_id: seriesId, message: "A media_fill_missing call for this series is still running; its result covers this request." }
  fillRunning.add(seriesId)
  try {
    const budgetMs = opts.deadlineMs ?? FILL_BUDGET_MS
    const startedAt = Date.now()
    const actions = []
    // What earlier passes grabbed counts as in flight in later ones, even before Sonarr's queue and history show it.
    const held = []
    let out
    let passes = 0
    while (passes < FILL_MAX_PASSES) {
      const leftMs = budgetMs - (Date.now() - startedAt)
      if (passes > 0 && leftMs < FILL_MIN_PASS_MS) break
      out = await fillPass(a, seriesId, found.item.title, { ...opts, deadlineMs: leftMs, held })
      passes += 1
      actions.push(...out.actions)
      held.push(...(out.held ?? []))
      // Another pass helps only when this one ran out of time or grab room; a failed step is reported, not retried.
      if (!out.incomplete || out.errors) break
    }
    const { held: _held, ...result } = out
    return { ...result, actions, passes }
  } finally {
    fillRunning.delete(seriesId)
  }
}

async function fillPass(a, seriesId, seriesTitle, { nowMs = Date.now(), deadlineMs, held = [] }) {
  const startedAt = Date.now()
  const remainingMs = () => deadlineMs - (Date.now() - startedAt)
  const timeLeft = () => remainingMs() > 0
  // Grabs and imports may run a little past the search deadline, never past the harness timeout.
  const mayAct = () => remainingMs() > -FILL_ACTION_GRACE_MS
  const errors = []
  // Each step after the first reads is isolated: one failure is reported, the rest of the pass and its record survive.
  const attempt = async (step, fn) => {
    try { return await fn() } catch (e) { errors.push({ step, error: e.code ?? "failed", message: e.message }); return undefined }
  }
  const seriesYear = Number((await attempt("read series", () => sonarr(`/series/${seriesId}`)))?.year) || null
  const season = a.season_number === undefined || a.season_number === null ? null : Number(a.season_number)
  const scope = (await seriesEpisodes(seriesId, season ?? undefined)).filter((e) => (season === null ? e.seasonNumber > 0 : true))
  const aired = (e) => Boolean(e.airDateUtc ?? e.airDate) && Date.parse(e.airDateUtc ?? e.airDate) <= nowMs
  const missing = scope.filter((e) => !e.hasFile && aired(e))
  const wanted = missing.filter((e) => e.monitored)
  const have = scope.filter((e) => e.hasFile)
  const code = (e) => ({ episode_id: e.id, code: sxe(e), title: e.title ?? null, air_date: e.airDate ?? null })
  const base = { series_id: seriesId, series: seriesTitle, season_number: season, checked_at: new Date(nowMs).toISOString(),
                 on_shelf: { count: have.length, of: scope.filter(aired).length },
                 ...(missing.length > wanted.length ? { not_monitored_missing: missing.filter((e) => !e.monitored).map(code) } : {}) }
  if (!wanted.length) {
    return { ...base, goal_met: true, in_flight: [], not_found: [], actions: [],
             summary: `Nothing monitored is missing: ${have.length} of ${base.on_shelf.of} aired episodes are on the shelf.`,
             next_step: "Goal met: nothing is left to get." }
  }

  const actions = []
  const byId = new Map(wanted.map((e) => [e.id, e]))
  const queue = await itemQueue("series", seriesId)
  const history = await seriesGrabHistory(seriesId)
  const grabbedFor = new Map()
  for (const h of history) {
    // A client without download ids (e.g. a blackhole) is tracked by release title instead.
    const key = h.downloadId ? String(h.downloadId).toUpperCase() : h.sourceTitle ? `TITLE:${normalizeTitle(h.sourceTitle)}` : null
    if (!key) continue
    if (!grabbedFor.has(key)) grabbedFor.set(key, { ids: new Set(), date: h.date, title: h.sourceTitle })
    grabbedFor.get(key).ids.add(h.episodeId)
  }
  // Sonarr re-parses a tracked download's name, so its queue rows can point at the
  // wrong episodes; the grab history keeps the mapping the grab was made with.
  const downloads = new Map()
  for (const r of queue) {
    const key = String(r.downloadId ?? `row:${r.id}`).toUpperCase()
    if (!downloads.has(key)) downloads.set(key, { key, row: r, ids: new Set(grabbedFor.get(key)?.ids ?? []) })
    if (!grabbedFor.has(key)) downloads.get(key).ids.add(r.episodeId)
  }
  const queuedTitles = new Set(queue.map((r) => normalizeTitle(r.title)))
  for (const [key, g] of grabbedFor) {
    const recent = nowMs - Date.parse(g.date) < FILL_RECENT_GRAB_MS
    if (recent && !downloads.has(key) && !queuedTitles.has(normalizeTitle(g.title))) downloads.set(key, { key, row: null, ids: g.ids, title: g.title })
  }

  let cutShort = false
  const covered = new Set()
  const stalled = []
  const inFlight = []
  for (const d of downloads.values()) {
    const ids = wanted.map((e) => e.id).filter((id) => d.ids.has(id))
    if (!ids.length) continue
    const entry = { title: d.row?.title ?? d.title ?? null, download_id: d.row?.downloadId ?? d.key, episodes: ids.map((id) => sxe(byId.get(id))) }
    if (!d.row) { inFlight.push({ ...entry, state: "just_grabbed" }); ids.forEach((id) => covered.add(id)); continue }
    if (importNeeded(d.row)) {
      const done = mayAct() ? await attempt(`import ${d.row.downloadId}`, () => importByTitle(seriesId, seriesTitle, d.row.downloadId, ids.map((id) => byId.get(id)))) : undefined
      if (done) actions.push(done)
      inFlight.push({ ...entry, state: done?.action === "import_needs_mapping" ? "downloaded_needs_mapping" : done ? "importing" : mayAct() ? "downloaded_import_failed" : "downloaded_import_next_call" })
      if (!done) cutShort = true
      ids.forEach((id) => covered.add(id))
      continue
    }
    const why = stallReason(d.row, nowMs, observeProgress(progressKey(d.row), d.row.sizeleft ?? 0, nowMs))
    const info = { ...entry, percent: pct(d.row), queue_id: d.row.id, added: d.row.added ?? null }
    if (why) stalled.push({ ...info, ids, ...why })
    else { inFlight.push({ ...info, state: importDone(d.row) ? "importing" : "downloading" }); ids.forEach((id) => covered.add(id)) }
  }

  for (const h of held) {
    const ids = wanted.map((e) => e.id).filter((id) => h.ids.includes(id) && !covered.has(id))
    if (!ids.length) continue
    inFlight.push({ title: h.title, download_id: h.download_id, episodes: ids.map((id) => sxe(byId.get(id))), state: "just_grabbed" })
    ids.forEach((id) => covered.add(id))
  }
  const passHeld = []
  // Search for everything not covered by a moving download, stalled ones included.
  const need = wanted.filter((e) => !covered.has(e.id))
  const searched = []
  const searchedSeasons = new Set()
  const searchedEpisodes = new Set()
  const candidates = new Map()
  const rejected = new Map()
  const blockedMatches = new Map()
  const inFlightTitles = new Set([...downloads.values()].map((d) => normalizeTitle(d.row?.title ?? d.title)).filter(Boolean))
  const consider = (raw) => {
    for (const r of Array.isArray(raw) ? raw : []) {
      if (!r?.guid || candidates.has(r.guid) || rejected.has(r.guid)) continue
      const m = matchReleaseToEpisodes(r, { seriesId, seriesTitle, seriesYear, wanted: need, have })
      const sameAsInFlight = inFlightTitles.has(normalizeTitle(r.title))
      if (m.would_match && !sameAsInFlight) blockedMatches.set(r.guid, { raw: r, ids: m.would_match.episode_ids, basis: m.would_match.basis })
      if (m.reject || sameAsInFlight) { rejected.set(r.guid, { title: r.title ?? null, seeders: r.seeders ?? null, reason: sameAsInFlight ? "same_release_as_stalled_download" : m.reject }); continue }
      cacheRelease(`series:${r.guid}`, { ...releaseRow("series", r), service_id: seriesId, season_number: null, quality_raw: r.quality ?? null, languages_raw: r.languages ?? null })
      candidates.set(r.guid, { raw: r, ids: m.episode_ids, basis: m.basis })
    }
  }
  const searchTimeout = () => Math.max(5_000, Math.min(SEARCH_TIMEOUT_MS, remainingMs()))
  const hasSeededCandidate = (e) => [...candidates.values()].some((c) => (c.raw.seeders ?? 0) > 0 && c.ids.includes(e.id))
  const searchedAt = (key) => lastSearched.get(`${seriesId}:${key}`) ?? 0
  const markSearched = (key) => lastSearched.set(`${seriesId}:${key}`, Date.now())
  // Least recently searched first, so a deadline never starves the same seasons on every call.
  const seasons = [...new Set(need.map((e) => e.seasonNumber))].sort((x, y) => searchedAt(`s${x}`) - searchedAt(`s${y}`) || x - y)
  for (const s of seasons) {
    if (!timeLeft()) break
    searchedSeasons.add(s)
    markSearched(`s${s}`)
    searched.push(`Sonarr season search S${code2(s)}`)
    consider(await attempt(`season search S${code2(s)}`, () => sonarr("/release", { query: { seriesId, seasonNumber: s }, timeoutMs: searchTimeout() })))
  }
  const episodeOrder = need.filter((x) => !hasSeededCandidate(x)).sort((x, y) => searchedAt(`e${x.id}`) - searchedAt(`e${y.id}`))
  for (const e of episodeOrder.slice(0, MAX_EPISODE_SEARCHES)) {
    if (!timeLeft()) break
    searchedEpisodes.add(e.id)
    markSearched(`e${e.id}`)
    searched.push(`Sonarr episode search ${sxe(e)}`)
    consider(await attempt(`episode search ${sxe(e)}`, () => sonarr("/release", { query: { episodeId: e.id }, timeoutMs: searchTimeout() })))
  }

  // Episodes whose only matching releases are on the blocklist. With the owner's words such a
  // release joins the candidates and its blocklist entry is lifted only once it is actually being
  // grabbed (an unseeded one then waits for peers and is kept); without, it is reported.
  const covers = (id) => [...candidates.values()].some((c) => c.ids.includes(id))
  const blockedOnly = [...blockedMatches.values()].filter((b) => b.ids.some((id) => !covers(id)))
  const ownerRetry = typeof a.retry_blocklisted === "string" ? a.retry_blocklisted.trim() : ""
  const blockedLeft = new Map()
  if (blockedOnly.length) {
    const entries = (await attempt("read blocklist", () => itemBlocklist("series", seriesId))) ?? []
    for (const b of blockedOnly) {
      const ids = entries.filter((x) => normalizeTitle(x.sourceTitle) === normalizeTitle(b.raw.title)).map((x) => x.id)
      blockedLeft.set(b.raw.guid, { b, blocklist_ids: ids })
      if (ownerRetry && ids.length) {
        cacheRelease(`series:${b.raw.guid}`, { ...releaseRow("series", b.raw), service_id: seriesId, season_number: null, quality_raw: b.raw.quality ?? null, languages_raw: b.raw.languages ?? null })
        candidates.set(b.raw.guid, { ...b, blocklistIds: ids })
      }
    }
  }
  const lifted = new Set()
  const liftFor = async (c) => {
    const ids = c.blocklistIds.filter((id) => !lifted.has(id))
    if (ids.length && !(await attempt("remove from blocklist", async () => { await sonarr("/blocklist/bulk", { method: "DELETE", body: { ids } }); return true }))) return false
    ids.forEach((id) => lifted.add(id))
    if (ids.length) actions.push({ action: "removed_from_blocklist", title: c.raw.title ?? null, owner_words: ownerRetry })
    return true
  }

  // Seeded releases first, then the ones that cover the most, then the best seeded.
  const ranked = [...candidates.values()].sort((x, y) =>
    Number((y.raw.seeders ?? 0) > 0) - Number((x.raw.seeders ?? 0) > 0) || y.ids.length - x.ids.length || (y.raw.seeders ?? 0) - (x.raw.seeders ?? 0))
  const remaining = new Set(need.map((e) => e.id))
  const stalledIds = new Set(stalled.flatMap((s) => s.ids))
  // Until a stall is confirmed on a later call, its episodes are not fetched a second time.
  const unconfirmedIds = new Set(stalled.filter((s) => !s.confirmed).flatMap((s) => s.ids))
  for (const s of stalled.filter((x) => !x.confirmed)) {
    s.alternative = ranked.some((c) => (c.raw.seeders ?? 0) > 0 && s.ids.every((id) => c.ids.includes(id)))
  }
  const deferred = new Set()
  let grabs = 0
  for (const c of ranked) {
    const seeded = (c.raw.seeders ?? 0) > 0
    // An unseeded release is no better than a stalled download: never fetch those episodes twice that way.
    const ids = c.ids.filter((id) => remaining.has(id) && !unconfirmedIds.has(id) && (seeded || !stalledIds.has(id)))
    if (!ids.length || !c.raw.quality) continue
    if (grabs >= FILL_MAX_GRABS || !mayAct()) { ids.forEach((id) => deferred.add(id)); cutShort ||= !mayAct(); continue }
    const body = { guid: c.raw.guid, indexerId: c.raw.indexerId, seriesId, episodeIds: ids, shouldOverride: true, quality: c.raw.quality, languages: Array.isArray(c.raw.languages) ? c.raw.languages : [] }
    const post = async () => (await sonarr("/release", { method: "POST", body })) ?? {}
    let res
    if (c.blocklistIds) {
      // Grab first; lift the entry after it succeeds, or before one retry if Sonarr refused it as blocklisted.
      try { res = await post() } catch { res = undefined }
      const liftedOk = await liftFor(c)
      if (!res && liftedOk) res = await attempt(`grab ${c.raw.title}`, post)
      if (!res) continue
      blockedLeft.delete(c.raw.guid)
      for (const [g, x] of blockedLeft) if (normalizeTitle(x.b.raw.title) === normalizeTitle(c.raw.title)) blockedLeft.delete(g)
    } else {
      res = await attempt(`grab ${c.raw.title}`, post)
    }
    if (!res) continue
    grabs += 1
    ids.forEach((id) => remaining.delete(id))
    actions.push({ action: "grabbed", title: c.raw.title ?? null, indexer: c.raw.indexer ?? null, seeders: c.raw.seeders ?? null, matched_by: c.basis,
                   episodes: ids.map((id) => sxe(byId.get(id))), download_id: res.downloadId ?? null, ...(seeded ? {} : { may_never_finish: true }) })
    inFlight.push({ title: c.raw.title ?? null, download_id: res.downloadId ?? null, episodes: ids.map((id) => sxe(byId.get(id))), state: "just_grabbed" })
    passHeld.push({ title: c.raw.title ?? null, download_id: res.downloadId ?? null, ids })
    // Only after the replacement is grabbed, and only for a confirmed stall it fully covers with a seeded release.
    if (!seeded) continue
    for (const s of stalled.filter((x) => !x.replaced && x.confirmed && x.ids.every((id) => ids.includes(id)))) {
      const removed = await attempt(`blocklist ${s.title}`, async () => { await sonarr(`/queue/${s.queue_id}`, { method: "DELETE", query: { removeFromClient: true, blocklist: true, skipRedownload: true } }); return true })
      if (!removed) continue
      s.replaced = true
      actions.push({ action: "blocklisted_stalled", title: s.title, percent: s.percent, stall: s.stall })
    }
  }
  for (const s of stalled.filter((x) => !x.replaced)) {
    const alsoGrabbed = s.ids.every((id) => !remaining.has(id))
    inFlight.push({ title: s.title, download_id: s.download_id, episodes: s.episodes, percent: s.percent, queue_id: s.queue_id, added: s.added, state: "stalled", stall: s.stall,
                    ...(s.confirmed ? {} : { stall_confirmed: false }),
                    note: !s.confirmed && s.alternative ? "A seeded alternative exists; a later call replaces this download once the stall is confirmed (no progress for 30 minutes)."
                      : alsoGrabbed ? "Releases for some of these episodes were grabbed; this download was kept for the rest."
                      : "No other usable release was found, so this download was kept in case peers return." })
    s.ids.forEach((id) => remaining.delete(id))
  }

  const open = need.filter((e) => remaining.has(e.id) && !deferred.has(e.id))
  const unsearched = open.filter((e) => !searchedSeasons.has(e.seasonNumber) && !searchedEpisodes.has(e.id))
  const notFound = open.filter((e) => !unsearched.includes(e)).map(code)
  const stuck = inFlight.filter((x) => x.state === "stalled")
  let evidence
  if ((notFound.length || stuck.length) && timeLeft()) {
    // What exists on the indexers under any name, so a "can't find it" is backed by a listing. Best effort.
    evidence = []
    const target = notFound.length ? need.filter((e) => notFound.some((n) => n.episode_id === e.id)) : wanted
    const ys = [...new Set(target.map((e) => e.airDate?.slice(0, 4)).filter(Boolean))].slice(0, 2)
    const scene = [...new Set(target.map((e) => e.sceneSeasonNumber).filter((n) => Number.isInteger(n)))].slice(0, 1)
    const queries = [...(ys.length ? ys : [""]).map((y) => `${seriesTitle} ${y}`.trim()), ...scene.map((n) => `${seriesTitle} S${code2(n)}`)]
    for (const q of queries) {
      if (!timeLeft()) break
      const raw = await attempt(`indexer evidence "${q}"`, () => prowlarr("/search", { query: { query: q, type: "search", limit: 100 }, timeoutMs: searchTimeout() }))
      if (!Array.isArray(raw)) continue
      // Indexers answer free text loosely ("Vegas Chef Prizefight"); keep only releases named for this series.
      const own = raw.filter((r) => hasWord(normalizeTitle(r.title), seriesBaseTitle(seriesTitle)))
      const rows = own.sort((x, y) => (y.seeders ?? -1) - (x.seeders ?? -1)).slice(0, FILL_EVIDENCE_ROWS)
      evidence.push({ query: q, results: own.length, top: rows.map((r) => ({ title: r.title ?? null, seeders: r.seeders ?? null, indexer: r.indexer ?? null })) })
    }
  }
  const blockedReport = []
  for (const { b, blocklist_ids } of blockedLeft.values()) {
    if (blockedReport.some((x) => normalizeTitle(x.title) === normalizeTitle(b.raw.title))) continue
    blockedReport.push({ title: b.raw.title ?? null, seeders: b.raw.seeders ?? null, episodes: b.ids.map((id) => sxe(byId.get(id))), blocklist_ids })
  }
  const incomplete = cutShort || deferred.size > 0 || unsearched.length > 0 || !timeLeft() || errors.length > 0
  const moving = inFlight.filter((x) => x.state !== "stalled").length
  const unseeded = actions.filter((x) => x.action === "grabbed" && x.may_never_finish)
  const summary = [
    `${have.length} of ${base.on_shelf.of} aired episodes are on the shelf; ${wanted.length} monitored ${wanted.length === 1 ? "episode is" : "episodes are"} missing.`,
    grabs ? `Grabbed ${grabs} release${grabs === 1 ? "" : "s"} now.` : "",
    unseeded.length ? `${unseeded.map((x) => x.title).join("; ")} ${unseeded.length === 1 ? "has no seeders: it waits" : "have no seeders: they wait"} for peers and may not finish.` : "",
    moving ? `${moving} download(s) in progress.` : "",
    stuck.length ? `${stuck.length} download(s) stalled with no peers and no other usable release (${stuck.map((s) => `${s.title} at ${s.percent}%`).join("; ")}).` : "",
    notFound.length ? `No usable release found for ${notFound.map((e) => e.code).join(", ")}.` : "",
    blockedReport.length ? `The only matching release${blockedReport.length === 1 ? " is" : "s are"} on the blocklist: ${blockedReport.map((x) => `${x.title} (${x.seeders ?? 0} seeders)`).join("; ")}.` : "",
    deferred.size || unsearched.length ? `${deferred.size + unsearched.length} episode(s) not handled yet in this pass.` : "",
    errors.length ? `${errors.length} step(s) failed: ${errors.map((x) => x.step).join("; ")}.` : "",
  ].filter(Boolean).join(" ")
  const nextStep = incomplete && errors.length
    ? "Some steps failed (listed in errors); calling media_fill_missing again retries them."
    : incomplete
    ? "Time ran out before every episode was handled; calling media_fill_missing again continues from the ones listed as deferred or unsearched."
    : stuck.length || notFound.length
      ? "Everything findable is requested; what is still missing is listed with why. Calling media_fill_missing later retries those."
      : unseeded.length
        ? "Everything findable is requested; the unseeded grab waits for peers and may not finish. An await_condition watch can bring this back to media_fill_missing later."
        : "Work is in progress: everything findable is requested and downloading. Calling media_fill_missing later imports and confirms it."
  const blockedHint = !blockedReport.length ? ""
    : ownerRetry ? " The owner's retry could not take the blocklisted release back (see errors and blocklisted_matches)."
    : " The only matching release is on the blocklist; media_fill_missing with retry_blocklisted set to the asker's own words takes it off and grabs it."
  return { ...base, goal_met: false, in_flight: inFlight, not_found: notFound, actions,
           ...(deferred.size ? { deferred: need.filter((e) => deferred.has(e.id)).map(code) } : {}), ...(unsearched.length ? { unsearched: unsearched.map(code) } : {}),
           searched, ...(blockedReport.length ? { blocklisted_matches: blockedReport } : {}), ...(rejected.size ? { rejected_releases: [...rejected.values()].slice(0, 12) } : {}), ...(evidence ? { indexer_evidence: evidence } : {}),
           ...(errors.length ? { errors } : {}), ...(incomplete ? { incomplete: true } : {}), summary, next_step: nextStep + blockedHint, held: passHeld }
}

// ------------------------------------------------- tool: quality profiles

// Radarr and Sonarr keep the upgrade rules (whether a better release may replace a file, and the quality at which they
// stop) in a quality profile. The Butler once told the owner this was "config-screen-only"; it is an ordinary API, so it
// is a typed tool: read profiles, set cutoff and upgradeAllowed, and put a movie or series on a profile. Writes are a
// dry run unless dry_run is false, and return before, after and applied_at like media_diagnose_and_fix.

const itemQualityId = (i) => i.quality?.id ?? i.id
const itemQualityName = (i) => i.quality?.name ?? i.name

function profileView(p) {
  const items = p.items ?? []
  const cutoffItem = items.find((i) => itemQualityId(i) === p.cutoff)
  return { id: p.id, name: p.name, upgrade_allowed: Boolean(p.upgradeAllowed), cutoff: p.cutoff ?? null,
           cutoff_name: cutoffItem ? itemQualityName(cutoffItem) : null,
           qualities: items.map((i) => ({ id: itemQualityId(i), name: itemQualityName(i), allowed: Boolean(i.allowed), ...(i.items?.length ? { group: true } : {}) })) }
}

const profileNotFound = (id) => ({ result: "no_such_profile", profile_id: id, message: "No quality profile has that id; call media_quality_profile with action read to list them." })
const isHttp404 = (e) => /_http_404$/.test(e?.code ?? "")

async function getProfile(kind, id) {
  try { return await arrFor(kind)(`/qualityprofile/${id}`) } catch (e) { if (isHttp404(e)) return null; throw e }
}

async function getItem(kind, serviceId) {
  try { return await arrFor(kind)(`/${kind === "series" ? "series" : "movie"}/${serviceId}`) } catch (e) { if (isHttp404(e)) return null; throw e }
}

// One line per applied change: what changed, the owner's words that asked for it, who called, and when.
const qualityAuditPath = () => process.env.SANCTUARY_MEDIA_AUDIT ?? BUNDLE_PATHS.qualityAudit
function auditQualityChange(entry) {
  try {
    mkdirSync(dirname(qualityAuditPath()), { recursive: true })
    appendFileSync(qualityAuditPath(), `${JSON.stringify(entry)}\n`)
    return null
  } catch (e) { return `${e.code ?? e.message}` }
}
const titlesUsing = async (kind, profileId) => (await arrFor(kind)(kind === "series" ? "/series" : "/movie")).filter((t) => t.qualityProfileId === profileId).length
const OWNER_WORDS_NOTE = "owner_words is logged as the caller's claim in the audit file; the tool cannot verify the owner said it."
const OWNER_WORDS_NOTE_AUDIT = "claimed by the caller; not verified"
const OWNER_WORDS_REQUIRED = { result: "owner_words_required", message: "Pass owner_words with the owner's own words asking for this change (a verbatim quote), or leave dry_run true. Nothing was changed." }

const itemView = (item) => ({ service_id: item.id, title: item.title ?? null, quality_profile_id: item.qualityProfileId ?? null })
const UPGRADE_NEXT_STEP = "The profile now allows the upgrade. Call media_search_now (or media_release_search) for the item so Radarr/Sonarr looks for a better release; there is no settings page left for the owner to open."

// Release profiles are the apps' own rules for which releases to take: a release whose title holds an ignored term is never
// grabbed, and one missing a required term is skipped. Writes follow media_quality_profile: dry run first, owner_words to apply.
const releaseProfileView = (p) => ({ id: p.id, name: p.name ?? null, enabled: p.enabled !== false,
  ignored: [].concat(p.ignored ?? []), required: [].concat(p.required ?? []) })
const termList = (v) => (Array.isArray(v) ? v : typeof v === "string" ? [v] : []).map((x) => String(x).trim()).filter(Boolean)

export async function mediaReleaseProfile(a) {
  if (!kindOk(a)) return invalidKind()
  const action = a.action ?? "read"
  const client = arrFor(a.kind)
  const profiles = await client("/releaseprofile")
  if (action === "read") return { kind: a.kind, result: "release_profiles", profiles: profiles.map(releaseProfileView) }
  if (action !== "set") return { result: "invalid_action", message: "action must be 'read' or 'set'." }
  const name = typeof a.name === "string" ? a.name.trim() : ""
  if (!name) return { result: "name_required", message: "Pass name: the release profile to create or change (matched case-insensitively)." }
  const ignored = termList(a.ignored)
  const required = termList(a.required)
  if (!ignored.length && !required.length && a.enabled === undefined) {
    return { result: "no_change_requested", message: "Pass ignored terms, required terms or enabled." }
  }
  const current = profiles.find((p) => String(p.name ?? "").toLowerCase() === name.toLowerCase())
  const before = current ? releaseProfileView(current) : null
  const next = { ...(current ?? { name, indexerId: 0, tags: [] }),
    enabled: a.enabled ?? current?.enabled ?? true,
    ignored: a.ignored !== undefined ? ignored : [].concat(current?.ignored ?? []),
    required: a.required !== undefined ? required : [].concat(current?.required ?? []) }
  const after = releaseProfileView({ ...next, id: current?.id ?? null })
  if (a.dry_run !== false) return { kind: a.kind, result: "dry_run", before, after, message: "Nothing changed. Pass dry_run false with owner_words to apply." }
  const ownerWords = typeof a.owner_words === "string" ? a.owner_words.trim() : ""
  if (!ownerWords) return OWNER_WORDS_REQUIRED
  const saved = current
    ? await client(`/releaseprofile/${current.id}`, { method: "PUT", body: next })
    : await client("/releaseprofile", { method: "POST", body: next })
  const failed = auditQualityChange({ at: new Date().toISOString(), tool: "media_release_profile", action, kind: a.kind, owner_words: ownerWords,
    owner_words_note: OWNER_WORDS_NOTE_AUDIT, caller: typeof a.caller === "string" ? a.caller : "unknown", before, after })
  return { kind: a.kind, result: current ? "updated" : "created", before, after: releaseProfileView({ ...next, ...(saved ?? {}) }),
    applied_at: new Date().toISOString(), owner_words_note: OWNER_WORDS_NOTE, ...(failed ? { audit_error: failed } : {}) }
}

export async function mediaQualityProfile(a) {
  if (!kindOk(a)) return invalidKind()
  const action = a.action ?? "read"
  const dryRun = a.dry_run !== false
  const hasProfileId = a.profile_id !== undefined && a.profile_id !== null
  const hasServiceId = a.service_id !== undefined && a.service_id !== null
  const client = arrFor(a.kind)
  const ownerWords = typeof a.owner_words === "string" ? a.owner_words.trim() : ""
  if (!dryRun && action !== "read" && !ownerWords) return OWNER_WORDS_REQUIRED
  const audit = (entry) => {
    const failed = auditQualityChange({ at: new Date().toISOString(), tool: "media_quality_profile", action, kind: a.kind, owner_words: ownerWords, owner_words_note: OWNER_WORDS_NOTE_AUDIT, caller: typeof a.caller === "string" ? a.caller : "unknown", ...entry })
    return failed ? { audit_error: failed, owner_words_note: OWNER_WORDS_NOTE } : { owner_words_note: OWNER_WORDS_NOTE }
  }

  if (action === "read") {
    let profiles
    if (hasProfileId) {
      const one = await getProfile(a.kind, Number(a.profile_id))
      if (!one) return profileNotFound(Number(a.profile_id))
      profiles = [one]
    } else {
      profiles = await client("/qualityprofile")
    }
    const out = { kind: a.kind, result: "profiles", profiles: profiles.map(profileView) }
    if (hasServiceId) {
      const item = await getItem(a.kind, Number(a.service_id))
      if (!item) return { result: "no_such_item", kind: a.kind, service_id: Number(a.service_id) }
      out.item = itemView(item)
    }
    return out
  }

  if (action === "set_upgrade") {
    if (!hasProfileId) return { result: "profile_id_required" }
    const wantsCutoff = a.cutoff !== undefined || a.cutoff_name !== undefined
    if (!wantsCutoff && a.upgrade_allowed === undefined) {
      return { result: "no_change_requested", message: "Pass upgrade_allowed and/or cutoff (a quality id) or cutoff_name." }
    }
    const current = await getProfile(a.kind, Number(a.profile_id))
    if (!current) return profileNotFound(Number(a.profile_id))
    const next = { ...current }
    if (wantsCutoff) {
      const wanted = (current.items ?? []).find((i) => (a.cutoff !== undefined ? itemQualityId(i) === Number(a.cutoff) : String(itemQualityName(i)).toLowerCase() === String(a.cutoff_name).toLowerCase()))
      if (!wanted) return { result: "cutoff_not_in_profile", profile_id: current.id, qualities: profileView(current).qualities }
      next.cutoff = itemQualityId(wanted)
    }
    if (a.upgrade_allowed !== undefined) next.upgradeAllowed = Boolean(a.upgrade_allowed)
    const before = profileView(current)
    const after = profileView(next)
    if (before.cutoff === after.cutoff && before.upgrade_allowed === after.upgrade_allowed) return { action, dry_run: dryRun, result: "unchanged", before, after: before }
    if (dryRun) {
      const shared = await titlesUsing(a.kind, current.id)
      return { action, dry_run: true, result: "would_apply", before, after, titles_using_profile: shared,
               warning: `This profile is used by ${shared} ${a.kind === "series" ? "series" : "movie"} title(s) and the change applies to all of them. To change one title only, use action assign with that title's service_id and another profile.`,
               would_do: `Set ${a.kind === "series" ? "Sonarr" : "Radarr"} profile "${current.name}" to upgrade_allowed=${after.upgrade_allowed} with cutoff ${after.cutoff_name ?? after.cutoff}. Call again with dry_run false to apply.` }
    }
    const saved = await client(`/qualityprofile/${current.id}`, { method: "PUT", body: next })
    const appliedAfter = profileView(saved ?? next)
    return { action, dry_run: false, applied_at: new Date().toISOString(), result: "applied", before, after: appliedAfter, ...audit({ profile_id: current.id, before, after: appliedAfter }), next_step: UPGRADE_NEXT_STEP }
  }

  if (action === "assign") {
    if (!hasServiceId) return { result: "service_id_required" }
    if (!hasProfileId) return { result: "profile_id_required" }
    const item = await getItem(a.kind, Number(a.service_id))
    if (!item) return { result: "no_such_item", kind: a.kind, service_id: Number(a.service_id) }
    const profile = await getProfile(a.kind, Number(a.profile_id))
    if (!profile) return profileNotFound(Number(a.profile_id))
    const before = itemView(item)
    const after = itemView({ ...item, qualityProfileId: profile.id })
    if (before.quality_profile_id === profile.id) return { action, dry_run: dryRun, result: "unchanged", before, after: before }
    if (dryRun) {
      return { action, dry_run: true, result: "would_apply", before, after, profile: profileView(profile),
               would_do: `Put "${item.title ?? item.id}" on the "${profile.name}" profile. Call again with dry_run false to apply.` }
    }
    const saved = await client(`/${a.kind === "series" ? "series" : "movie"}/${item.id}`, { method: "PUT", body: { ...item, qualityProfileId: profile.id } })
    const assignedAfter = itemView(saved ?? { ...item, qualityProfileId: profile.id })
    return { action, dry_run: false, applied_at: new Date().toISOString(), result: "applied", before, after: assignedAfter,
             ...audit({ service_id: item.id, profile_id: profile.id, before, after: assignedAfter }), profile: profileView(profile), next_step: UPGRADE_NEXT_STEP }
  }

  return { result: "invalid_action", message: "action must be read, set_upgrade or assign." }
}

// ------------------------------------------------------------------- schema

// The harness waits 30 s for a tool call unless the tool declares longer; indexer searches can take minutes.
const TIMEOUT_META_KEY = "ouro.bot/timeoutMs"

const TOOL_LIST = [
  {
    name: "media_search",
    annotations: { readOnlyHint: true },
    description: "Search or browse the household media catalogue. Use `query` for a title lookup: partial and misspelled titles are matched against the library first (Sonarr, Radarr, Jellyfin) and returned as `library_matches` with their kind, service id, has_file and monitored, and when nothing in the library matches, `lookup_candidates` (TVDB/TMDB) cover titles not in the library. Whether a title is on the shelf, or exists at all, comes from a lookup made this turn, not from memory or an earlier reply; a title is missing only when both library_matches and lookup_candidates are empty. Use `genres`/`keywords`/`year_range` to browse by mood (e.g. keywords ['autumn','thanksgiving'] for cozy fall films). `on_shelf: true` restricts to what is already downloaded, `false` to what is not, omit for both. Every item carries on_shelf and shelf_state, read from Radarr/Sonarr this call (library_matches show the has_file and queued they come from): available (a file is on disk), downloading (a queue row), in_radarr_not_downloading/in_sonarr_not_downloading, not_on_shelf, or unknown_library_unreadable. Items carry their tmdb_id so a follow-up media_request needs no second lookup.",
    inputSchema: { type: "object", properties: {
      query: { type: "string", description: "Title or free text. Omit to browse by filters." },
      kind: { type: "string", enum: ["movie", "series", "any"], description: "Default any." },
      year_range: { type: "array", items: { type: "number" }, minItems: 2, maxItems: 2, description: "[minYear, maxYear]" },
      genres: { type: "array", items: { type: "string" }, description: "TMDB genre names, e.g. ['Romance','Drama']." },
      keywords: { type: "array", items: { type: "string" }, description: "TMDB keywords, e.g. ['autumn','small town']. Best lever for mood/vibe requests." },
      on_shelf: { type: "boolean", description: "true = only what we already have; false = only what we don't; omit = both." },
      limit: { type: "number", description: "1-20, default 12." },
      sort: { type: "string", enum: ["relevance", "release_year"] },
    } },
  },
  {
    name: "media_request",
    description: "Request a film or series so it gets downloaded. Give tmdb_id when known (from media_search), otherwise title plus optional year. Idempotent: if it was already requested you get approval_state 'already_requested' and duplicate_of instead of a second request. Returns the downstream sonarr_id/radarr_id so media_request_status needs no re-resolution. Someone asking is the request: this call makes it, and the reply says what happened, so nobody needs Jellyseerr or another screen to ask for it themselves.",
    inputSchema: { type: "object", properties: {
      tmdb_id: { type: "number" },
      title: { type: "string" },
      year: { type: "number" },
      kind: { type: "string", enum: ["movie", "series"] },
      season_number: { type: "number", description: "Series only. Omit to request all seasons." },
    } },
  },
  {
    name: "media_request_status",
    annotations: { readOnlyHint: true },
    description: "One call, every stage: request, indexer search, download, file on disk, plus acquisition-chain health and a deterministic `diagnosis` block naming what is stuck, why, and the fix. Use this for any 'is it here yet?' or 'why hasn't X downloaded?' question. A queue row is not proof of progress: a release sitting at zero bytes comes back as stalled, not as downloading. diagnosis.summary names the cause from what each stage reports.",
    inputSchema: { type: "object", properties: {
      request_id: { type: "string", description: "e.g. jellyseerr:42" },
      tmdb_id: { type: "number" },
      title: { type: "string" },
    } },
  },
  {
    name: "media_diagnose_and_fix",
    description: "Act on a stuck request. Omit `action` to apply the fix that media_request_status already identified, including 'blocklist_and_research' for a release that has stalled at zero bytes. Returns 'rejected_fix_unsafe' without acting when the acquisition chain itself is down, because re-searching does nothing then. dry_run shows the fix without acting.",
    inputSchema: { type: "object", properties: {
      request_id: { type: "string" }, tmdb_id: { type: "number" }, title: { type: "string" },
      action: { type: "string", enum: ["rescan", "enable_monitoring", "force_import_scan", "blocklist_and_research", "report_only"] },
      dry_run: { type: "boolean" },
    } },
  },
  {
    name: "media_chain_health",
    annotations: { readOnlyHint: true },
    description: "Health of the whole acquisition chain: Prowlarr indexers, their failure state, and whether Prowlarr is syncing to Sonarr/Radarr. Call this when several things are stuck at once, or before telling anyone a specific title is the problem — a dead chain blocks everything and is the single most likely cause. An empty queue is not evidence that all is well; check the chain before blaming a title or the indexer provider's credit.",
    inputSchema: { type: "object", properties: {} },
  },
  {
    name: "media_play_or_resolve",
    description: "Resolve something on the shelf to a playable link plus what is actually on disk (episode counts, size, path). If it is not playable you get the same diagnosis block explaining why.",
    inputSchema: { type: "object", properties: {
      request_id: { type: "string" }, tmdb_id: { type: "number" }, title: { type: "string" },
    } },
  },
  {
    name: "media_queue",
    description: "View of the Sonarr/Radarr download queue, torrent and usenet alike: for each row the title, status, trackedDownloadState, percent, timeleft, size left, download client and whether it is stalled. Use this to see whether a series or movie download is progressing (this is the tool for torrent downloads; sanctuary_get_download_queue only sees the usenet/SABnzbd queue). Give service_id, tmdb_id or title for one item, or omit them for the whole queue of that kind. It grabs nothing. Its one write is the household's standing rule: a download that is a program rather than a video (.exe, .scr, .bat, .msi, .cmd, .com, .vbs, .ps1, .lnk, .zip, or flagged by Sonarr/Radarr as an executable) is a fake release, so it is removed, blocklisted and listed in cleared_fakes; that needs no one's decision. Seeders and peers are not reported by Sonarr/Radarr; use media_indexer_search for a release's seeders. While a watched download is in the queue and media_fill_missing has not reported goal_met, answer each ticking check with resolve_await verdict 'no'.",
    inputSchema: { type: "object", properties: {
      kind: { type: "string", enum: ["series", "movie"] },
      service_id: { type: "number", description: "Sonarr series id or Radarr movie id." },
      tmdb_id: { type: "number" },
      title: { type: "string", description: "Exact or near-exact library title." },
    }, required: ["kind"] },
  },
  {
    name: "media_search_now",
    description: "Asks Sonarr or Radarr to search again for a series or movie already in the library (by service_id, tmdb_id or title) and returns what it started and the item's queue. A film not out on digital yet is not searched for (result not_out_yet, with its dates): it stays wanted and Radarr grabs it when it is out.",
    inputSchema: { type: "object", properties: {
      kind: { type: "string", enum: ["series", "movie"] },
      service_id: { type: "number", description: "Sonarr series id or Radarr movie id." },
      title: { type: "string" },
      tmdb_id: { type: "number" },
    }, required: ["kind"] },
  },
  {
    name: "media_blocklist_stalled",
    description: "Clear stuck downloads for a series or movie already in Sonarr/Radarr: remove stalled queue rows from the download client, blocklist those releases so they are not grabbed again, then search again (research, default true). Use this to clear stuck or stalled downloads; no Jellyseerr request id is needed. Without queue_ids it targets the item's stalled rows; with queue_ids only those, and each must belong to the item. A download still moving, or stalled but not yet confirmed dead, is kept (result kept_downloads) because removing it deletes its progress: a partial download counts as dead once two calls at least 30 minutes apart see it move under 1 MB. When someone has told you to clear a download (the owner, family, or a family-trust agent such as Slugger), pass its queue_ids and go_ahead with their words: it is removed whatever its state. For missing episodes use media_fill_missing instead. Rows of one season pack are removed once; a delete that fails is reported in `failed` and the re-search still runs.",
    inputSchema: { type: "object", properties: {
      kind: { type: "string", enum: ["series", "movie"] },
      service_id: { type: "number", description: "Sonarr series id or Radarr movie id (media_search_now returns it)." },
      queue_ids: { type: "array", items: { type: "number" } },
      research: { type: "boolean", description: "Search again afterwards. Default true." },
      go_ahead: { type: "string", description: "The words of whoever told you to clear these downloads: the owner, family, or a family-trust agent such as Slugger. Requires queue_ids. 'Get them' is not a go-ahead to remove." },
      dry_run: { type: "boolean", description: "true returns the plan (would_remove) and changes nothing. Default false." },
    }, required: ["kind", "service_id"] },
  },
  {
    name: "media_fill_missing",
    _meta: { [TIMEOUT_META_KEY]: 240_000 },
    description: "Gets a series' missing episodes in one call: it re-reads Sonarr, searches the indexers, grabs the best seeded release for each monitored aired episode (matched by episode title and air year as well as Sonarr's numbering), imports finished downloads, and replaces a stalled download it keeps by itself once a seeded alternative exists, over up to 3 passes in 3 minutes. It leaves what is already in flight alone. Returns on_shelf, in_flight, not_found, actions, indexer_evidence, summary and next_step; goal_met is true when nothing is left to get, and blocklisted_matches lists episodes whose only release is blocklisted.",
    inputSchema: { type: "object", properties: {
      series: { type: "string", description: "Series title as the owner said it." },
      service_id: { type: "number", description: "Sonarr series id, when known." },
      season_number: { type: "number", description: "Limit to one season. Omit for the whole series (specials excluded)." },
      retry_blocklisted: { type: "string", description: "The asker's words asking for the episodes whose only matching release is on the blocklist (reported in blocklisted_matches). Takes those releases off the blocklist and grabs them." },
    } },
  },
  {
    name: "media_episodes",
    annotations: { readOnlyHint: true },
    description: "List a Sonarr series' episodes (optionally one season): episode_id, SxxEyy code, scene_code (the numbering release names use, when Sonarr has a mapping), title, air date, has_file. Use it to see what the TVDB numbering calls each episode before searching for releases by hand. Episode state comes from this tool this turn, not from an earlier reply.",
    inputSchema: { type: "object", properties: {
      service_id: { type: "number", description: "Sonarr series id." },
      season_number: { type: "number" },
    }, required: ["service_id"] },
  },
  {
    name: "media_monitor",
    annotations: { readOnlyHint: false },
    description: "Turn Sonarr monitoring on or off for whole seasons (season_numbers) or single episodes (episode_ids, from media_episodes). Monitored is what Sonarr searches for on its own. search: true also searches what was just monitored.",
    inputSchema: { type: "object", properties: {
      service_id: { type: "number", description: "Sonarr series id." },
      season_numbers: { type: "array", items: { type: "number" } },
      episode_ids: { type: "array", items: { type: "number" } },
      monitored: { type: "boolean" },
      search: { type: "boolean" },
    }, required: ["service_id", "monitored"] },
  },
  {
    name: "media_watch_history",
    annotations: { readOnlyHint: true },
    description: "What a Jellyfin user has watched or is partway through: episodes and movies with completion percent, play count and last played, newest first. Filter by title (a series or movie) and state (all, played, in_progress).",
    inputSchema: { type: "object", properties: {
      user: { type: "string", description: "Jellyfin user name or id." },
      title: { type: "string" },
      state: { type: "string", enum: WATCH_STATES },
      limit: { type: "number" },
    }, required: [] },
  },
  {
    name: "media_indexer_search",
    annotations: { readOnlyHint: true },
    _meta: { [TIMEOUT_META_KEY]: 200_000 },
    description: "Free-text search across every indexer (Prowlarr), sorted by seeders. Discovery only, it grabs nothing. Use it when Sonarr/Radarr's own search finds nothing: try the scene code from media_episodes, 'Season N', the year, or an episode title, to learn whether any release exists and how it is named. Zero seeders means it cannot download right now.",
    inputSchema: { type: "object", properties: {
      query: { type: "string" },
      limit: { type: "number", description: "1-50, default 25." },
    }, required: ["query"] },
  },
  {
    name: "media_release_search",
    annotations: { readOnlyHint: true },
    _meta: { [TIMEOUT_META_KEY]: 240_000 },
    description: "Interactive release search for a series or movie already in the library: what the indexers offer and how Sonarr/Radarr parsed each release (full_season, parsed_season, parsed_episodes, mapped_episodes), whether it is rejected and why, and whether it is blocklisted. Series: give season_number or episode_ids. Can take a minute or more. `query` filters returned titles. Use it when the automatic search found nothing: compare each release title with its parse, the scene_code from media_episodes and the blocklist, then grab with media_release_grab.",
    inputSchema: { type: "object", properties: {
      kind: { type: "string", enum: ["series", "movie"] },
      service_id: { type: "number", description: "Sonarr series id or Radarr movie id." },
      season_number: { type: "number" },
      episode_ids: { type: "array", items: { type: "number" } },
      query: { type: "string", description: "Case-insensitive text the release title must contain." },
      limit: { type: "number", description: "1-100, default 40." },
    }, required: ["kind", "service_id"] },
  },
  {
    name: "media_release_grab",
    description: "Grab one release from the last media_release_search by guid and indexer_id. For a release Sonarr mis-parsed (streaming numbering vs TVDB), pass series_id plus episode_ids to override the mapping; episode_ids must belong to the series. Without episode_ids, a season pack that Sonarr parsed as a different season than season_number returns 'season_pack_mismatch'. A release with zero seeders may still be grabbed; say plainly that it will not download until it has seeders. Returns the exact request sent and Sonarr's answer.",
    inputSchema: { type: "object", properties: {
      kind: { type: "string", enum: ["series", "movie"] },
      guid: { type: "string" },
      indexer_id: { type: "number" },
      series_id: { type: "number", description: "Required with episode_ids." },
      episode_ids: { type: "array", items: { type: "number" }, description: "Episodes this release really holds." },
      season_number: { type: "number", description: "Target season, checked against a season pack's parsed season when episode_ids is omitted." },
      download_client_id: { type: "number" },
    }, required: ["kind", "guid", "indexer_id"] },
  },
  {
    name: "media_blocklist",
    description: "The blocklist of a series or movie in Sonarr/Radarr: releases it will not grab again. action list (default) lists it, and remove_ids takes entries off so the release can be grabbed again (each id must belong to the item). action reject_file is for a copy already on the shelf that is fake or bad (a film that plays 26 minutes, a cam, the wrong language): it blocklists the release the file came from, deletes the file, keeps the movie or episodes monitored so a good copy is still wanted, and starts no new search unless research is true. Series: name the episodes in episode_ids. Without owner_words it changes nothing and shows the files, sizes, runtimes and releases it would remove; with the owner's words it acts and reads back file_gone, release_blocklisted, still_monitored and nothing_regrabbed.",
    inputSchema: { type: "object", properties: {
      kind: { type: "string", enum: ["series", "movie"] },
      service_id: { type: "number", description: "Radarr movie id or Sonarr series id (media_search returns it)." },
      action: { type: "string", enum: ["list", "reject_file"], description: "Default list." },
      remove_ids: { type: "array", items: { type: "number" }, description: "list: blocklist ids to take off." },
      episode_ids: { type: "array", items: { type: "number" }, description: "reject_file, series only: the episodes whose file is bad (from media_episodes)." },
      research: { type: "boolean", description: "reject_file: search for another release straight away. Default false: it stays wanted and is grabbed when a good release appears." },
      owner_words: { type: "string", description: "reject_file: the owner's own words asking to remove this copy. Without it nothing is deleted." },
      caller: { type: "string", description: "Filled in by the runtime for the audit line; leave it out." },
    }, required: ["kind", "service_id"] },
  },
  {
    name: "media_quality_profile",
    description: "Read and change the Radarr/Sonarr quality profiles that decide whether a better release may replace a file ('Quality Profile does not allow upgrades'). It works through the apps' API, with no settings screen for the owner to click through. action read (default) lists the profiles for the kind with their cutoff, upgrade flag and ordered qualities, or one profile with profile_id; add service_id to also see which profile a movie or series is on. action set_upgrade changes upgrade_allowed and/or the cutoff (a quality id from the profile, or cutoff_name) of profile_id. action assign puts the movie or series service_id on profile_id. Both writes are a dry run that shows before and after and changes nothing until dry_run is false; a change to a shared profile affects every title on it, so prefer assign to move one title when the owner asked about one title. When the owner's words ask for the change, apply it, then report the before and after in one line. Applying takes owner_words, the owner's words asking for the change. After an applied change, call media_search_now so the upgrade is searched for.",
    inputSchema: { type: "object", properties: {
      kind: { type: "string", enum: ["movie", "series"], description: "movie = Radarr, series = Sonarr." },
      action: { type: "string", enum: ["read", "set_upgrade", "assign"], description: "Default read." },
      profile_id: { type: "number", description: "Quality profile id (from action read)." },
      service_id: { type: "number", description: "Radarr movie id or Sonarr series id (media_search returns it)." },
      upgrade_allowed: { type: "boolean", description: "set_upgrade: whether a better release may replace the file." },
      cutoff: { type: "number", description: "set_upgrade: quality id from the profile at which upgrades stop." },
      cutoff_name: { type: "string", description: "set_upgrade: the same, by quality name (for example Bluray-1080p)." },
      dry_run: { type: "boolean", description: "Writes only. Default true: report before and after without changing anything. Pass false to apply." },
      owner_words: { type: "string", description: "Required to apply (dry_run false): the owner's exact words asking for this change. Quoted as the owner wrote them." },
      caller: { type: "string", description: "Filled in by the runtime for the audit line; leave it out." },
    }, required: ["kind"] },
  },
  {
    name: "media_release_profile",
    description: "Read and set the Radarr/Sonarr release profiles: the apps' own standing rules for which releases to take. A release whose title holds an ignored term isn't grabbed; one missing a required term is skipped. Use it for household rules such as turning down fake releases that are programs (ignored: a regex like /\\.(exe|scr|bat|msi)$/i, end-anchored so titles like Scream or Batman stay fine). action read (default) lists them. action set creates or changes the profile called name; ignored and required replace that list when given. A set is a dry run showing before and after until dry_run is false; applying takes owner_words, the owner's words asking for it. The fake-release rule in media_queue runs regardless; this keeps such releases from being grabbed at all.",
    inputSchema: { type: "object", properties: {
      kind: { type: "string", enum: ["movie", "series"], description: "movie = Radarr, series = Sonarr." },
      action: { type: "string", enum: ["read", "set"], description: "Default read." },
      name: { type: "string", description: "set: the release profile's name; an existing one is changed, otherwise it is created." },
      ignored: { type: "array", items: { type: "string" }, description: "set: terms or /regex/ that a release title must not contain." },
      required: { type: "array", items: { type: "string" }, description: "set: terms or /regex/ that a release title must contain." },
      enabled: { type: "boolean", description: "set: whether the profile is in force. Default: unchanged, or true for a new one." },
      dry_run: { type: "boolean", description: "Default true: report before and after without changing anything. Pass false to apply." },
      owner_words: { type: "string", description: "Required to apply: the owner's exact words asking for this change." },
      caller: { type: "string", description: "Filled in by the runtime for the audit line; leave it out." },
    }, required: ["kind"] },
  },
  {
    name: "media_manual_import",
    description: "Map downloaded files to episodes by hand when their names carry the wrong numbering (Sonarr only). mode 'preview' lists the files of a download with the parsed and mapped episodes and rejections. mode 'import' takes files [{path, episode_ids}]: paths must come from that download's preview and episode_ids must belong to the series; quality and languages come from the preview. Match files to episodes by title using media_episodes.",
    inputSchema: { type: "object", properties: {
      mode: { type: "string", enum: ["preview", "import"], description: "Default preview." },
      service_id: { type: "number", description: "Sonarr series id." },
      download_id: { type: "string", description: "Download client id of the completed download (queue row downloadId)." },
      files: { type: "array", items: { type: "object", properties: { path: { type: "string" }, episode_ids: { type: "array", items: { type: "number" } } }, required: ["path", "episode_ids"] } },
      caller_rung: { type: "string", enum: ["family", "friend"], description: "Filled in by the runtime from who is asking; leave it out. An import that replaces a file is for family." },
    }, required: ["service_id", "download_id"] },
  },
]

// Every schema is closed: an argument the tool does not define (an invented dry_run,
// a misspelled id) is refused with its name, never silently ignored.
function closeSchema(schema) {
  if (!schema || typeof schema !== "object" || schema.type !== "object") return schema
  const properties = Object.fromEntries(Object.entries(schema.properties ?? {}).map(([k, v]) => [k, v?.type === "array" && v.items ? { ...v, items: closeSchema(v.items) } : closeSchema(v)]))
  return { ...schema, properties, additionalProperties: false }
}

export const TOOLS = TOOL_LIST.map((t) => ({ ...t, inputSchema: closeSchema(t.inputSchema) }))

// The same check inside the server, for any caller that does not validate against the schema.
export function unknownArguments(toolName, args) {
  const tool = TOOLS.find((t) => t.name === toolName)
  const allowed = Object.keys(tool?.inputSchema?.properties ?? {})
  const unknown = Object.keys(args ?? {}).filter((k) => !allowed.includes(k))
  return unknown.length ? { error: "unknown_parameter", unknown, allowed,
    message: `${toolName} does not take ${unknown.map((k) => `'${k}'`).join(", ")}. It accepts only: ${allowed.join(", ") || "no parameters"}. Call it again without the unknown parameter.` } : null
}

const HANDLERS = {
  media_search: mediaSearch,
  media_request: mediaRequest,
  media_request_status: mediaRequestStatus,
  media_diagnose_and_fix: mediaDiagnoseAndFix,
  media_chain_health: mediaChainHealth,
  media_play_or_resolve: mediaPlayOrResolve,
  media_search_now: mediaSearchNow,
  media_queue: mediaQueue,
  media_blocklist_stalled: mediaBlocklistStalled,
  media_episodes: mediaEpisodes,
  media_monitor: mediaMonitor,
  media_watch_history: mediaWatchHistory,
  media_fill_missing: mediaFillMissing,
  media_indexer_search: mediaIndexerSearch,
  media_release_search: mediaReleaseSearch,
  media_release_grab: mediaReleaseGrab,
  media_blocklist: mediaBlocklist,
  media_manual_import: mediaManualImport,
  media_quality_profile: mediaQualityProfile,
  media_release_profile: mediaReleaseProfile,
}

// ------------------------------------------------------------ jsonrpc stdio

function send(msg) { process.stdout.write(JSON.stringify(msg) + "\n") }

async function handle(msg) {
  const { id, method, params } = msg
  if (method === "initialize") {
    return send({ jsonrpc: "2.0", id, result: {
      protocolVersion: "2024-11-05",
      capabilities: { tools: {} },
      serverInfo: { name: "sanctuary-media", version: "1.0.0" },
    } })
  }
  if (method === "initialized" || method === "notifications/initialized") return
  if (method === "tools/list") return send({ jsonrpc: "2.0", id, result: { tools: TOOLS } })
  if (method === "tools/call") {
    const fn = HANDLERS[params?.name]
    if (!fn) return send({ jsonrpc: "2.0", id, result: { isError: true, content: [{ type: "text", text: `Unknown tool: ${params?.name}` }] } })
    if (credError) {
      const payload = { error: "credentials_unavailable", message: credError, human_action_required: true,
                        human_action_reason: credError }
      return send({ jsonrpc: "2.0", id, result: { isError: true, content: [{ type: "text", text: JSON.stringify(payload, null, 1) }] } })
    }
    const unknown = unknownArguments(params.name, params.arguments)
    if (unknown) return send({ jsonrpc: "2.0", id, result: { isError: true, content: [{ type: "text", text: JSON.stringify(unknown, null, 1) }] } })
    try {
      const out = await fn(params.arguments ?? {})
      return send({ jsonrpc: "2.0", id, result: { content: [{ type: "text", text: JSON.stringify(out, null, 1) }] } })
    } catch (e) {
      const payload = { error: e.code ?? "tool_failed", message: e.message,
                        human_action_required: true,
                        human_action_reason: `The media tool could not complete: ${e.message}. Report this failure rather than guessing the answer.` }
      return send({ jsonrpc: "2.0", id, result: { isError: true, content: [{ type: "text", text: JSON.stringify(payload, null, 1) }] } })
    }
  }
  if (id !== undefined) send({ jsonrpc: "2.0", id, error: { code: -32601, message: `Method not found: ${method}` } })
}

let buf = ""
let inFlight = 0
let stdinClosed = false

// Exit only when stdin is closed AND nothing is still running. Exiting on 'end'
// alone drops in-flight tool calls, which silently truncates a slow answer.
function exitWhenIdle() {
  if (stdinClosed && inFlight === 0) process.exit(0)
}

// Only run the stdio server when invoked directly (node media-mcp.mjs, exactly
// how agent.json launches it). Guarding this lets the test suite import the
// module for computeDownloadState/diagnose without attaching to stdin or exiting
// the test process. The launch is a plain node <abs-path>, so argv[1] is the
// file's own path and this comparison holds.
if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  process.stdin.setEncoding("utf8")
  process.stdin.on("data", (chunk) => {
    buf += chunk
    let nl
    while ((nl = buf.indexOf("\n")) >= 0) {
      const line = buf.slice(0, nl).trim()
      buf = buf.slice(nl + 1)
      if (!line) continue
      let msg
      try { msg = JSON.parse(line) } catch { continue }
      inFlight += 1
      handle(msg)
        .catch((e) => {
          if (msg.id !== undefined) send({ jsonrpc: "2.0", id: msg.id, error: { code: -32603, message: e.message } })
        })
        .finally(() => { inFlight -= 1; exitWhenIdle() })
    }
  })
  process.stdin.on("end", () => { stdinClosed = true; exitWhenIdle() })
}
