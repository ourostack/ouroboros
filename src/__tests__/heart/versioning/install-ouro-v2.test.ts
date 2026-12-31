import { createHash } from "crypto"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { canInstallOuroV2, howToGetOuroV2, installOuroV2, type InstallOuroV2Deps } from "../../../heart/versioning/install-ouro-v2"

vi.mock("crypto", async (original) => {
  const real = await original<typeof import("crypto")>()
  return { ...real, createHash: vi.fn(real.createHash) }
})

const PUBLISHED = "60de939bc479afca7a8ed8f1218827f8451168a79ceb3e18ddb99f024dbc400b"

let home = ""
beforeEach(() => { home = fs.mkdtempSync(path.join(os.tmpdir(), "install-ouro-v2-")) })
afterEach(() => fs.rmSync(home, { recursive: true, force: true }))

/** Has the next file hash to what was published, since the real one is 30 MB. */
function matches(): void {
  vi.mocked(createHash).mockReturnValueOnce({ update: () => ({ digest: () => PUBLISHED }) } as unknown as ReturnType<typeof createHash>)
}

function mac(over: Partial<InstallOuroV2Deps> = {}) {
  const ran: string[][] = []
  let folder = ""
  const deps: InstallOuroV2Deps = {
    platform: "darwin",
    arch: "arm64",
    homeDir: home,
    download: vi.fn(async (_url: string, file: string) => { folder = path.dirname(file); fs.writeFileSync(file, "release") }),
    run: async (program, args) => { ran.push([path.basename(program), ...args]) },
    ...over,
  }
  return { deps, ran, folder: () => folder }
}

describe("installing ouro-v2", () => {
  it("unpacks the published file and has it install the newest where ouro looks", async () => {
    matches()
    const { deps, ran, folder } = mac()
    await installOuroV2(deps)
    expect(vi.mocked(deps.download).mock.calls[0]![0]).toMatch(/^https:\/\/github\.com\/ourostack\/ouroboros\/releases\/download\/(v2-[^/]+)\/ouro-v2-\1-aarch64-apple-darwin\.tar\.gz$/)
    expect(ran.map(([program]) => program)).toEqual(["tar", "ouro-v2"])
    expect(ran[1]).toEqual(["ouro-v2", "update", "--install-dir", path.join(home, ".local", "bin")])
    expect(fs.existsSync(folder())).toBe(false)
  })

  it("runs nothing from a file that isn't the published one, and leaves nothing behind", async () => {
    const { deps, ran, folder } = mac()
    await expect(installOuroV2(deps)).rejects.toThrow("isn't the one that was published")
    expect(ran).toEqual([])
    expect(fs.existsSync(folder())).toBe(false)
  })

  it("says so where there is none, and how to get it", async () => {
    await expect(installOuroV2(mac({ platform: "win32", arch: "x64" }).deps)).rejects.toThrow("there is none for win32 on x64")
    expect(canInstallOuroV2("win32", "x64")).toBe(false)
    // Alpine has no glibc, and Debian 12 on Arm has one older than the program asks for.
    expect([["x64", 34], ["x64", 31], ["x64", undefined], ["arm64", 39], ["arm64", 36]].map(([arch, glibc]) => canInstallOuroV2("linux", arch as string, () => glibc as number | undefined))).toEqual([true, false, false, true, false])
    expect(canInstallOuroV2("darwin", "arm64", () => undefined)).toBe(true)
    expect(canInstallOuroV2("linux", "x64")).toBe(Number(/^2\.(\d+)/.exec((process.report.getReport() as { header: { glibcVersionRuntime?: string } }).header.glibcVersionRuntime ?? "")?.[1] ?? 0) >= 34)
    expect(howToGetOuroV2(false)).toContain("#install-a-release")
    expect(howToGetOuroV2(true)).toBe("To install it, run: ouro update")
  })
})
