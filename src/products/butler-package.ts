import { createRequire } from "node:module"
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

/** The version that is running: Node keeps what it loads first, so a package replaced on disk later doesn't change it. */
export function butlerPackageVersion(): string {
  const { version } = createRequire(__filename)(path.join(butlerPackageRoot(), "package.json")) as { version: string }
  emitNervesEvent({ component: "daemon", event: "daemon.butler_package_version_read", message: "read the Butler's package version", meta: { version } })
  return version
}
