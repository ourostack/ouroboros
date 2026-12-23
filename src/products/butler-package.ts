import * as fs from "node:fs"
import * as path from "node:path"
import { emitNervesEvent } from "../nerves/runtime"

/**
 * The package the Butler's own code ships in: where his starter bundle (`deploy/unraid`) is, and whose version is his.
 * Today that is the harness's package too. In his own repo the harness is a dependency with its own folder and version,
 * so his code asks here and never asks the harness where or what version he is.
 */
export function butlerPackageRoot(): string {
  return path.resolve(__dirname, "../..")
}

export function butlerPackageVersion(): string {
  const { version } = JSON.parse(fs.readFileSync(path.join(butlerPackageRoot(), "package.json"), "utf-8")) as { version: string }
  emitNervesEvent({ component: "daemon", event: "daemon.butler_package_version_read", message: "read the Butler's package version", meta: { version } })
  return version
}
