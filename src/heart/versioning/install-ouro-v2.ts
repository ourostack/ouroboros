// Puts ouro-v2 on a computer that has only `ouro`, so nobody has to fetch it by hand to have an agent.
//
// One release is named here with the digest of each of its files. That copy only does the installing: `ouro-v2 update
// --install-dir` fetches the newest release and checks it, and where GitHub won't say which is newest it installs itself.
import { createHash } from "crypto"
import * as fs from "fs"
import * as path from "path"
import { emitNervesEvent } from "../../nerves/runtime"
import { removeTree } from "../daemon/portable-git-install"

const RELEASE = "v2-2.0.467"
const FILES: Readonly<Record<string, readonly [target: string, sha256: string]>> = {
  "darwin-arm64": ["aarch64-apple-darwin", "60de939bc479afca7a8ed8f1218827f8451168a79ceb3e18ddb99f024dbc400b"],
  "darwin-x64": ["x86_64-apple-darwin", "2209948a67797dfd344d978077510f3575f6ea47f787726be3f0308be204e47a"],
  "linux-arm64": ["aarch64-unknown-linux-gnu", "abfcacb709d614c047e5abaae5b47f0fbbc497124bafa81ae4fda757fd2e8dc5"],
  "linux-x64": ["x86_64-unknown-linux-gnu", "35a7582917447a85950de913a3eedb6b1c280cc97989e27e3c5dade06f9b52b8"],
}
// Origin: the agent session building #3238 chose 10 minutes on 2026-12-31, as for a release of `ouro` (release-sources.ts).
// The file is 30 MB. Raise it if a slow line needs longer.
const WITHIN_MS = 10 * 60_000

export interface InstallOuroV2Deps {
  platform: NodeJS.Platform
  arch: string
  homeDir: string
  download: (url: string, file: string, timeoutMs: number) => Promise<void>
  /** Runs a program to its end with what it prints on this terminal; rejects when it fails. */
  run: (program: string, args: string[], timeoutMs: number) => Promise<void>
}

// What the Linux programs ask of the system, read from the version tables of v2-2.0.467.
const GLIBC: Readonly<Record<string, number>> = { arm64: 39, x64: 34 }

/** The glibc 2.x this Node runs on, as x; undefined on a system without it, such as Alpine. */
function glibcHere(): number | undefined {
  const { header } = process.report.getReport() as { header: { glibcVersionRuntime?: string } }
  const minor = /^2\.(\d+)/.exec(header.glibcVersionRuntime ?? "")?.[1]
  return minor === undefined ? undefined : Number(minor)
}

/** Whether there is an ouro-v2 this can install and that runs here. Windows has one, which its own steps install. */
export function canInstallOuroV2(platform: NodeJS.Platform = process.platform, arch: string = process.arch, glibc = glibcHere): boolean {
  if (!(`${platform}-${arch}` in FILES)) return false
  return platform !== "linux" || (glibc() ?? 0) >= GLIBC[arch]!
}

/** Where the steps are for doing it by hand. */
export const INSTALL_OURO_V2 = "https://github.com/ourostack/ouroboros/blob/main/engine/README.md#install-a-release"

/** How to get ouro-v2 on a computer without it, as a sentence. `ouro update` does it wherever this can. */
export function howToGetOuroV2(can = canInstallOuroV2()): string {
  return can ? "To install it, run: ouro update" : `To install it: ${INSTALL_OURO_V2}`
}

/** Installs the newest ouro-v2 in ~/.local/bin, where `ouro` looks for it; throws with the reason when it can't. */
export async function installOuroV2(deps: InstallOuroV2Deps): Promise<void> {
  const file = FILES[`${deps.platform}-${deps.arch}`]
  if (!file) throw new Error(`there is none for ${deps.platform} on ${deps.arch}`)
  const [target, sha256] = file
  const name = `ouro-v2-${RELEASE}-${target}`
  const url = `https://github.com/ourostack/ouroboros/releases/download/${RELEASE}/${name}.tar.gz`
  emitNervesEvent({ component: "daemon", event: "daemon.ouro_v2_install_start", message: "installing ouro-v2", meta: { url } })
  // Not the system's temporary folder: some computers let no program run from it.
  const home = path.join(deps.homeDir, ".ouro-cli")
  fs.mkdirSync(home, { recursive: true })
  const folder = fs.mkdtempSync(path.join(home, "ouro-v2-install-"))
  try {
    const archive = path.join(folder, "release.tar.gz")
    await deps.download(url, archive, WITHIN_MS)
    const actual = createHash("sha256").update(fs.readFileSync(archive)).digest("hex")
    if (actual !== sha256) throw new Error(`the file from ${url} isn't the one that was published (sha256 ${actual})`)
    await deps.run("tar", ["-xzf", archive, "--strip-components=1", "-C", folder], WITHIN_MS)
    await deps.run(path.join(folder, "ouro-v2"), ["update", "--install-dir", path.join(deps.homeDir, ".local", "bin")], WITHIN_MS)
  } finally {
    removeTree(folder)
  }
  emitNervesEvent({ component: "daemon", event: "daemon.ouro_v2_install_end", message: "installed ouro-v2", meta: {} })
}
