// Puts ouro-v2 on a computer that has only `ouro`, so nobody has to fetch it by hand to have an agent.
//
// One release is named here with the digest of each of its files. That copy only does the installing: `ouro-v2 update
// --install-dir` fetches the newest release and checks it, and where GitHub won't say which is newest it installs itself.
import { createHash } from "crypto"
import * as fs from "fs"
import * as path from "path"
import { emitNervesEvent } from "../../nerves/runtime"
import { removeTree } from "../daemon/portable-git-install"

const RELEASE = "v2-2.0.720"
const FILES: Readonly<Record<string, readonly [target: string, sha256: string]>> = {
  "darwin-arm64": ["aarch64-apple-darwin", "62954e40b3efbf19faea279f4c4864410a46155c9e4095d56ea0ab60981c49b6"],
  "darwin-x64": ["x86_64-apple-darwin", "3b1d94f7028057eda19642f543a24da05a70e932a4da12b55ffbb56acf7be619"],
  "linux-arm64": ["aarch64-unknown-linux-gnu", "d67cd87a36fcfa2046c5f428b26c7d7af8cc09f20955a1d06ed5d490a25eb37b"],
  "linux-x64": ["x86_64-unknown-linux-gnu", "cc93bdf823b12c79ef14beba799ab0dab72a002ff19a2217acc38f0c2fd01d4f"],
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

// What ouro-v2 itself asks of a Linux system, read from the version tables of v2-2.0.720.
const GLIBC: Readonly<Record<string, number>> = { arm64: 39, x64: 34 }

/** The glibc this Node runs on, such as "2.39"; undefined on a system without it, such as Alpine. */
function glibcHere(): string | undefined {
  return (process.report.getReport() as { header: { glibcVersionRuntime?: string } }).header.glibcVersionRuntime
}

/** Whether there is an ouro-v2 this can install and that runs here. Windows has one, which its own steps install. */
export function canInstallOuroV2(platform: NodeJS.Platform = process.platform, arch: string = process.arch, glibc = glibcHere): boolean {
  if (!(`${platform}-${arch}` in FILES)) return false
  return platform !== "linux" || Number(glibc()?.split(".")[1]) >= GLIBC[arch]!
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
