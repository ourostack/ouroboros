import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

const tempRoots: string[] = []
const mockGetAgentRepoWorkspacesRoot = vi.fn()

vi.mock("../../heart/identity", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../../heart/identity")>()
  return {
    ...actual,
    getAgentRepoWorkspacesRoot: (...args: any[]) => mockGetAgentRepoWorkspacesRoot(...args),
  }
})

const {
  defaultMailImportDiscoveryDirs,
  discoverMailImportFilePath,
  listDiscoveredMboxCandidates,
  listAmbientMailImportOperations,
} = await import("../../heart/mail-import-discovery")

function tempDir(): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-mail-import-discovery-"))
  tempRoots.push(dir)
  return dir
}

afterEach(() => {
  vi.restoreAllMocks()
  for (const dir of tempRoots.splice(0)) {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

beforeEach(() => {
  mockGetAgentRepoWorkspacesRoot.mockReset()
})

describe("mail import discovery", () => {
  it("looks only in the repo's, the home folder's and the agent workspaces' Playwright sandboxes", () => {
    const homeDir = tempDir()
    const repoRoot = path.join(homeDir, "repo")
    const agentWorkspacesRoot = path.join(homeDir, "AgentBundles", "slugger.ouro", "state", "workspaces")
    const workspaceDir = path.join(agentWorkspacesRoot, "workspace-1")
    fs.mkdirSync(path.join(workspaceDir, ".playwright-mcp"), { recursive: true })
    mockGetAgentRepoWorkspacesRoot.mockReturnValue(agentWorkspacesRoot)

    const dirs = defaultMailImportDiscoveryDirs({
      agentName: "slugger",
      repoRoot,
      homeDir,
    })

    expect(dirs).toEqual([
      path.join(repoRoot, ".playwright-mcp"),
      path.join(workspaceDir, ".playwright-mcp"),
      path.join(homeDir, ".playwright-mcp"),
    ])
  })

  it("never opens folders in the home folder such as Downloads, Desktop or a _worktrees pool", () => {
    // Opening a folder like ~/Downloads can block in the kernel on macOS, which froze a sense (#2086).
    const homeDir = tempDir()
    const repoRoot = path.join(homeDir, "repo")
    for (const dir of [
      path.join(homeDir, "Downloads"),
      path.join(homeDir, "Desktop"),
      path.join(homeDir, "Projects", "_worktrees", "slugger-mail-fullmoon-mail", ".playwright-mcp"),
    ]) {
      fs.mkdirSync(dir, { recursive: true })
      fs.writeFileSync(path.join(dir, "HEY-emails-owner-example-test.mbox"), "From MAILER-DAEMON Thu Jan  1 00:00:00 1970\n", "utf-8")
    }
    mockGetAgentRepoWorkspacesRoot.mockReturnValue(path.join(homeDir, "AgentBundles", "slugger.ouro", "state", "workspaces"))
    // Each folder holds an export, so reading any of them would find one.
    expect(() => discoverMailImportFilePath({ agentName: "slugger", repoRoot, homeDir }))
      .toThrow("pass --file <path> for one saved elsewhere")
  })

  it("surfaces ambient import readiness and suppresses it when a live import already exists", () => {
    const homeDir = tempDir()
    const repoRoot = path.join(homeDir, "repo")
    const sandboxDir = path.join(homeDir, ".playwright-mcp")
    const mboxPath = path.join(sandboxDir, "HEY-emails-owner-example-test.mbox")
    fs.mkdirSync(sandboxDir, { recursive: true })
    fs.writeFileSync(mboxPath, "From MAILER-DAEMON Thu Jan  1 00:00:00 1970\n", "utf-8")
    mockGetAgentRepoWorkspacesRoot.mockReturnValue(path.join(homeDir, "AgentBundles", "slugger.ouro", "state", "workspaces"))

    const visible = listAmbientMailImportOperations({
      agentName: "slugger",
      repoRoot,
      homeDir,
      nowMs: Date.now(),
      existingOperations: [],
    })

    expect(visible).toEqual([
      expect.objectContaining({
        kind: "mail.import-discovered",
        title: "mail import ready",
        detail: expect.stringContaining("browser sandbox (.playwright-mcp)"),
        spec: expect.objectContaining({
          candidatePaths: [mboxPath],
          newestCandidateOriginKind: "playwright-sandbox",
          newestCandidateOriginLabel: "browser sandbox (.playwright-mcp)",
          candidateDescriptors: [
            expect.objectContaining({
              path: mboxPath,
              originKind: "playwright-sandbox",
              originLabel: "browser sandbox (.playwright-mcp)",
            }),
          ],
        }),
      }),
    ])

    const suppressed = listAmbientMailImportOperations({
      agentName: "slugger",
      repoRoot,
      homeDir,
      nowMs: Date.now(),
      existingOperations: [{
        schemaVersion: 1,
        id: "op_mail_import_1",
        agentName: "slugger",
        kind: "mail.import-mbox",
        title: "mail import",
        status: "running",
        summary: "importing delegated mail archive",
        createdAt: "2026-04-23T20:08:17.000Z",
        updatedAt: "2026-04-23T20:09:17.000Z",
      }],
    })

    expect(suppressed).toEqual([])
  })

  it("suppresses ambient import readiness once the same archive already succeeded", () => {
    const homeDir = tempDir()
    const repoRoot = path.join(homeDir, "repo")
    const sandboxDir = path.join(homeDir, ".playwright-mcp")
    const mboxPath = path.join(sandboxDir, "HEY-emails-owner-example-test.mbox")
    fs.mkdirSync(sandboxDir, { recursive: true })
    fs.writeFileSync(mboxPath, "From MAILER-DAEMON Thu Jan  1 00:00:00 1970\n", "utf-8")
    const downloadedAt = new Date("2026-04-24T05:40:00.000Z")
    fs.utimesSync(mboxPath, downloadedAt, downloadedAt)
    mockGetAgentRepoWorkspacesRoot.mockReturnValue(path.join(homeDir, "AgentBundles", "slugger.ouro", "state", "workspaces"))

    const visible = listAmbientMailImportOperations({
      agentName: "slugger",
      repoRoot,
      homeDir,
      nowMs: Date.parse("2026-04-24T05:51:10.000Z"),
      existingOperations: [{
        schemaVersion: 1,
        id: "op_mail_import_done",
        agentName: "slugger",
        kind: "mail.import-mbox",
        title: "mail import",
        status: "succeeded",
        summary: "imported delegated mail archive",
        createdAt: "2026-04-24T05:39:00.000Z",
        updatedAt: "2026-04-24T05:51:02.000Z",
        finishedAt: "2026-04-24T05:51:02.000Z",
        spec: {
          filePath: mboxPath,
          fileModifiedAt: downloadedAt.toISOString(),
        },
      }],
    })

    expect(visible).toEqual([])
  })

  it("re-surfaces ambient import readiness when the archive file becomes newer than the last success", () => {
    const homeDir = tempDir()
    const repoRoot = path.join(homeDir, "repo")
    const sandboxDir = path.join(homeDir, ".playwright-mcp")
    const mboxPath = path.join(sandboxDir, "HEY-emails-owner-example-test.mbox")
    fs.mkdirSync(sandboxDir, { recursive: true })
    fs.writeFileSync(mboxPath, "From MAILER-DAEMON Thu Jan  1 00:00:00 1970\n", "utf-8")
    const previousDownloadAt = new Date("2026-04-24T05:40:00.000Z")
    const newerDownloadAt = new Date("2026-04-24T06:00:00.000Z")
    fs.utimesSync(mboxPath, newerDownloadAt, newerDownloadAt)
    mockGetAgentRepoWorkspacesRoot.mockReturnValue(path.join(homeDir, "AgentBundles", "slugger.ouro", "state", "workspaces"))

    const visible = listAmbientMailImportOperations({
      agentName: "slugger",
      repoRoot,
      homeDir,
      nowMs: Date.parse("2026-04-24T06:01:00.000Z"),
      existingOperations: [{
        schemaVersion: 1,
        id: "op_mail_import_done",
        agentName: "slugger",
        kind: "mail.import-mbox",
        title: "mail import",
        status: "succeeded",
        summary: "imported delegated mail archive",
        createdAt: "2026-04-24T05:39:00.000Z",
        updatedAt: "2026-04-24T05:51:02.000Z",
        finishedAt: "2026-04-24T05:51:02.000Z",
        spec: {
          filePath: mboxPath,
          fileModifiedAt: previousDownloadAt.toISOString(),
        },
      }],
    })

    expect(visible).toEqual([
      expect.objectContaining({
        kind: "mail.import-discovered",
        spec: expect.objectContaining({
          candidatePaths: [mboxPath],
        }),
      }),
    ])
  })

  it("still surfaces a candidate when a prior success has no comparable timestamp", () => {
    const homeDir = tempDir()
    const repoRoot = path.join(homeDir, "repo")
    const sandboxDir = path.join(homeDir, ".playwright-mcp")
    const mboxPath = path.join(sandboxDir, "HEY-emails-owner-example-test.mbox")
    fs.mkdirSync(sandboxDir, { recursive: true })
    fs.writeFileSync(mboxPath, "From MAILER-DAEMON Thu Jan  1 00:00:00 1970\n", "utf-8")
    mockGetAgentRepoWorkspacesRoot.mockReturnValue(path.join(homeDir, "AgentBundles", "slugger.ouro", "state", "workspaces"))

    const visible = listAmbientMailImportOperations({
      agentName: "slugger",
      repoRoot,
      homeDir,
      nowMs: Date.parse("2026-04-24T06:01:00.000Z"),
      existingOperations: [{
        schemaVersion: 1,
        id: "op_mail_import_done",
        agentName: "slugger",
        kind: "mail.import-mbox",
        title: "mail import",
        status: "succeeded",
        summary: "imported delegated mail archive",
        createdAt: "2026-04-24T05:39:00.000Z",
        updatedAt: "not-a-date",
        spec: {
          filePath: mboxPath,
          fileModifiedAt: "still-not-a-date",
        },
      }],
    })

    expect(visible).toEqual([
      expect.objectContaining({
        kind: "mail.import-discovered",
        spec: expect.objectContaining({
          candidatePaths: [mboxPath],
        }),
      }),
    ])
  })

  it("does not suppress ambient readiness for failed imports of the same archive", () => {
    const homeDir = tempDir()
    const repoRoot = path.join(homeDir, "repo")
    const sandboxDir = path.join(homeDir, ".playwright-mcp")
    const mboxPath = path.join(sandboxDir, "HEY-emails-owner-example-test.mbox")
    fs.mkdirSync(sandboxDir, { recursive: true })
    fs.writeFileSync(mboxPath, "From MAILER-DAEMON Thu Jan  1 00:00:00 1970\n", "utf-8")
    mockGetAgentRepoWorkspacesRoot.mockReturnValue(path.join(homeDir, "AgentBundles", "slugger.ouro", "state", "workspaces"))

    const visible = listAmbientMailImportOperations({
      agentName: "slugger",
      repoRoot,
      homeDir,
      nowMs: Date.parse("2026-04-24T06:01:00.000Z"),
      existingOperations: [{
        schemaVersion: 1,
        id: "op_mail_import_failed",
        agentName: "slugger",
        kind: "mail.import-mbox",
        title: "mail import",
        status: "failed",
        summary: "delegated mail import failed",
        createdAt: "2026-04-24T05:39:00.000Z",
        updatedAt: "2026-04-24T05:41:00.000Z",
        finishedAt: "2026-04-24T05:41:00.000Z",
        spec: {
          filePath: mboxPath,
          fileModifiedAt: "2026-04-24T05:40:00.000Z",
        },
      }],
    })

    expect(visible).toEqual([
      expect.objectContaining({
        kind: "mail.import-discovered",
        spec: expect.objectContaining({
          candidatePaths: [mboxPath],
        }),
      }),
    ])
  })

  it("ignores non-mail and malformed prior operations, but suppresses when the same archive is already queued", () => {
    const homeDir = tempDir()
    const repoRoot = path.join(homeDir, "repo")
    const sandboxDir = path.join(homeDir, ".playwright-mcp")
    const mboxPath = path.join(sandboxDir, "HEY-emails-owner-example-test.mbox")
    fs.mkdirSync(sandboxDir, { recursive: true })
    fs.writeFileSync(mboxPath, "From MAILER-DAEMON Thu Jan  1 00:00:00 1970\n", "utf-8")
    mockGetAgentRepoWorkspacesRoot.mockReturnValue(path.join(homeDir, "AgentBundles", "slugger.ouro", "state", "workspaces"))

    const visible = listAmbientMailImportOperations({
      agentName: "slugger",
      repoRoot,
      homeDir,
      existingOperations: [
        {
          schemaVersion: 1,
          id: "op_not_mail",
          agentName: "slugger",
          kind: "mail.backfill-indexes",
          title: "mail backfill",
          status: "running",
          summary: "repairing indexes",
          createdAt: "2026-04-24T05:39:00.000Z",
          updatedAt: "2026-04-24T05:40:00.000Z",
          spec: { filePath: mboxPath },
        },
        {
          schemaVersion: 1,
          id: "op_bad_spec",
          agentName: "slugger",
          kind: "mail.import-mbox",
          title: "mail import",
          status: "failed",
          summary: "bad spec",
          createdAt: "2026-04-24T05:39:00.000Z",
          updatedAt: "2026-04-24T05:40:00.000Z",
          spec: { filePath: 123 },
        } as any,
        {
          schemaVersion: 1,
          id: "op_mail_import_queued",
          agentName: "slugger",
          kind: "mail.import-mbox",
          title: "mail import",
          status: "queued",
          summary: "queued delegated mail import",
          createdAt: "2026-04-24T05:39:00.000Z",
          updatedAt: "2026-04-24T05:40:00.000Z",
          spec: { filePath: mboxPath },
        },
      ],
    })

    expect(visible).toEqual([])
  })

  it("ignores non-mail, mismatched-path, and failed same-path operations when deciding archive coverage", () => {
    const homeDir = tempDir()
    const repoRoot = path.join(homeDir, "repo")
    const sandboxDir = path.join(homeDir, ".playwright-mcp")
    const mboxPath = path.join(sandboxDir, "HEY-emails-owner-example-test.mbox")
    const otherPath = path.join(homeDir, "other-export.mbox")
    fs.mkdirSync(sandboxDir, { recursive: true })
    fs.writeFileSync(mboxPath, "From MAILER-DAEMON Thu Jan  1 00:00:00 1970\n", "utf-8")
    mockGetAgentRepoWorkspacesRoot.mockReturnValue(path.join(homeDir, "AgentBundles", "slugger.ouro", "state", "workspaces"))

    const visible = listAmbientMailImportOperations({
      agentName: "slugger",
      repoRoot,
      homeDir,
      existingOperations: [
        {
          schemaVersion: 1,
          id: "op_not_mail",
          agentName: "slugger",
          kind: "mail.backfill-indexes",
          title: "mail backfill",
          status: "failed",
          summary: "repairing indexes",
          createdAt: "2026-04-24T05:39:00.000Z",
          updatedAt: "2026-04-24T05:40:00.000Z",
          spec: { filePath: mboxPath },
        },
        {
          schemaVersion: 1,
          id: "op_other_path",
          agentName: "slugger",
          kind: "mail.import-mbox",
          title: "mail import",
          status: "succeeded",
          summary: "imported other delegated mail archive",
          createdAt: "2026-04-24T05:39:00.000Z",
          updatedAt: "2026-04-24T05:40:00.000Z",
          finishedAt: "2026-04-24T05:40:00.000Z",
          spec: { filePath: otherPath },
        },
        {
          schemaVersion: 1,
          id: "op_failed_same_path",
          agentName: "slugger",
          kind: "mail.import-mbox",
          title: "mail import",
          status: "failed",
          summary: "delegated mail import failed",
          createdAt: "2026-04-24T05:39:00.000Z",
          updatedAt: "2026-04-24T05:40:00.000Z",
          spec: { filePath: mboxPath },
        },
      ],
    })

    expect(visible).toEqual([
      expect.objectContaining({
        kind: "mail.import-discovered",
        spec: expect.objectContaining({
          candidatePaths: [mboxPath],
          newestCandidatePath: mboxPath,
        }),
      }),
    ])
  })

  it("falls back from invalid finishedAt to updatedAt when fileModifiedAt is absent", () => {
    const homeDir = tempDir()
    const repoRoot = path.join(homeDir, "repo")
    const sandboxDir = path.join(homeDir, ".playwright-mcp")
    const mboxPath = path.join(sandboxDir, "HEY-emails-owner-example-test.mbox")
    fs.mkdirSync(sandboxDir, { recursive: true })
    fs.writeFileSync(mboxPath, "From MAILER-DAEMON Thu Jan  1 00:00:00 1970\n", "utf-8")
    const downloadedAt = new Date("2026-04-24T05:40:00.000Z")
    fs.utimesSync(mboxPath, downloadedAt, downloadedAt)
    mockGetAgentRepoWorkspacesRoot.mockReturnValue(path.join(homeDir, "AgentBundles", "slugger.ouro", "state", "workspaces"))

    const visible = listAmbientMailImportOperations({
      agentName: "slugger",
      repoRoot,
      homeDir,
      existingOperations: [{
        schemaVersion: 1,
        id: "op_mail_import_done",
        agentName: "slugger",
        kind: "mail.import-mbox",
        title: "mail import",
        status: "succeeded",
        summary: "imported delegated mail archive",
        createdAt: "2026-04-24T05:39:00.000Z",
        updatedAt: "2026-04-24T05:51:02.000Z",
        finishedAt: "not-a-date",
        spec: { filePath: mboxPath },
      }],
    })

    expect(visible).toEqual([])
  })

  it("uses comparable operation timestamps when fileModifiedAt is absent or non-string", () => {
    const homeDir = tempDir()
    const repoRoot = path.join(homeDir, "repo")
    const sandboxDir = path.join(homeDir, ".playwright-mcp")
    const mboxPath = path.join(sandboxDir, "HEY-emails-owner-example-test.mbox")
    fs.mkdirSync(sandboxDir, { recursive: true })
    fs.writeFileSync(mboxPath, "From MAILER-DAEMON Thu Jan  1 00:00:00 1970\n", "utf-8")
    const downloadedAt = new Date("2026-04-24T05:40:00.000Z")
    fs.utimesSync(mboxPath, downloadedAt, downloadedAt)
    mockGetAgentRepoWorkspacesRoot.mockReturnValue(path.join(homeDir, "AgentBundles", "slugger.ouro", "state", "workspaces"))

    const nonStringFileModifiedAt = listAmbientMailImportOperations({
      agentName: "slugger",
      repoRoot,
      homeDir,
      nowMs: Date.parse("2026-04-24T06:01:00.000Z"),
      existingOperations: [{
        schemaVersion: 1,
        id: "op_mail_import_done_non_string_mtime",
        agentName: "slugger",
        kind: "mail.import-mbox",
        title: "mail import",
        status: "succeeded",
        summary: "imported delegated mail archive",
        createdAt: "2026-04-24T05:39:00.000Z",
        updatedAt: "2026-04-24T05:45:00.000Z",
        finishedAt: "2026-04-24T05:51:02.000Z",
        spec: { filePath: mboxPath, fileModifiedAt: 123 },
      } as any],
    })

    const updatedAtOnly = listAmbientMailImportOperations({
      agentName: "slugger",
      repoRoot,
      homeDir,
      nowMs: Date.parse("2026-04-24T06:01:00.000Z"),
      existingOperations: [{
        schemaVersion: 1,
        id: "op_mail_import_done_updated_at",
        agentName: "slugger",
        kind: "mail.import-mbox",
        title: "mail import",
        status: "succeeded",
        summary: "imported delegated mail archive",
        createdAt: "2026-04-24T05:39:00.000Z",
        updatedAt: "2026-04-24T05:51:02.000Z",
        spec: { filePath: mboxPath },
      }],
    })

    expect(nonStringFileModifiedAt).toEqual([])
    expect(updatedAtOnly).toEqual([])
  })

  it("returns no discovered candidates when directory reads fail", () => {
    const root = tempDir()
    const dir = path.join(root, "not-a-directory")
    fs.writeFileSync(dir, "plain file", "utf-8")

    expect(listDiscoveredMboxCandidates(dir)).toEqual([])
  })

  it("falls back cleanly when workspace and worktree directory scans throw", () => {
    const homeDir = tempDir()
    const repoRoot = path.join(homeDir, "repo")
    const workspacesRoot = path.join(homeDir, "AgentBundles", "slugger.ouro", "state", "workspaces-file")
    fs.mkdirSync(path.dirname(workspacesRoot), { recursive: true })
    fs.writeFileSync(workspacesRoot, "not a directory", "utf-8")
    mockGetAgentRepoWorkspacesRoot.mockReturnValue(workspacesRoot)
    const poolHome = path.join(homeDir, "Projects-file")
    fs.writeFileSync(poolHome, "still not a directory", "utf-8")

    expect(defaultMailImportDiscoveryDirs({
      agentName: "slugger",
      repoRoot,
      homeDir: poolHome,
    })).toEqual(expect.arrayContaining([
      path.join(repoRoot, ".playwright-mcp"),
      path.join(poolHome, ".playwright-mcp"),
      path.join(poolHome, ".playwright-mcp"),
    ]))
  })

  it("falls back when the identity module does not expose getAgentRepoWorkspacesRoot", async () => {
    vi.resetModules()
    vi.doMock("../../heart/identity", async (importOriginal) => {
      const actual = await importOriginal<typeof import("../../heart/identity")>()
      const { getAgentRepoWorkspacesRoot: _omitted, ...rest } = actual
      return rest
    })

    const imported = await import("../../heart/mail-import-discovery")
    const homeDir = tempDir()
    const repoRoot = path.join(homeDir, "repo")

    expect(imported.defaultMailImportDiscoveryDirs({
      agentName: "slugger",
      repoRoot,
      homeDir,
    })).toEqual(expect.arrayContaining([
      path.join(repoRoot, ".playwright-mcp"),
      path.join(homeDir, ".playwright-mcp"),
      path.join(homeDir, ".playwright-mcp"),
    ]))

    vi.resetModules()
  })

  it("supports default discovery inputs without agent hints", () => {
    const homeDir = tempDir()
    const repoRoot = path.join(homeDir, "repo")
    fs.mkdirSync(repoRoot, { recursive: true })
    const previousHome = process.env.HOME
    process.env.HOME = homeDir
    const previousCwd = process.cwd()
    try {
      process.chdir(repoRoot)
      const dirs = defaultMailImportDiscoveryDirs()
      expect(dirs).toEqual(expect.arrayContaining([
        path.join(path.resolve(process.cwd()), ".playwright-mcp"),
        path.join(path.resolve(homeDir), ".playwright-mcp"),
      ]))
      expect(dirs).not.toContain(path.join(path.resolve(homeDir), "Downloads"))
    } finally {
      process.chdir(previousCwd)
      if (previousHome === undefined) delete process.env.HOME
      else process.env.HOME = previousHome
    }
  })

  it("renders singular and plural hidden-candidate counts when the visible limit is exceeded", () => {
    const homeDir = tempDir()
    const repoRoot = path.join(homeDir, "repo")
    const sandboxDir = path.join(repoRoot, ".playwright-mcp")
    fs.mkdirSync(sandboxDir, { recursive: true })
    for (const name of [
      "HEY-emails-owner-example-test-1.mbox",
      "HEY-emails-owner-example-test-2.mbox",
      "HEY-emails-owner-example-test-3.mbox",
      "HEY-emails-owner-example-test-4.mbox",
    ]) {
      fs.writeFileSync(path.join(sandboxDir, name), "From MAILER-DAEMON Thu Jan  1 00:00:00 1970\n", "utf-8")
    }

    const singular = listAmbientMailImportOperations({
      agentName: "slugger",
      repoRoot,
      homeDir,
      candidateLimit: 3,
      recentWindowMs: 365 * 24 * 60 * 60 * 1000,
    })[0]
    const plural = listAmbientMailImportOperations({
      agentName: "slugger",
      repoRoot,
      homeDir,
      candidateLimit: 2,
      recentWindowMs: 365 * 24 * 60 * 60 * 1000,
    })[0]

    expect(singular?.detail).toContain("...and 1 more recent archive")
    expect(plural?.detail).toContain("...and 2 more recent archives")
  })

  it("allows zero visible ambient candidates and uses default nowMs and existingOperations", () => {
    const homeDir = tempDir()
    const repoRoot = path.join(homeDir, "repo")
    const sandboxDir = path.join(repoRoot, ".playwright-mcp")
    fs.mkdirSync(sandboxDir, { recursive: true })
    const mboxPath = path.join(sandboxDir, "HEY-emails-owner-example-test.mbox")
    fs.writeFileSync(mboxPath, "From MAILER-DAEMON Thu Jan  1 00:00:00 1970\n", "utf-8")

    const visible = listAmbientMailImportOperations({
      agentName: "slugger",
      repoRoot,
      homeDir,
      candidateLimit: 0,
      recentWindowMs: 365 * 24 * 60 * 60 * 1000,
    })

    expect(visible).toEqual([
      expect.objectContaining({
        summary: "0 recent MBOX archives ready for import",
        spec: expect.objectContaining({
          candidatePaths: [],
          newestCandidatePath: null,
          newestCandidateMtime: null,
        }),
      }),
    ])
  })
})
