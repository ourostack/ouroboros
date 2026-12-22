import { mkdtempSync, readFileSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

// A small Radarr and Sonarr that keep state, so each test reads back what the tool did rather than which URLs it hit.
const OWNER = "do em all :) confirm once it's deleted"
const json = (body: unknown) => ({ ok: true, status: 200, json: async () => body, text: async () => (body === undefined ? "" : JSON.stringify(body)) })
const fail = (status: number) => ({ ok: false, status, json: async () => ({}), text: async () => "boom" })

function radarrState() {
  return {
    config: { id: 1, autoRedownloadFailed: true, autoRedownloadFailedFromInteractiveSearch: true, enableCompletedDownloadHandling: true },
    movie: { id: 313, title: "Avengers: Doomsday", monitored: true, hasFile: true as boolean, movieFile: { id: 1105, path: "/media/Avengers - Doomsday (2026)/Avengers.Doomsday.2026.1080p.WEB.h264-GRACE.mkv",
      size: 1512130267, sceneName: "Avengers.Doomsday.2026.1080p.WEB.h264-GRACE", mediaInfo: { runTime: "0:26:12" } } as any },
    history: [
      { id: 2893, eventType: "downloadFolderImported", date: "2026-12-17T12:06:03Z", movieId: 313, sourceTitle: "Avengers.Doomsday.2026.1080p.WEB.h264-GRACE", downloadId: "HASH1",
        data: { fileId: "1105", importedPath: "/media/Avengers - Doomsday (2026)/Avengers.Doomsday.2026.1080p.WEB.h264-GRACE.mkv" } },
      { id: 2892, eventType: "grabbed", date: "2026-12-17T12:01:15Z", movieId: 313, sourceTitle: "Avengers Doomsday 2026 1080p WEB h264 GRACE", downloadId: "HASH1", data: { indexer: "TorrentDownload (Prowlarr)" } },
      { id: 2000, eventType: "grabbed", date: "2026-11-01T00:00:00Z", movieId: 313, sourceTitle: "Some Other Release", downloadId: "OLD", data: {} },
    ] as any[],
    blocklist: [] as any[],
    queue: [] as any[],
    // What the app would do when a grab is marked failed with "redownload failed" on: search and grab again.
    redownloads: 0,
  }
}

function sonarrState() {
  return {
    config: { id: 1, autoRedownloadFailed: false },
    series: { id: 191, title: "Chef's Table", monitored: true },
    episodes: [
      { id: 14472, seriesId: 191, seasonNumber: 2, episodeNumber: 1, hasFile: true, episodeFileId: 77, monitored: false },
      { id: 14473, seriesId: 191, seasonNumber: 2, episodeNumber: 2, hasFile: true, episodeFileId: 77, monitored: true },
      { id: 14474, seriesId: 191, seasonNumber: 2, episodeNumber: 3, hasFile: false, episodeFileId: 0, monitored: true },
    ] as any[],
    files: { 77: { id: 77, path: "/tv/Chef/S02/Chef.S02.pack.mkv", size: 900, sceneName: "Chefs.Table.S02.1080p-FAKE", mediaInfo: { runTime: "12:30" } } } as Record<number, any>,
    history: [
      { id: 50, eventType: "grabbed", date: "2026-12-01T00:00:00Z", seriesId: 191, episodeId: 14472, sourceTitle: "Chefs.Table.S02.1080p-FAKE", downloadId: "PACK", data: { indexer: "x" } },
      { id: 51, eventType: "grabbed", date: "2026-12-01T00:00:00Z", seriesId: 191, episodeId: 14473, sourceTitle: "Chefs.Table.S02.1080p-FAKE", downloadId: "PACK", data: { indexer: "x" } },
      { id: 52, eventType: "downloadFolderImported", date: "2026-12-01T01:00:00Z", seriesId: 191, episodeId: 14472, downloadId: "PACK", data: { importedPath: "/tv/Chef/S02/Chef.S02.pack.mkv" } },
    ] as any[],
    blocklist: [] as any[],
    queue: [] as any[],
  }
}

describe("media MCP: media_blocklist reject_file", () => {
  let mod: any
  let auditPath: string
  let calls: Array<{ method: string; url: string; body?: any }>
  let radarr: ReturnType<typeof radarrState>
  let sonarr: ReturnType<typeof sonarrState>
  let failOn: ((method: string, path: string) => boolean) | null

  beforeEach(async () => {
    calls = []
    failOn = null
    radarr = radarrState()
    sonarr = sonarrState()
    const dir = mkdtempSync(join(tmpdir(), "media-reject-"))
    const credPath = join(dir, "c.json")
    writeFileSync(credPath, JSON.stringify({ jellyseerr: { url: "http://seerr", apiKey: "k" }, sonarr: { url: "http://sonarr", apiKey: "k" }, radarr: { url: "http://radarr", apiKey: "k" }, prowlarr: { url: "http://prowlarr", apiKey: "k" } }))
    process.env.SANCTUARY_MEDIA_CREDENTIALS = credPath
    auditPath = join(dir, "audit.ndjson")
    process.env.SANCTUARY_MEDIA_AUDIT = auditPath
    vi.stubGlobal("fetch", async (url: string, init: any = {}) => {
      const method = init.method ?? "GET"
      const body = init.body ? JSON.parse(init.body) : undefined
      calls.push({ method, url, body })
      const u = new URL(url)
      const path = u.pathname.replace(/^\/api\/v3/u, "")
      if (failOn?.(method, path)) return fail(500)
      if (u.host === "radarr") {
        const r = radarr
        if (path === "/movie/313" && method === "GET") return json(r.movie)
        if (path === "/tag") return json([{ id: 11, label: "runtime-ok" }])
        if (path === "/movie/404" && method === "GET") return fail(404)
        if (path === "/movie/313" && method === "PUT") { r.movie = body; return json(body) }
        if (path === "/history/movie") return json(r.history)
        if (path === "/config/downloadclient" && method === "GET") return json(r.config)
        if (path === "/config/downloadclient/1" && method === "PUT") { r.config = body; return json(body) }
        const failed = /^\/history\/failed\/(\d+)$/u.exec(path)
        if (failed && method === "POST") {
          const grab = r.history.find((h) => h.id === Number(failed[1]))
          r.blocklist.push({ id: 900 + r.blocklist.length, movieId: 313, sourceTitle: grab.sourceTitle, date: "2026-12-18" })
          if (r.config.autoRedownloadFailed) { r.redownloads += 1; r.queue.push({ id: 1, movieId: 313, title: "Another.Fake", status: "downloading" }) }
          return json({})
        }
        if (path === "/moviefile/1105" && method === "DELETE") { r.movie = { ...r.movie, hasFile: false, movieFile: undefined }; return json(undefined) }
        if (path === "/blocklist") return json({ records: r.blocklist, totalRecords: r.blocklist.length })
        if (path === "/queue") return json({ records: r.queue })
        if (path === "/command" && method === "POST") return json({ id: 31, name: body.name })
      }
      if (u.host === "sonarr") {
        const s = sonarr
        if (path === "/series/191") return json(s.series)
        if (path === "/episode") return json(s.episodes)
        const file = /^\/episodefile\/(\d+)$/u.exec(path)
        if (file && method === "GET") return json(s.files[Number(file[1])])
        if (file && method === "DELETE") { for (const e of s.episodes) if (e.episodeFileId === Number(file[1])) { e.hasFile = false; e.episodeFileId = 0 } return json(undefined) }
        if (path === "/history/series") return json(s.history)
        if (path === "/config/downloadclient") return json(s.config)
        const failed = /^\/history\/failed\/(\d+)$/u.exec(path)
        if (failed && method === "POST") {
          const grab = s.history.find((h) => h.id === Number(failed[1]))
          s.blocklist.push({ id: 700, seriesId: 191, episodeIds: [14472, 14473], sourceTitle: grab.sourceTitle })
          return json({})
        }
        if (path === "/episode/monitor" && method === "PUT") { for (const e of s.episodes) if (body.episodeIds.includes(e.id)) e.monitored = body.monitored; return json([]) }
        if (path === "/blocklist") return json({ records: s.blocklist, totalRecords: s.blocklist.length })
        if (path === "/queue") return json({ records: s.queue })
        if (path === "/command" && method === "POST") return json({ id: 32, name: body.name })
      }
      throw new Error(`unexpected ${method} ${url}`)
    })
    vi.resetModules()
    mod = await import("../../../deploy/unraid/sanctuary.ouro/mcp/media-mcp.mjs")
  })
  afterEach(() => { vi.unstubAllGlobals(); delete process.env.SANCTUARY_MEDIA_CREDENTIALS; delete process.env.SANCTUARY_MEDIA_AUDIT })
  const writes = () => calls.filter((c) => c.method !== "GET")

  it("without the owner's words shows what it would remove and changes nothing", async () => {
    const out = await mod.mediaBlocklist({ kind: "movie", service_id: 313, action: "reject_file" })
    expect(out).toMatchObject({ result: "owner_words_required", title: "Avengers: Doomsday", research: false, files: [{
      file_id: 1105, size_bytes: 1512130267, runtime_minutes: 26, release: "Avengers.Doomsday.2026.1080p.WEB.h264-GRACE",
      grab: { history_id: 2892, release: "Avengers Doomsday 2026 1080p WEB h264 GRACE", indexer: "TorrentDownload (Prowlarr)", download_id: "HASH1" },
    }] })
    expect(writes()).toEqual([])
  })

  const reject = (args = {}) => mod.mediaBlocklist({ kind: "movie", service_id: 313, action: "reject_file", ...args })
  const grabbedBy = (releaseSource: string) => { radarr.history[1].data.releaseSource = releaseSource }

  it("removes a file far shorter than the film without the owner's words, on the measurement alone", async () => {
    Object.assign(radarr.movie, { runtime: 160 })
    const out = await reject({ caller_rung: "family" })
    expect(out).toMatchObject({ result: "rejected", files: [{ evidence: "plays 26 of 160 minutes" }], checks: { file_gone: true, release_blocklisted: true, still_monitored: true } })
    expect(out).not.toHaveProperty("owner_words_note")
    const audit = JSON.parse(readFileSync(auditPath, "utf8").trim())
    expect(audit).toMatchObject({ action: "reject_file", files: [{ evidence: "plays 26 of 160 minutes" }] })
    expect(audit).not.toHaveProperty("owner_words")
  })

  it("removes a full-length file downloaded before the digital release, and starts no search", async () => {
    Object.assign(radarr.movie, { runtime: 26, isAvailable: false })
    grabbedBy("UserInvokedSearch")
    const out = await reject({ research: true })
    expect(out).toMatchObject({ result: "rejected", files: [{ evidence: "downloaded before its digital release" }], checks: { file_gone: true } })
    expect(calls.some((c) => c.url.endsWith("/command"))).toBe(false)
  })

  it.each([
    ["a file at 70% of the runtime", { runtime: 37 }, "Rss", {}],
    ["an early release someone picked by hand", { runtime: 26, isAvailable: false }, "InteractiveSearch", {}],
    ["a film tagged runtime-ok", { runtime: 160, isAvailable: false, tags: [11] }, "Rss", {}],
    ["a guest asking", { runtime: 160 }, "Rss", { caller_rung: "friend" }],
  ])("still needs the owner's words for %s", async (_what, movie, source, args) => {
    Object.assign(radarr.movie, movie)
    grabbedBy(source)
    expect(await reject(args)).toMatchObject({ result: "owner_words_required" })
    expect(writes()).toEqual([])
  })

  it("never counts a file no download brought in as measured", async () => {
    Object.assign(radarr.movie, { runtime: 160, isAvailable: false })
    radarr.history = []
    expect(await reject()).toMatchObject({ result: "owner_words_required" })
  })

  it("measures an episode file against every episode in it", async () => {
    const ask = () => mod.mediaBlocklist({ kind: "series", service_id: 191, action: "reject_file", episode_ids: [14472] })
    // 12 minutes is over 30% of one 30-minute episode, but the file holds two; the second takes the series' own runtime.
    sonarr.episodes[0].runtime = 30
    expect(await ask()).toMatchObject({ result: "owner_words_required" })
    Object.assign(sonarr.series, { runtime: 30 })
    expect(await ask()).toMatchObject({ result: "rejected", files: [{ evidence: "plays 12 of 60 minutes" }] })
  })

  it("blocklists the release, deletes the file, keeps the movie wanted and lets nothing be grabbed again", async () => {
    const out = await mod.mediaBlocklist({ kind: "movie", service_id: 313, action: "reject_file", owner_words: OWNER, caller: "ari-id (Ari)" })
    expect(out).toMatchObject({ result: "rejected", checks: { file_gone: true, release_blocklisted: true, still_monitored: true, nothing_regrabbed: true, redownload_setting_restored: true },
      after: { file_on_shelf: false, monitored: true }, blocklist_entries: [{ title: "Avengers Doomsday 2026 1080p WEB h264 GRACE" }], queue: [],
      redownload_setting: { auto_redownload_failed: true, paused: true, restored: true } })
    expect(out.steps.every((s: any) => s.ok)).toBe(true)
    // The app's own re-search was off for the one call, and is back on.
    expect(radarr.redownloads).toBe(0)
    expect(radarr.config.autoRedownloadFailed).toBe(true)
    expect(writes().map((c) => `${c.method} ${new URL(c.url).pathname}`)).toEqual([
      "PUT /api/v3/config/downloadclient/1", "POST /api/v3/history/failed/2892", "PUT /api/v3/config/downloadclient/1", "DELETE /api/v3/moviefile/1105",
    ])
    expect(JSON.parse(readFileSync(auditPath, "utf8").trim())).toMatchObject({ tool: "media_blocklist", action: "reject_file", owner_words: OWNER, caller: "ari-id (Ari)", service_id: 313 })
  })

  it("turns monitoring back on when deleting the file unmonitored the movie, and searches when asked", async () => {
    radarr.movie.monitored = false
    radarr.config.autoRedownloadFailed = false
    const out = await mod.mediaBlocklist({ kind: "movie", service_id: 313, action: "reject_file", owner_words: OWNER, research: true })
    expect(out).toMatchObject({ result: "rejected", checks: { still_monitored: true, nothing_regrabbed: null }, redownload_setting: { auto_redownload_failed: false, paused: false } })
    expect(out.steps).toContainEqual({ step: "keep monitored", ok: true, detail: "monitoring turned back on" })
    expect(out.steps).toContainEqual({ step: "search again", ok: true, detail: "command 31" })
    expect(calls.find((c) => c.url.endsWith("/command"))!.body).toEqual({ name: "MoviesSearch", movieIds: [313] })
    expect(out.next_step).toMatch(/new search was started/u)
  })

  it("does not search again for a film that is not out on digital yet", async () => {
    radarr.movie = { ...radarr.movie, isAvailable: false } as any
    const out = await mod.mediaBlocklist({ kind: "movie", service_id: 313, action: "reject_file", owner_words: OWNER, research: true })
    expect(out.result).toBe("rejected")
    expect(out.steps).toContainEqual({ step: "search again", ok: true, detail: expect.stringMatching(/^not searched: .*not out on digital yet/u) })
    expect(out.next_step).toMatch(/not out on digital yet/u)
    expect(calls.some((c) => c.url.endsWith("/command"))).toBe(false)
  })

  it("deletes a file no grab produced, and says there was no release to blocklist", async () => {
    radarr.history = []
    const out = await mod.mediaBlocklist({ kind: "movie", service_id: 313, action: "reject_file", owner_words: OWNER })
    expect(out).toMatchObject({ result: "rejected", checks: { file_gone: true, release_blocklisted: null }, no_grab_found: expect.stringMatching(/no release to blocklist/u) })
    expect(out.redownload_setting).toBeUndefined()
    expect(calls.some((c) => c.url.includes("/history/failed"))).toBe(false)
  })

  it("finds the grab by scene name when the import event is missing", async () => {
    radarr.history = radarr.history.filter((h) => h.eventType === "grabbed")
    const out = await mod.mediaBlocklist({ kind: "movie", service_id: 313, action: "reject_file" })
    expect(out.files[0].grab).toMatchObject({ history_id: 2892 })
  })

  it("reports a step that failed as partly_rejected, and still restores the setting", async () => {
    failOn = (method, path) => method === "DELETE" && path === "/moviefile/1105"
    const out = await mod.mediaBlocklist({ kind: "movie", service_id: 313, action: "reject_file", owner_words: OWNER })
    expect(out).toMatchObject({ result: "partly_rejected", checks: { file_gone: false, release_blocklisted: true } })
    expect(out.steps).toContainEqual(expect.objectContaining({ step: "delete file 1105", ok: false, error: expect.stringMatching(/500/u) }))
    expect(radarr.config.autoRedownloadFailed).toBe(true)
  })

  it("says when the setting could not be put back", async () => {
    let puts = 0
    failOn = (method, path) => method === "PUT" && path === "/config/downloadclient/1" && ++puts === 2
    const out = await mod.mediaBlocklist({ kind: "movie", service_id: 313, action: "reject_file", owner_words: OWNER })
    expect(out).toMatchObject({ result: "partly_rejected", checks: { redownload_setting_restored: false }, redownload_setting: { restored: false, restore_error: expect.stringMatching(/500/u) } })
  })

  it("deletes nothing when the re-search could not be paused, so the fake cannot come straight back", async () => {
    failOn = (method, path) => method === "PUT" && path === "/config/downloadclient/1"
    const out = await mod.mediaBlocklist({ kind: "movie", service_id: 313, action: "reject_file", owner_words: OWNER })
    expect(out).toMatchObject({ result: "not_rejected", message: expect.stringMatching(/no file was deleted/u) })
    expect(out.steps[0]).toMatchObject({ step: "pause automatic re-search", ok: false })
    expect(calls.some((c) => c.url.includes("/history/failed") || c.method === "DELETE")).toBe(false)
    expect(radarr.movie.hasFile).toBe(true)
    expect(JSON.parse(readFileSync(auditPath, "utf8").trim())).toMatchObject({ result: "not_rejected", owner_words: OWNER })
  })

  it("deletes nothing when the release could not be marked failed, and puts the setting back", async () => {
    failOn = (method, path) => method === "POST" && path === "/history/failed/2892"
    const out = await mod.mediaBlocklist({ kind: "movie", service_id: 313, action: "reject_file", owner_words: OWNER })
    expect(out).toMatchObject({ result: "not_rejected", redownload_setting: { paused: true, restored: true } })
    expect(calls.some((c) => c.method === "DELETE")).toBe(false)
    expect(radarr.movie.hasFile).toBe(true)
  })

  it("reports a failed read-back without throwing, after writing the audit line", async () => {
    failOn = (method, path) => method === "GET" && path === "/blocklist"
    const out = await mod.mediaBlocklist({ kind: "movie", service_id: 313, action: "reject_file", owner_words: OWNER })
    expect(out).toMatchObject({ result: "partly_rejected", read_back_error: expect.stringMatching(/500/u) })
    expect(radarr.movie.hasFile).toBe(false)
    expect(JSON.parse(readFileSync(auditPath, "utf8").trim())).toMatchObject({ action: "reject_file", owner_words: OWNER })
  })

  it("matches the import by file id, not by an older copy at the same path", async () => {
    // An earlier, good download was imported to the same path as file 999; the current file 1105 has no import event.
    radarr.history = [
      { id: 10, eventType: "downloadFolderImported", date: "2026-01-01T00:00:00Z", downloadId: "GOOD", data: { fileId: "999", importedPath: radarr.movie.movieFile.path } },
      { id: 9, eventType: "grabbed", date: "2026-01-01T00:00:00Z", sourceTitle: "Good.Release", downloadId: "GOOD", data: {} },
    ]
    const out = await mod.mediaBlocklist({ kind: "movie", service_id: 313, action: "reject_file" })
    expect(out.files[0].grab).toBeNull()
    // An app that records no file id is matched by path.
    radarr.history[0].data = { importedPath: radarr.movie.movieFile.path }
    expect((await mod.mediaBlocklist({ kind: "movie", service_id: 313, action: "reject_file" })).files[0].grab).toMatchObject({ history_id: 9 })
  })

  it("refuses what it cannot act on", async () => {
    expect(await mod.mediaBlocklist({ kind: "movie", service_id: 404, action: "reject_file" })).toEqual({ result: "no_such_item", kind: "movie", service_id: 404 })
    expect(await mod.mediaBlocklist({ kind: "movie", service_id: 313, action: "reject_file", episode_ids: [1] })).toMatchObject({ result: "episode_ids_are_for_series" })
    expect(await mod.mediaBlocklist({ kind: "movie", service_id: 313, action: "purge" })).toMatchObject({ result: "invalid_action" })
    expect(await mod.mediaBlocklist({ kind: "movie", service_id: 313, owner_words: OWNER })).toMatchObject({ result: "argument_for_reject_file", argument: "owner_words" })
    radarr.movie = { ...radarr.movie, hasFile: false, movieFile: undefined }
    expect(await mod.mediaBlocklist({ kind: "movie", service_id: 313, action: "reject_file", owner_words: OWNER })).toMatchObject({ result: "no_file_on_shelf", monitored: true })
    expect(await mod.mediaBlocklist({ kind: "series", service_id: 191, action: "reject_file" })).toMatchObject({ result: "episode_ids_required" })
    expect(await mod.mediaBlocklist({ kind: "series", service_id: 191, action: "reject_file", episode_ids: [99] })).toEqual({ result: "episode_id_not_for_series", foreign_episode_ids: [99] })
    expect(await mod.mediaBlocklist({ kind: "series", service_id: 191, action: "reject_file", episode_ids: [14474] })).toMatchObject({ result: "no_file_on_shelf", episodes: [{ episode_id: 14474, code: "S02E03" }] })
    expect(writes()).toEqual([])
  })

  it("rejects a series' bad season pack once, deletes the file and keeps the episodes monitored", async () => {
    const preview = await mod.mediaBlocklist({ kind: "series", service_id: 191, action: "reject_file", episode_ids: [14472, 14473] })
    expect(preview.files).toEqual([{ file_id: 77, path: "/tv/Chef/S02/Chef.S02.pack.mkv", size_bytes: 900, release: "Chefs.Table.S02.1080p-FAKE", runtime_minutes: 12,
      episodes: [{ episode_id: 14472, code: "S02E01" }, { episode_id: 14473, code: "S02E02" }],
      grab: { history_id: 50, release: "Chefs.Table.S02.1080p-FAKE", indexer: "x", grabbed_at: "2026-12-01T00:00:00Z", download_id: "PACK" } }])
    const out = await mod.mediaBlocklist({ kind: "series", service_id: 191, action: "reject_file", episode_ids: [14472, 14473], owner_words: OWNER })
    expect(out).toMatchObject({ result: "rejected", checks: { file_gone: true, release_blocklisted: true, still_monitored: true, nothing_regrabbed: true },
      after: { file_on_shelf: false, monitored: true, series_monitored: true }, redownload_setting: { paused: false } })
    expect(calls.filter((c) => c.url.includes("/history/failed"))).toHaveLength(1)
    expect(calls.find((c) => c.method === "PUT" && c.url.endsWith("/episode/monitor"))!.body).toEqual({ episodeIds: [14472, 14473], monitored: true })
    expect(out.next_step).not.toMatch(/series itself is not monitored/u)
  })

  it("says so when the series itself is not monitored, and searches the episodes when asked", async () => {
    sonarr.series.monitored = false
    const out = await mod.mediaBlocklist({ kind: "series", service_id: 191, action: "reject_file", episode_ids: [14472], owner_words: OWNER })
    expect(out.next_step).toMatch(/series itself is not monitored/u)
    expect(out.also_from_this_release).toMatchObject({ episode_ids: [14473] })
    expect(out.steps).toContainEqual({ step: "keep monitored", ok: true, detail: "episodes monitored; turned on for 14472, which were off" })
    sonarr.episodes[1].hasFile = true
    sonarr.episodes[1].episodeFileId = 77
    const again = await mod.mediaBlocklist({ kind: "series", service_id: 191, action: "reject_file", episode_ids: [14473], owner_words: OWNER, research: true })
    expect(again.steps).toContainEqual({ step: "search again", ok: true, detail: "command 32" })
    expect(calls.filter((c) => c.url.endsWith("/command")).at(-1)!.body).toEqual({ name: "EpisodeSearch", episodeIds: [14473] })
  })

  it("reads a runtime given as minutes and seconds, and none when the app has none", () => {
    const history = [{ id: 1, eventType: "grabbed", sourceTitle: "A", downloadId: "D" }, { id: 2, eventType: "downloadFolderImported", downloadId: "D", data: { importedPath: "/x.mkv" } }]
    expect(mod.grabForFile(history, { id: 5, path: "/x.mkv" })).toMatchObject({ id: 1 })
    expect(mod.grabForFile(undefined, { id: 5 })).toBeNull()
    expect(mod.grabForFile(history, { id: 6, path: "/y.mkv" })).toBeNull()
  })

  it("lists as before, and the schema offers the action", async () => {
    expect(await mod.mediaBlocklist({ kind: "movie", service_id: 313 })).toEqual({ kind: "movie", service_id: 313, count: 0, entries: [] })
    const tool = mod.TOOLS.find((t: any) => t.name === "media_blocklist")
    expect(tool.inputSchema.properties.action.enum).toEqual(["list", "reject_file"])
    expect(tool.description).toMatch(/reject_file/u)
  })
})
