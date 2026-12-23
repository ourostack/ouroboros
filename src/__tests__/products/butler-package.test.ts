import * as fs from "node:fs"
import * as path from "node:path"
import { describe, expect, it } from "vitest"
import { butlerPackageRoot, butlerPackageVersion } from "../../products/butler-package"

describe("the Butler's package", () => {
  it("is the folder that holds his starter bundle, at that folder's version", () => {
    expect(fs.existsSync(path.join(butlerPackageRoot(), "deploy", "unraid", "sanctuary.ouro", "bundle-meta.json"))).toBe(true)
    expect(butlerPackageVersion()).toBe(JSON.parse(fs.readFileSync(path.join(process.cwd(), "package.json"), "utf-8")).version)
  })
})
