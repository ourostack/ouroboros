import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { describe, expect, it, vi } from "vitest"

import { auditSanctuaryContainerSpec as auditSpec, auditSanctuaryPersistentTemplate as auditPersistent, auditSanctuaryStagedFiles as auditStaged } from "../../../heart/daemon/container-spec-auditor"
import { runContainerSpecAuditorCli as runAuditorCli, runContainerSpecAuditorMain } from "../../../heart/daemon/container-spec-auditor-main"
import { sanctuaryContainerInspectFixture as validInspect } from "../../fixtures/sanctuary-container"

// These retained fixtures describe the pre-gateway package image.
type PreGatewayInput<T> = Omit<T, "mountContract"> & { mountContract?: T extends { mountContract: infer C } ? C : never }
function auditSanctuaryContainerSpec(value: unknown, options: PreGatewayInput<Parameters<typeof auditSpec>[1]>) {
  return auditSpec(value, { mountContract: "canonical-pre-gateway", ...options })
}
function auditSanctuaryPersistentTemplate(input: PreGatewayInput<Parameters<typeof auditPersistent>[0]>) {
  return auditPersistent({ mountContract: "canonical-pre-gateway", ...input })
}
function auditSanctuaryStagedFiles(input: PreGatewayInput<Parameters<typeof auditStaged>[0]>) {
  return auditStaged({ mountContract: "canonical-pre-gateway", ...input })
}
function runContainerSpecAuditorCli(args: string[], deps?: Parameters<typeof runAuditorCli>[1]) {
  return runAuditorCli(args.includes("--mount-contract") ? args : [...args, "--mount-contract", "canonical-pre-gateway"], deps)
}

function validImageInspect() {
  return {
    Id: "sha256:" + "a".repeat(64),
    Config: {
      Env: ["PATH=/usr/local/bin:/usr/bin:/bin", "NODE_VERSION=22.18.0", "HOME=/home/ouro"],
    },
  }
}

const expectedEnvironment = validImageInspect().Config.Env
const expectedImageReference = "ghcr.io/ourostack/ouroboros-butler:0.1.0-alpha.798"
const expectedIcon = "https://raw.githubusercontent.com/ourostack/ouroboros/main/assets/ouroboros.png"

function stagedTemplate(): string {
  return [
    "<?xml version=\"1.0\"?>",
    "<Container version=\"2\">",
    "<Name>ouro-butler</Name>",
    `<Repository>sha256:${"a".repeat(64)}</Repository>`,
    "<Network>host</Network>",
    "<Privileged>false</Privileged>",
    `<TemplateURL>https://raw.githubusercontent.com/ourostack/ouroboros/main/deploy/unraid/sanctuary.xml</TemplateURL>`,
    `<Icon>${expectedIcon}</Icon>`,
    "<WebUI/>",
    "<ExtraParams>--restart=unless-stopped --user=10001:10001</ExtraParams>",
    "<PostArgs></PostArgs>",
    '<Config Target="/home/ouro/.ouro-cli" Mode="rw" Type="Path">/mnt/user/appdata/ouro-butler/runtime/.ouro-cli</Config>',
    '<Config Target="/home/ouro/AgentBundles/sanctuary.ouro" Mode="rw" Type="Path">/mnt/user/appdata/ouro-butler/agent/sanctuary.ouro</Config>',
    '<Config Target="/run/ouro-events" Mode="ro" Type="Path">/boot/config/custom/ouro-events/spool</Config>',
    "</Container>",
  ].join("\n")
}

const semanticMarkup = [
  ["Name", "<Name>ouro-butler</Name>"],
  ["Repository", `<Repository>sha256:${"a".repeat(64)}</Repository>`],
  ["TemplateURL", `<TemplateURL>https://raw.githubusercontent.com/ourostack/ouroboros/main/deploy/unraid/sanctuary.xml</TemplateURL>`],
  ["Icon", `<Icon>${expectedIcon}</Icon>`],
  ["WebUI", "<WebUI/>"],
  ["Config", '<Config Target="/home/ouro/.ouro-cli" Mode="rw" Type="Path">/mnt/user/appdata/ouro-butler/runtime/.ouro-cli</Config>'],
] as const

const hiddenSemanticMarkup = semanticMarkup.flatMap(([name, markup]) => [
  [name, "comment", markup, `<!-- ${markup} -->`],
  [name, "CDATA", markup, `<![CDATA[${markup}]]>`],
  [name, "nested", markup, `<Wrapper>${markup}</Wrapper>`],
] as const)

describe("Sanctuary pre-activation container auditor", () => {
  it("runs the CLI only when invoked as the packaged entrypoint", () => {
    const runner = vi.fn(() => 7)
    process.exitCode = undefined

    runContainerSpecAuditorMain(false, ["ignored"], runner)
    expect(runner).not.toHaveBeenCalled()
    expect(process.exitCode).toBeUndefined()

    runContainerSpecAuditorMain(true, ["audit"], runner)
    expect(runner).toHaveBeenCalledWith(["audit"])
    expect(process.exitCode).toBe(7)
    process.exitCode = undefined
  })

  it("accepts only the exact released effective spec", () => {
    expect(auditSanctuaryContainerSpec(validInspect(), {
      expectedImage: "sha256:" + "a".repeat(64),
      expectedImageReference,
      expectedIcon,
      expectedEnvironment,
    })).toEqual({ ok: true, violations: [] })
  })

  it.each([
    ["wrong user", (spec: any) => { spec.Config.User = "root" }],
    ["wrong resolved image", (spec: any) => { spec.Image = "sha256:" + "b".repeat(64) }],
    ["wrong entrypoint", (spec: any) => { spec.Config.Entrypoint = ["sh"] }],
    ["extra command", (spec: any) => { spec.Config.Cmd = ["sleep", "infinity"] }],
    ["effective path override", (spec: any) => { spec.Path = "sh" }],
    ["effective argument override", (spec: any) => { spec.Args = ["-c", "sleep infinity"] }],
    ["wrong home", (spec: any) => { spec.Config.Env = ["HOME=/tmp"] }],
    ["environment injection", (spec: any) => { spec.Config.Env.push("NODE_OPTIONS=--require=/mounted/state/injected.js") }],
    ["published port", (spec: any) => { spec.HostConfig.PortBindings = { "80/tcp": [{ HostPort: "8080" }] } }],
    ["exposed port", (spec: any) => { spec.Config.ExposedPorts = { "80/tcp": {} } }],
    ["bridge network", (spec: any) => { spec.HostConfig.NetworkMode = "bridge" }],
    ["host pid namespace", (spec: any) => { spec.HostConfig.PidMode = "host" }],
    ["host IPC namespace", (spec: any) => { spec.HostConfig.IpcMode = "host" }],
    ["privileged", (spec: any) => { spec.HostConfig.Privileged = true }],
    ["read-only root override", (spec: any) => { spec.HostConfig.ReadonlyRootfs = true }],
    ["security option", (spec: any) => { spec.HostConfig.SecurityOpt = ["seccomp=unconfined"] }],
    ["wrong restart", (spec: any) => { spec.HostConfig.RestartPolicy.Name = "always" }],
    ["device", (spec: any) => { spec.HostConfig.Devices = [{ PathOnHost: "/dev/sda" }] }],
    ["capability", (spec: any) => { spec.HostConfig.CapAdd = ["SYS_ADMIN"] }],
    ["dropped capability", (spec: any) => { spec.HostConfig.CapDrop = ["NET_RAW"] }],
    ["publish all ports", (spec: any) => { spec.HostConfig.PublishAllPorts = true }],
    ["effective network port", (spec: any) => { spec.NetworkSettings.Ports = { "80/tcp": [{ HostPort: "8080" }] } }],
    ["Docker socket", (spec: any) => { spec.Mounts.push({ Type: "bind", Source: "/var/run/docker.sock", Destination: "/var/run/docker.sock", RW: true, Propagation: "rprivate" }) }],
    ["host root", (spec: any) => { spec.Mounts.push({ Type: "bind", Source: "/", Destination: "/host", RW: false, Propagation: "rprivate" }) }],
    ["missing bind", (spec: any) => { spec.HostConfig.Mounts.pop(); spec.Mounts.pop() }],
    ["read-only bind", (spec: any) => { spec.Mounts[0].RW = false }],
    ["shared bind propagation", (spec: any) => { spec.Mounts[0].Propagation = "rshared" }],
    ["slave bind propagation", (spec: any) => { spec.Mounts[0].Propagation = "rslave" }],
    ["missing bind propagation", (spec: any) => { delete spec.Mounts[0].Propagation }],
  ])("rejects %s", (_label, mutate) => {
    const spec = validInspect()
    mutate(spec)
    const result = auditSanctuaryContainerSpec(spec, { expectedImage: "sha256:" + "a".repeat(64), expectedEnvironment })
    expect(result.ok).toBe(false)
    expect(result.violations.length).toBeGreaterThan(0)
  })

  it("allows only the pinned alpha.742 mount exception while retaining every other invariant", () => {
    const legacyImage = "sha256:681449ad47a2621705cd339b481e6339236b31dc65e195b1cf5025d0f2191d7d"
    const legacy = validInspect()
    legacy.Image = legacyImage
    legacy.Config.Image = "ouro-butler:0.1.0-alpha.742-amd64"
    legacy.Args = ["/opt/ouro/dist/heart/daemon/daemon-entry.js"]
    legacy.Config.Entrypoint = ["node", "/opt/ouro/dist/heart/daemon/daemon-entry.js"]
    legacy.HostConfig.Binds = [
      "/mnt/user/appdata/ouro-butler/runtime/.ouro-cli:/home/ouro/.ouro-cli",
      "/mnt/user/appdata/ouro-butler/agent/sanctuary.ouro:/home/ouro/AgentBundles/sanctuary.ouro",
    ]
    legacy.HostConfig.Mounts = null
    legacy.Mounts.splice(2)
    expect(auditSanctuaryContainerSpec(legacy, {
      expectedImage: legacyImage,
      expectedEnvironment,
      mountContract: "legacy-alpha742",
    })).toEqual({ ok: true, violations: [] })

    const wrongImage = structuredClone(legacy)
    wrongImage.Image = "sha256:" + "b".repeat(64)
    expect(auditSanctuaryContainerSpec(wrongImage, {
      expectedImage: "sha256:" + "b".repeat(64),
      expectedEnvironment,
      mountContract: "legacy-alpha742",
    }).ok).toBe(false)

    for (const mutate of [
      (spec: any) => { spec.Config.Cmd = ["sleep"] },
      (spec: any) => { spec.Config.Env.push("INJECTED=yes") },
      (spec: any) => { spec.HostConfig.PidMode = "host" },
      (spec: any) => { spec.HostConfig.SecurityOpt = ["seccomp=unconfined"] },
      (spec: any) => { spec.Mounts.push({ Type: "bind", Source: "/var/run/docker.sock", Destination: "/var/run/docker.sock", RW: true, Propagation: "rprivate" }) },
    ]) {
      const changed = structuredClone(legacy)
      mutate(changed)
      expect(auditSanctuaryContainerSpec(changed, {
        expectedImage: legacyImage,
        expectedEnvironment,
        mountContract: "legacy-alpha742",
      }).ok).toBe(false)
    }
  })

  it.each(["prepackage-alpha797", "unsupported-contract"])("rejects retired and unsupported runtime mount contracts: %s", (mountContract) => {
    const alpha797Image = "sha256:e337dff04c92d116b269052f473b26a47eea933d017d1befc73af50dd37bb08d"
    const source = validInspect()
    source.Image = alpha797Image
    source.Config.Image = alpha797Image
    source.Args = ["/opt/ouro/dist/heart/daemon/daemon-entry.js"]
    source.Config.Entrypoint = ["node", "/opt/ouro/dist/heart/daemon/daemon-entry.js"]
    delete source.Config.Labels["net.unraid.docker.managed"]
    delete source.Config.Labels["net.unraid.docker.icon"]

    const options = {
      expectedImage: alpha797Image,
      expectedEnvironment,
    }
    Reflect.set(options, "mountContract", mountContract)
    for (const name of ["/ouro-butler", "/ouro-butler-staging"]) {
      source.Name = name
      const result = auditSanctuaryContainerSpec(source, options)
      expect(result.ok).toBe(false)
      expect(result.violations).toContain("unsupported mount contract")
    }
  })

  it("records completed source retirement and the paid mailroom raw-orphan debt", () => {
    const debt = JSON.parse(fs.readFileSync("docs/intentional-debt.json", "utf8")) as { items: Array<Record<string, unknown>> }
    expect(debt.items).toContainEqual({
      id: "sanctuary-alpha797-source-compatibility",
      status: "resolved",
      owner: "Sanctuary Butler",
      due: "2026-09-12",
      removalCriteria: "After a verified package-managed release is installed and is the retained rollback, remove the pinned alpha.797 source contract/constant/runbook branch and its tests; never use it for target creation.",
    })
    expect(debt.items.some((item) => item.id === "mailroom-encrypted-raw-orphans")).toBe(false)
  })

  it("fails closed across malformed optional inspect fields", () => {
    const mutations: Array<(spec: any) => void> = [
      (spec) => { spec.Config.Env = ["HOME=/home/ouro", 7] },
      (spec) => { spec.Mounts = [7] },
      (spec) => { spec.Mounts = "not-an-array" },
      (spec) => { spec.Mounts[0] = null },
      (spec) => { spec.Config.ExposedPorts = [] },
    ]
    for (const mutate of mutations) {
      const spec = validInspect()
      mutate(spec)
      expect(auditSanctuaryContainerSpec(spec, { expectedImage: "mutable", expectedEnvironment }).ok).toBe(false)
    }
  })

  it.each([null, [], {}, "not-json"])("fails closed for malformed inspect shape %#", (spec) => {
    expect(auditSanctuaryContainerSpec(spec, { expectedImage: "sha256:" + "a".repeat(64), expectedEnvironment }).ok).toBe(false)
  })

  it.each([
    "ouro-butler:latest",
    "ouro-butler:0.1.0-alpha.735",
    "ouro-butler@sha256:" + "a".repeat(64),
    "sha256:" + "A".repeat(64),
    "sha256:" + "a".repeat(63),
  ])("rejects non-local or malformed expected image identity: %s", (expectedImage) => {
    const spec = validInspect()
    spec.Image = expectedImage

    expect(auditSanctuaryContainerSpec(spec, { expectedImage, expectedEnvironment })).toEqual(expect.objectContaining({
      ok: false,
      violations: expect.arrayContaining(["expected image must be an exact local Docker image ID"]),
    }))
  })

  it("rejects an effective image that differs from the reviewed local image ID", () => {
    const spec = validInspect()
    spec.Image = "sha256:" + "b".repeat(64)

    expect(auditSanctuaryContainerSpec(spec, { expectedImage: "sha256:" + "a".repeat(64), expectedEnvironment })).toEqual(expect.objectContaining({
      ok: false,
      violations: expect.arrayContaining(["image does not match the reviewed exact local Docker image ID"]),
    }))
  })

  it.each([
    ["wrong technical name", (spec: any) => { spec.Name = "/Ouro Butler" }],
    ["missing package activation", (spec: any) => { spec.Args = ["/opt/ouro/dist/heart/daemon/daemon-entry.js"]; spec.Config.Entrypoint = ["node", "/opt/ouro/dist/heart/daemon/daemon-entry.js"] }],
    ["duplicate package activation", (spec: any) => { spec.Args.push("--package-managed-agent", "sanctuary"); spec.Config.Entrypoint.push("--package-managed-agent", "sanctuary") }],
    ["another agent's package activation", (spec: any) => { spec.Args[2] = "slugger"; spec.Config.Entrypoint[3] = "slugger" }],
    ["entrypoint and arguments naming different Butlers", (spec: any) => { spec.Args[2] = "butler" }],
    ["wrong version reference", (spec: any) => { spec.Config.Image = "ghcr.io/ourostack/ouroboros-butler:latest" }],
    ["missing DockerMan label", (spec: any) => { delete spec.Config.Labels["net.unraid.docker.managed"] }],
    ["wrong icon label", (spec: any) => { spec.Config.Labels["net.unraid.docker.icon"] = "https://example.invalid/icon.png" }],
    ["unexpected WebUI label", (spec: any) => { spec.Config.Labels["net.unraid.docker.webui"] = "http://localhost" }],
  ])("rejects canonical install drift: %s", (_label, mutate) => {
    const spec = validInspect()
    mutate(spec)
    expect(auditSanctuaryContainerSpec(spec, { expectedImage: "sha256:" + "a".repeat(64), expectedImageReference, expectedIcon, expectedEnvironment }).ok).toBe(false)
  })

  it("accepts the image's package activation under the Butler's new name, with the bundle mounted under that name", () => {
    const spec = validInspect()
    spec.Args[2] = "butler"
    spec.Config.Entrypoint[3] = "butler"
    const options = { expectedImage: "sha256:" + "a".repeat(64), expectedImageReference, expectedIcon, expectedEnvironment }
    expect(auditSanctuaryContainerSpec(spec, options).violations).toEqual(["effective mounts do not match the selected Sanctuary mount contract"])
    spec.Mounts[1]!.Destination = "/home/ouro/AgentBundles/butler.ouro"
    expect(auditSanctuaryContainerSpec(spec, options)).toEqual({ ok: true, violations: [] })
  })

  it("accepts the image from the Butler's own repo, and no other", () => {
    const audit = (reference: string) => {
      const spec = validInspect()
      spec.Config.Image = reference
      return auditSanctuaryContainerSpec(spec, { expectedImage: "sha256:" + "a".repeat(64), expectedImageReference: reference, expectedIcon, expectedEnvironment }).ok
    }
    expect(audit(expectedImageReference)).toBe(true)
    expect(audit("ghcr.io/ourostack/butler:0.2.0-alpha.1")).toBe(true)
    expect(audit("ghcr.io/ourostack/not-butler:0.2.0-alpha.1")).toBe(false)
    expect(audit("ghcr.io/ourostack/butler:latest")).toBe(false)
  })

  it("runs the packaged file-based auditor without echoing the inspect payload", () => {
    const output: string[] = []
    const exitCode = runContainerSpecAuditorCli([
      "--template", "/tmp/template.xml",
      "--runtime-policy", "/tmp/runtime.json",
      "--expected-image", "sha256:" + "a".repeat(64),
    ], {
      readFile: (filePath) => filePath.endsWith(".xml") ? stagedTemplate() : JSON.stringify({ scheduler: "supercronic", updates: "disabled" }),
      write: (text) => output.push(text),
    })

    expect(exitCode).toBe(0)
    expect(output.join("")).toContain('"ok":true')
    expect(output.join("")).not.toContain("/mnt/user")

    expect(runContainerSpecAuditorCli([
      "--template", "/tmp/template.xml",
      "--runtime-policy", "/tmp/runtime.json",
      "--expected-image", "sha256:" + "a".repeat(64),
    ], {
      readFile: (filePath) => filePath.endsWith(".xml") ? "<Container />" : "{}",
      write: () => undefined,
    })).toBe(1)
  })

  it("fatally rejects invalid UTF-8 at the real static template file boundary", () => {
    const directory = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-invalid-template-utf8-"))
    const templatePath = path.join(directory, "template.xml")
    const policyPath = path.join(directory, "runtime.json")
    const marker = "INVALID-BYTE"
    const source = Buffer.from(stagedTemplate().replace("<Name>", `<!-- ${marker} -->\n<Name>`))
    source[source.indexOf(marker) + 1] = 0xFF
    fs.writeFileSync(templatePath, source)
    fs.writeFileSync(policyPath, JSON.stringify({ scheduler: "supercronic", updates: "disabled" }))
    const output: string[] = []
    try {
      expect(runContainerSpecAuditorCli([
        "--template", templatePath,
        "--runtime-policy", policyPath,
        "--expected-image", "sha256:" + "a".repeat(64),
      ], { write: (text) => output.push(text) })).toBe(2)
      expect(output.join("")).toContain("staged audit inputs are unreadable")
      expect(fs.readFileSync(templatePath)).toEqual(source)
      expect(fs.readdirSync(directory).sort()).toEqual(["runtime.json", "template.xml"])
    } finally {
      fs.rmSync(directory, { recursive: true, force: true })
    }
  })

  it("audits exactly one effective container against exactly one reviewed image without echoing either payload", () => {
    const output: string[] = []
    const container = validInspect()
    container.Config.Env = [...expectedEnvironment]
    const files: Record<string, string> = {
      "/audit/container.json": JSON.stringify([container]),
      "/audit/image.json": JSON.stringify([validImageInspect()]),
    }

    expect(runContainerSpecAuditorCli([
      "--inspect", "/audit/container.json",
      "--image-inspect", "/audit/image.json",
      "--expected-image", "sha256:" + "a".repeat(64),
      "--expected-image-reference", expectedImageReference,
      "--expected-icon", expectedIcon,
    ], {
      readFile: (filePath) => files[filePath]!,
      write: (text) => output.push(text),
    })).toBe(0)
    expect(output.join("")).toBe('{"ok":true,"violations":[]}\n')
    expect(output.join("")).not.toContain("NODE_VERSION")
  })

  it("exposes the pinned alpha.742 exception only through an explicit effective mount contract", () => {
    const legacyImage = "sha256:681449ad47a2621705cd339b481e6339236b31dc65e195b1cf5025d0f2191d7d"
    const container = validInspect()
    container.Image = legacyImage
    container.Config.Image = "ouro-butler:0.1.0-alpha.742-amd64"
    container.Args = ["/opt/ouro/dist/heart/daemon/daemon-entry.js"]
    container.Config.Entrypoint = ["node", "/opt/ouro/dist/heart/daemon/daemon-entry.js"]
    container.HostConfig.Binds = [
      "/mnt/user/appdata/ouro-butler/runtime/.ouro-cli:/home/ouro/.ouro-cli",
      "/mnt/user/appdata/ouro-butler/agent/sanctuary.ouro:/home/ouro/AgentBundles/sanctuary.ouro",
    ]
    container.HostConfig.Mounts = null
    container.Mounts.splice(2)
    const image = validImageInspect()
    image.Id = legacyImage
    const files: Record<string, string> = {
      "/audit/container.json": JSON.stringify([container]),
      "/audit/image.json": JSON.stringify([image]),
    }
    expect(runContainerSpecAuditorCli([
      "--inspect", "/audit/container.json",
      "--image-inspect", "/audit/image.json",
      "--expected-image", legacyImage,
      "--mount-contract", "legacy-alpha742",
    ], { readFile: (filePath) => files[filePath]!, write: () => undefined })).toBe(0)
    expect(runContainerSpecAuditorCli([
      "--inspect", "/audit/container.json",
      "--image-inspect", "/audit/image.json",
      "--expected-image", legacyImage,
      "--expected-image-reference", expectedImageReference,
      "--expected-icon", expectedIcon,
    ], { readFile: (filePath) => files[filePath]!, write: () => undefined })).toBe(1)
  })

  it.each(["prepackage-alpha797", "unsupported-contract"])("rejects retired and unsupported CLI mount contracts before reading files: %s", (mountContract) => {
    const alpha797Image = "sha256:e337dff04c92d116b269052f473b26a47eea933d017d1befc73af50dd37bb08d"
    const container = validInspect()
    container.Image = alpha797Image
    container.Config.Image = alpha797Image
    container.Args = ["/opt/ouro/dist/heart/daemon/daemon-entry.js"]
    container.Config.Entrypoint = ["node", "/opt/ouro/dist/heart/daemon/daemon-entry.js"]
    delete container.Config.Labels["net.unraid.docker.managed"]
    delete container.Config.Labels["net.unraid.docker.icon"]
    const image = validImageInspect()
    image.Id = alpha797Image
    const files: Record<string, string> = {
      "/audit/container.json": JSON.stringify([container]),
      "/audit/image.json": JSON.stringify([image]),
    }
    const readFile = vi.fn((filePath: string) => files[filePath]!)
    const output: string[] = []
    expect(runContainerSpecAuditorCli([
      "--inspect", "/audit/container.json",
      "--image-inspect", "/audit/image.json",
      "--expected-image", alpha797Image,
      "--mount-contract", mountContract,
    ], { readFile, write: (text) => output.push(text) })).toBe(2)
    expect(readFile).not.toHaveBeenCalled()
    expect(JSON.parse(output.join("")).error).toContain("usage:")
    expect(JSON.parse(output.join("")).code).toBe("usage")
  })

  it.each([
    ["multiple containers", JSON.stringify([validInspect(), validInspect()]), JSON.stringify([validImageInspect()])],
    ["multiple images", JSON.stringify([validInspect()]), JSON.stringify([validImageInspect(), validImageInspect()])],
    ["malformed container JSON", "not-json", JSON.stringify([validImageInspect()])],
    ["malformed image JSON", JSON.stringify([validInspect()]), "not-json"],
    ["null container record", JSON.stringify([null]), JSON.stringify([validImageInspect()])],
    ["scalar container record", JSON.stringify(["secret"]), JSON.stringify([validImageInspect()])],
    ["array container record", JSON.stringify([[]]), JSON.stringify([validImageInspect()])],
    ["missing image config", JSON.stringify([validInspect()]), JSON.stringify([{ Id: validImageInspect().Id }])],
    ["scalar image config", JSON.stringify([validInspect()]), JSON.stringify([{ Id: validImageInspect().Id, Config: "secret" }])],
    ["array image config", JSON.stringify([validInspect()]), JSON.stringify([{ Id: validImageInspect().Id, Config: [] }])],
    ["non-array image environment", JSON.stringify([validInspect()]), JSON.stringify([{ Id: validImageInspect().Id, Config: { Env: "secret" } }])],
    ["non-string image environment", JSON.stringify([validInspect()]), JSON.stringify([{ Id: validImageInspect().Id, Config: { Env: ["HOME=/home/ouro", 7] } }])],
  ])("fails closed for %s without printing inspect contents", (_label, containerJson, imageJson) => {
    const output: string[] = []
    expect(runContainerSpecAuditorCli([
      "--inspect", "/audit/container.json",
      "--image-inspect", "/audit/image.json",
      "--expected-image", "sha256:" + "a".repeat(64),
      "--expected-image-reference", expectedImageReference,
      "--expected-icon", expectedIcon,
    ], {
      readFile: (filePath) => filePath.includes("image") ? imageJson : containerJson,
      write: (text) => output.push(text),
    })).not.toBe(0)
    expect(output.join("")).not.toContain("HOME=/home/ouro")
  })

  it("rejects mixed, duplicate, and incomplete CLI modes", () => {
    const invalidArguments = [
      ["--inspect", "/audit/container.json", "--expected-image", "sha256:" + "a".repeat(64)],
      ["--inspect", "/audit/container.json", "--inspect", "/audit/other.json", "--expected-image", "sha256:" + "a".repeat(64)],
      ["--template", "/audit/template.xml", "--image-inspect", "/audit/image.json", "--expected-image", "sha256:" + "a".repeat(64)],
      ["--inspect", "", "--image-inspect", "/audit/image.json", "--expected-image", "sha256:" + "a".repeat(64)],
    ]
    for (const args of invalidArguments) {
      expect(runContainerSpecAuditorCli(args, { readFile: () => "secret", write: () => undefined })).toBe(2)
    }
  })

  it("rejects image-inspect identity drift without printing image metadata", () => {
    const output: string[] = []
    const image = validImageInspect()
    image.Id = "sha256:" + "b".repeat(64)
    expect(runContainerSpecAuditorCli([
      "--inspect", "/audit/container.json",
      "--image-inspect", "/audit/image.json",
      "--expected-image", "sha256:" + "a".repeat(64),
      "--expected-image-reference", expectedImageReference,
      "--expected-icon", expectedIcon,
    ], {
      readFile: (filePath) => JSON.stringify(filePath.includes("image") ? [image] : [validInspect()]),
      write: (text) => output.push(text),
    })).toBe(1)
    expect(output.join("")).toContain("reviewed image inspect identity")
    expect(output.join("")).not.toContain(image.Id)
  })

  it("rejects an injected effective environment using the reviewed image environment", () => {
    const container = validInspect()
    container.Config.Env = [...expectedEnvironment, "NODE_OPTIONS=--require=/state/secret.js"]
    const output: string[] = []
    expect(runContainerSpecAuditorCli([
      "--inspect", "/audit/container.json",
      "--image-inspect", "/audit/image.json",
      "--expected-image", "sha256:" + "a".repeat(64),
      "--expected-image-reference", expectedImageReference,
      "--expected-icon", expectedIcon,
    ], {
      readFile: (filePath) => JSON.stringify(filePath.includes("image") ? [validImageInspect()] : [container]),
      write: (text) => output.push(text),
    })).toBe(1)
    expect(output.join("")).toContain("environment must exactly match")
    expect(output.join("")).not.toContain("NODE_OPTIONS")
    expect(output.join("")).not.toContain("secret.js")
  })

  it("fails closed for missing arguments and unreadable JSON", () => {
    expect(runContainerSpecAuditorCli([], { readFile: () => "{}", write: () => undefined })).toBe(2)
    expect(runContainerSpecAuditorCli([
      "--template", "/tmp/template.xml",
      "--runtime-policy", "/tmp/runtime.json",
      "--expected-image", "sha256:" + "a".repeat(64),
    ], { readFile: () => { throw new Error("missing") }, write: () => undefined })).toBe(2)
    expect(runContainerSpecAuditorCli([
      "--template", "/tmp/template.xml",
      "--runtime-policy", "/tmp/runtime.json",
      "--expected-image", "sha256:" + "a".repeat(64),
    ], { readFile: () => { throw "missing" }, write: () => undefined })).toBe(2)
    const effectiveArguments = [
      "--inspect", "/audit/container.json",
      "--image-inspect", "/audit/image.json",
      "--expected-image", "sha256:" + "a".repeat(64),
      "--expected-image-reference", expectedImageReference,
      "--expected-icon", expectedIcon,
    ]
    expect(runContainerSpecAuditorCli(effectiveArguments, {
      readFile: () => { throw new Error("private path") },
      write: () => undefined,
    })).toBe(2)
    expect(runContainerSpecAuditorCli(effectiveArguments, {
      readFile: () => { throw "private path" },
      write: () => undefined,
    })).toBe(2)
  })

  it("uses filesystem/stdout adapters when dependencies are omitted", () => {
    const directory = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-staged-audit-"))
    const templatePath = path.join(directory, "template.xml")
    const policyPath = path.join(directory, "runtime.json")
    fs.writeFileSync(templatePath, stagedTemplate())
    fs.writeFileSync(policyPath, JSON.stringify({ scheduler: "supercronic", updates: "disabled" }))
    const write = vi.spyOn(process.stdout, "write").mockImplementation(() => true)
    try {
      expect(runContainerSpecAuditorCli([
        "--template", templatePath,
        "--runtime-policy", policyPath,
        "--expected-image", "sha256:" + "a".repeat(64),
      ])).toBe(0)
      expect(write).toHaveBeenCalled()
    } finally {
      write.mockRestore()
      fs.rmSync(directory, { recursive: true })
    }
  })

  it("accepts the template URL of a release here or in the Butler's own repository and main's older one, and nothing else", () => {
    const expectedImage = "sha256:" + "a".repeat(64)
    const policy = JSON.stringify({ scheduler: "supercronic", updates: "disabled" })
    const mainUrl = "https://raw.githubusercontent.com/ourostack/ouroboros/main/deploy/unraid/sanctuary.xml"
    const releaseUrl = "https://github.com/ourostack/ouroboros/releases/latest/download/sanctuary.xml"
    const withUrl = (url: string) => stagedTemplate().replace(mainUrl, url)
    expect(auditSanctuaryStagedFiles({ templateXml: withUrl(releaseUrl), runtimePolicyText: policy, expectedImage })).toEqual({ ok: true, violations: [] })
    expect(auditSanctuaryStagedFiles({ templateXml: withUrl(releaseUrl.replace("/ouroboros/", "/butler/")), runtimePolicyText: policy, expectedImage })).toEqual({ ok: true, violations: [] })
    expect(auditSanctuaryStagedFiles({ templateXml: withUrl(mainUrl), runtimePolicyText: policy, expectedImage })).toEqual({ ok: true, violations: [] })
    expect(auditSanctuaryStagedFiles({ templateXml: withUrl("https://example.com/sanctuary.xml"), runtimePolicyText: policy, expectedImage }).violations)
      .toContain("template URL must equal the canonical release template")
  })

  it("audits staged template equality and updater-off policy before creation", () => {
    const expectedImage = "sha256:" + "a".repeat(64)
    expect(auditSanctuaryStagedFiles({
      templateXml: stagedTemplate(),
      runtimePolicyText: JSON.stringify({ scheduler: "supercronic", updates: "disabled" }),
      expectedImage,
    })).toEqual({ ok: true, violations: [] })
    expect(auditSanctuaryStagedFiles({
      templateXml: stagedTemplate().replace("<PostArgs></PostArgs>", "<PostArgs/>"),
      runtimePolicyText: JSON.stringify({ scheduler: "supercronic", updates: "disabled" }),
      expectedImage,
    })).toEqual({ ok: true, violations: [] })
    expect(auditSanctuaryStagedFiles({
      templateXml: stagedTemplate(),
      runtimePolicyText: JSON.stringify({ scheduler: "supercronic", updates: "enabled" }),
      expectedImage,
    }).ok).toBe(false)
    expect(auditSanctuaryStagedFiles({
      templateXml: stagedTemplate(),
      runtimePolicyText: JSON.stringify({ scheduler: "supercronic", updates: "disabled", product: "/opt/ouro/dist/products/butler.js" }),
      expectedImage,
    })).toEqual({ ok: true, violations: [] })
    expect(auditSanctuaryStagedFiles({
      templateXml: stagedTemplate(),
      runtimePolicyText: JSON.stringify({ scheduler: "supercronic", updates: "disabled", product: "/home/ouro/product.js" }),
      expectedImage,
    }).violations).toContain("container runtime policy must be exactly scheduler=supercronic and updates=disabled, with an optional product module under /opt")
    expect(auditSanctuaryStagedFiles({
      templateXml: stagedTemplate().replace("Type=\"Path\"", "Type=\"Port\""),
      runtimePolicyText: JSON.stringify({ scheduler: "supercronic", updates: "disabled" }),
      expectedImage,
    }).ok).toBe(false)
    expect(auditSanctuaryStagedFiles({
      templateXml: stagedTemplate().replace('Target="/home/ouro/.ouro-cli" ', ""),
      runtimePolicyText: "not-json",
      expectedImage,
    }).ok).toBe(false)
    expect(auditSanctuaryStagedFiles({
      templateXml: stagedTemplate().replace(expectedImage, "mutable"),
      runtimePolicyText: JSON.stringify({ scheduler: "supercronic", updates: "disabled" }),
      expectedImage: "mutable",
    })).toEqual(expect.objectContaining({
      ok: false,
      violations: expect.arrayContaining(["expected image must be an exact local Docker image ID"]),
    }))
  })

  it("rejects a truncated template in both static audit modes", () => {
    const truncated = stagedTemplate().replace("</Container>", "")
    const policy = JSON.stringify({ scheduler: "supercronic", updates: "disabled" })
    const expectedViolation = "canonical DockerMan XML structure is invalid"

    expect(auditSanctuaryStagedFiles({
      templateXml: truncated,
      runtimePolicyText: policy,
      expectedImage: "sha256:" + "a".repeat(64),
    }).violations).toContain(expectedViolation)
    expect(auditSanctuaryPersistentTemplate({
      templateXml: truncated.replace(`sha256:${"a".repeat(64)}`, expectedImageReference),
      runtimePolicyText: policy,
      expectedImageReference,
    }).violations).toContain(expectedViolation)
  })

  it.each(hiddenSemanticMarkup)("does not treat %s markup hidden in %s as a direct Container child", (_name, _disguise, markup, replacement) => {
    const result = auditSanctuaryStagedFiles({
      templateXml: stagedTemplate().replace(markup, replacement),
      runtimePolicyText: JSON.stringify({ scheduler: "supercronic", updates: "disabled" }),
      expectedImage: "sha256:" + "a".repeat(64),
    })

    expect(result.ok).toBe(false)
    expect(result.violations).toContain("canonical DockerMan XML structure is invalid")
  })

  it("requires Container itself to be the document root", () => {
    const result = auditSanctuaryStagedFiles({
      templateXml: stagedTemplate().replace("<Container version=\"2\">", "<Wrapper><Container version=\"2\">").replace("</Container>", "</Container></Wrapper>"),
      runtimePolicyText: JSON.stringify({ scheduler: "supercronic", updates: "disabled" }),
      expectedImage: "sha256:" + "a".repeat(64),
    })

    expect(result.ok).toBe(false)
    expect(result.violations).toContain("canonical DockerMan XML structure is invalid")
  })

  it("audits the persistent Community Apps template separately from the transient exact-ID copy", () => {
    const persistent = stagedTemplate().replace(`sha256:${"a".repeat(64)}`, expectedImageReference)
    const policy = JSON.stringify({ scheduler: "supercronic", updates: "disabled" })

    expect(auditSanctuaryPersistentTemplate({ templateXml: persistent, runtimePolicyText: policy, expectedImageReference })).toEqual({ ok: true, violations: [] })
    expect(auditSanctuaryPersistentTemplate({ templateXml: persistent.replace("<Name>ouro-butler</Name>", "<Name>Ouro Butler</Name>"), runtimePolicyText: policy, expectedImageReference }).ok).toBe(false)
    expect(auditSanctuaryPersistentTemplate({ templateXml: persistent.replace(expectedImageReference, "ghcr.io/ourostack/ouroboros-butler:latest"), runtimePolicyText: policy, expectedImageReference }).ok).toBe(false)
    expect(auditSanctuaryPersistentTemplate({ templateXml: persistent.replace("<WebUI/>", "<WebUI>http://localhost</WebUI>"), runtimePolicyText: policy, expectedImageReference }).ok).toBe(false)

    const output: string[] = []
    expect(runContainerSpecAuditorCli([
      "--persistent-template", "/audit/sanctuary.xml",
      "--runtime-policy", "/audit/container-runtime.json",
      "--expected-image-reference", expectedImageReference,
    ], { readFile: (filePath) => filePath.endsWith(".xml") ? persistent : policy, write: (text) => output.push(text) })).toBe(0)
    expect(output.join("")).toBe('{"ok":true,"violations":[]}\n')
  })

  it.each([
    "--privileged",
    "--cap-add=SYS_ADMIN",
    "-p 8080:8080",
    "--device=/dev/sda",
    "-v /mnt/user:/host",
  ])("rejects unapproved staged ExtraParams authority: %s", (extra) => {
    const result = auditSanctuaryStagedFiles({
      templateXml: stagedTemplate().replace(
        "--restart=unless-stopped --user=10001:10001",
        `--restart=unless-stopped --user=10001:10001 ${extra}`,
      ),
      runtimePolicyText: JSON.stringify({ scheduler: "supercronic", updates: "disabled" }),
      expectedImage: "sha256:" + "a".repeat(64),
    })

    expect(result).toEqual(expect.objectContaining({
      ok: false,
      violations: expect.arrayContaining(["template ExtraParams must equal the canonical user and restart flags"]),
    }))
  })

  it.each([
    ["environment variable", '<Config Target="NODE_OPTIONS" Mode="" Type="Variable">--require=/home/ouro/AgentBundles/sanctuary.ouro/state/injected.js</Config>'],
    ["unknown Config type", '<Config Target="com.example.label" Mode="" Type="Label">unsafe</Config>'],
    ["untyped Config", '<Config Target="NODE_OPTIONS" Mode="">--inspect=0.0.0.0:9229</Config>'],
  ])("rejects staged %s inputs instead of synthesizing a safe environment", (_label, config) => {
    const result = auditSanctuaryStagedFiles({
      templateXml: stagedTemplate().replace("</Container>", `${config}\n</Container>`),
      runtimePolicyText: JSON.stringify({ scheduler: "supercronic", updates: "disabled" }),
      expectedImage: "sha256:" + "a".repeat(64),
    })

    expect(result).toEqual(expect.objectContaining({
      ok: false,
      violations: expect.arrayContaining(["template Config entries must equal the canonical path binds"]),
    }))
  })

  it.each([
    ["post arguments", "<PostArgs>--inspect=0.0.0.0:9229</PostArgs>"],
    ["missing post arguments", ""],
    ["duplicate post arguments", "<PostArgs></PostArgs>\n<PostArgs></PostArgs>"],
  ])("rejects %s", (_label, postArgs) => {
    const result = auditSanctuaryStagedFiles({
      templateXml: stagedTemplate().replace("<PostArgs></PostArgs>", postArgs),
      runtimePolicyText: JSON.stringify({ scheduler: "supercronic", updates: "disabled" }),
      expectedImage: "sha256:" + "a".repeat(64),
    })

    expect(result).toEqual(expect.objectContaining({
      ok: false,
      violations: expect.arrayContaining(["template PostArgs must be present exactly once and empty"]),
    }))
  })
})

describe("canonical-gateway psyche mount shapes", () => {
  const image = "sha256:" + "a".repeat(64)
  const psycheTarget = "/home/ouro/AgentBundles/sanctuary.ouro/psyche"
  const psycheSource = "/mnt/user/appdata/ouro-butler/agent/sanctuary.ouro/psyche"
  const trustTarget = "/etc/ouro/trust/sanctuary"
  const policy = JSON.stringify({ scheduler: "supercronic", updates: "disabled" })
  const gatewayConfigs = [
    '<Config Target="/run/ouro-authority" Mode="ro" Type="Path">/run/ouro-authority</Config>',
    '<Config Target="/etc/ouro/trust/sanctuary" Mode="ro" Type="Path">/mnt/user/appdata/ouro-butler/trust/sanctuary</Config>',
  ]
  const psycheConfig = (mode: string) => `<Config Target="${psycheTarget}" Mode="${mode}" Type="Path">${psycheSource}</Config>`
  function gatewayTemplate(extra: string[]): string {
    return stagedTemplate().replace(`sha256:${"a".repeat(64)}`, expectedImageReference).replace("</Container>", `${[...gatewayConfigs, ...extra].join("\n")}\n</Container>`)
  }
  function audit(spec: unknown) {
    return auditSpec(spec, { mountContract: "canonical-gateway", expectedImage: image, expectedImageReference, expectedIcon, expectedEnvironment })
  }
  function auditTemplates(templateXml: string) {
    return [
      auditPersistent({ mountContract: "canonical-gateway", templateXml, runtimePolicyText: policy, expectedImageReference }),
      auditStaged({ mountContract: "canonical-gateway", templateXml: templateXml.replace(expectedImageReference, image), runtimePolicyText: policy, expectedImage: image }),
    ]
  }

  it("accepts the old resident with the read-only psyche mount", () => {
    expect(audit(validInspect(true, { psycheMount: true }))).toEqual({ ok: true, violations: [] })
  })

  it("accepts the new resident without a psyche mount", () => {
    expect(audit(validInspect(true))).toEqual({ ok: true, violations: [] })
  })

  it("rejects a separate read-write psyche mount", () => {
    const spec = validInspect(true, { psycheMount: true })
    spec.Mounts.find((mount) => mount.Destination === psycheTarget)!.RW = true
    expect(audit(spec).violations).toContain("effective mounts do not match the selected Sanctuary mount contract")
  })

  it.each([false, true])("still rejects a missing trust mount (psyche mount: %s)", (psycheMount) => {
    const spec = validInspect(true, { psycheMount })
    spec.Mounts = spec.Mounts.filter((mount) => mount.Destination !== trustTarget)
    expect(audit(spec).violations).toContain("effective mounts do not match the selected Sanctuary mount contract")
  })

  it("does not widen the pre-gateway contract to the psyche mount", () => {
    const spec = validInspect()
    spec.Mounts.push({ Type: "bind", Source: psycheSource, Destination: psycheTarget, RW: false, Propagation: "rprivate" })
    expect(auditSpec(spec, { mountContract: "canonical-pre-gateway", expectedImage: image, expectedImageReference, expectedIcon, expectedEnvironment }).ok).toBe(false)
  })

  it("accepts the old template with the read-only psyche Config", () => {
    for (const result of auditTemplates(gatewayTemplate([psycheConfig("ro")]))) expect(result).toEqual({ ok: true, violations: [] })
  })

  it("accepts the new template without a psyche Config", () => {
    for (const result of auditTemplates(gatewayTemplate([]))) expect(result).toEqual({ ok: true, violations: [] })
  })

  it("rejects a template with a read-write psyche Config", () => {
    for (const result of auditTemplates(gatewayTemplate([psycheConfig("rw")]))) expect(result.violations).toContain("template Config entries must equal the canonical path binds")
  })

  describe("under the Butler's new name", () => {
    // The host folders stay; only the container side of the bundle, psyche and trust mounts says butler.
    const renamed = (spec: ReturnType<typeof validInspect>, name = "butler") => {
      spec.Args[2] = name
      spec.Config.Entrypoint[3] = name
      for (const mount of spec.Mounts) mount.Destination = mount.Destination.replace("/AgentBundles/sanctuary.ouro", "/AgentBundles/butler.ouro").replace("/etc/ouro/trust/sanctuary", "/etc/ouro/trust/butler")
      return spec
    }
    it.each([false, true])("accepts a butler resident with its bundle, psyche and trust all under butler (psyche mount: %s)", (psycheMount) => {
      expect(audit(renamed(validInspect(true, { psycheMount })))).toEqual({ ok: true, violations: [] })
    })
    it("rejects butler mounts on a container whose arguments say sanctuary, and sanctuary mounts on one that says butler", () => {
      expect(audit(renamed(validInspect(true), "sanctuary")).violations).toContain("effective mounts do not match the selected Sanctuary mount contract")
      const spec = validInspect(true)
      spec.Args[2] = "butler"
      spec.Config.Entrypoint[3] = "butler"
      expect(audit(spec).violations).toContain("effective mounts do not match the selected Sanctuary mount contract")
    })
    it.each([psycheTarget, trustTarget])("rejects a mix of names: only %s left under sanctuary", (target) => {
      const spec = renamed(validInspect(true, { psycheMount: true }))
      spec.Mounts.find((mount) => mount.Destination === target.replace("/AgentBundles/sanctuary.ouro", "/AgentBundles/butler.ouro").replace("/etc/ouro/trust/sanctuary", "/etc/ouro/trust/butler"))!.Destination = target
      expect(audit(spec).violations).toContain("effective mounts do not match the selected Sanctuary mount contract")
    })
    const butlerTemplate = (extra: string[]) => gatewayTemplate(extra).replaceAll('Target="/home/ouro/AgentBundles/sanctuary.ouro', 'Target="/home/ouro/AgentBundles/butler.ouro').replace('Target="/etc/ouro/trust/sanctuary"', 'Target="/etc/ouro/trust/butler"')
    it("accepts a template with every Target under butler and the host folders unchanged", () => {
      for (const extra of [[], [psycheConfig("ro")]]) for (const result of auditTemplates(butlerTemplate(extra))) expect(result).toEqual({ ok: true, violations: [] })
    })
    it("rejects a template that mixes the names across bundle, psyche and trust", () => {
      const trustLeft = butlerTemplate([]).replace('Target="/etc/ouro/trust/butler"', 'Target="/etc/ouro/trust/sanctuary"')
      const psycheLeft = butlerTemplate([]).replace("</Container>", `${psycheConfig("ro")}\n</Container>`)
      for (const template of [trustLeft, psycheLeft]) for (const result of auditTemplates(template)) expect(result.violations).toContain("template Config entries must equal the canonical path binds")
    })
  })

  it.each([[[]], [[psycheConfig("ro")]]])("still rejects a template missing the trust Config (%j)", (extra) => {
    const template = gatewayTemplate(extra).replace(`${gatewayConfigs[1]}\n`, "")
    for (const result of auditTemplates(template)) expect(result.violations).toContain("template Config entries must equal the canonical path binds")
  })
})

describe("canonical-gateway bundle sync key mount", () => {
  const image = "sha256:" + "a".repeat(64)
  const policy = JSON.stringify({ scheduler: "supercronic", updates: "disabled" })
  const gatewayConfigs = [
    '<Config Target="/run/ouro-authority" Mode="ro" Type="Path">/run/ouro-authority</Config>',
    '<Config Target="/etc/ouro/trust/sanctuary" Mode="ro" Type="Path">/mnt/user/appdata/ouro-butler/trust/sanctuary</Config>',
  ]
  const syncConfig = (mode: string) => `<Config Target="/run/ouro-sync" Mode="${mode}" Type="Path">/mnt/user/appdata/ouro-butler/sync</Config>`
  function gatewayTemplate(extra: string[]): string {
    return stagedTemplate().replace(`sha256:${"a".repeat(64)}`, expectedImageReference).replace("</Container>", `${[...gatewayConfigs, ...extra].join("\n")}\n</Container>`)
  }
  function audit(spec: unknown, syncEnabled?: boolean) {
    return auditSpec(spec, { mountContract: "canonical-gateway", expectedImage: image, expectedImageReference, expectedIcon, expectedEnvironment, syncEnabled })
  }
  function auditTemplates(templateXml: string, syncEnabled?: boolean) {
    return [
      auditPersistent({ mountContract: "canonical-gateway", templateXml, runtimePolicyText: policy, expectedImageReference, syncEnabled }),
      auditStaged({ mountContract: "canonical-gateway", templateXml: templateXml.replace(expectedImageReference, image), runtimePolicyText: policy, expectedImage: image, syncEnabled }),
    ]
  }

  it.each([false, true])("fails a container without the mount while sync is enabled, and passes it while sync is off (psyche mount: %s)", (psycheMount) => {
    const spec = validInspect(true, { psycheMount })
    expect(audit(spec, true)).toEqual({ ok: false, violations: ["effective mounts do not match the selected Sanctuary mount contract"] })
    expect(audit(spec, false)).toEqual({ ok: true, violations: [] })
    expect(audit(spec)).toEqual({ ok: true, violations: [] })
  })

  it.each([false, true])("passes a container with the read-only mount whether sync is on or off (psyche mount: %s)", (psycheMount) => {
    const spec = validInspect(true, { psycheMount, syncMount: true })
    expect(audit(spec, true)).toEqual({ ok: true, violations: [] })
    expect(audit(spec, false)).toEqual({ ok: true, violations: [] })
  })

  it("rejects a read-write key mount", () => {
    const spec = validInspect(true, { syncMount: true })
    spec.Mounts.find((mount) => mount.Destination === "/run/ouro-sync")!.RW = true
    for (const syncEnabled of [true, false]) expect(audit(spec, syncEnabled).violations).toContain("effective mounts do not match the selected Sanctuary mount contract")
  })

  it("does not accept the key mount under the pre-gateway contract", () => {
    const spec = validInspect(false)
    spec.Mounts.push({ Type: "bind", Source: "/mnt/user/appdata/ouro-butler/sync", Destination: "/run/ouro-sync", RW: false, Propagation: "rprivate" })
    expect(auditSpec(spec, { mountContract: "canonical-pre-gateway", expectedImage: image, expectedImageReference, expectedIcon, expectedEnvironment, syncEnabled: true }).ok).toBe(false)
  })

  it("fails a template without the key Config while sync is enabled, and passes it while sync is off", () => {
    for (const result of auditTemplates(gatewayTemplate([]), true)) expect(result.violations).toContain("template Config entries must equal the canonical path binds")
    for (const result of auditTemplates(gatewayTemplate([]), false)) expect(result).toEqual({ ok: true, violations: [] })
  })

  it("passes a template with the read-only key Config, with or without the psyche Config, and rejects a read-write one", () => {
    const psyche = '<Config Target="/home/ouro/AgentBundles/sanctuary.ouro/psyche" Mode="ro" Type="Path">/mnt/user/appdata/ouro-butler/agent/sanctuary.ouro/psyche</Config>'
    for (const extra of [[syncConfig("ro")], [psyche, syncConfig("ro")]]) {
      for (const syncEnabled of [true, false]) {
        for (const result of auditTemplates(gatewayTemplate(extra), syncEnabled)) expect(result).toEqual({ ok: true, violations: [] })
      }
    }
    for (const result of auditTemplates(gatewayTemplate([syncConfig("rw")]), true)) expect(result.violations).toContain("template Config entries must equal the canonical path binds")
  })

  describe("through the auditor CLI", () => {
    function withFiles(files: Record<string, string>, run: (dir: string) => void) {
      const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-sync-audit-cli-"))
      try {
        for (const [name, text] of Object.entries(files)) fs.writeFileSync(path.join(dir, name), text)
        run(dir)
      } finally {
        fs.rmSync(dir, { recursive: true, force: true })
      }
    }
    function cli(args: string[]) {
      const output: string[] = []
      const status = runAuditorCli(args, { write: (text) => output.push(text) })
      return { status, output: output.join("") }
    }

    it.each([[false, 0], [true, 1]] as const)("audits a running container with no key mount (--sync-enabled %s exits %i)", (syncEnabled, expected) => {
      withFiles({ "inspect.json": JSON.stringify([validInspect(true)]), "image.json": JSON.stringify([validImageInspect()]) }, (dir) => {
        const args = ["--inspect", path.join(dir, "inspect.json"), "--image-inspect", path.join(dir, "image.json"), "--expected-image", image, "--expected-image-reference", expectedImageReference, "--expected-icon", expectedIcon, "--mount-contract", "canonical-gateway"]
        expect(cli([...args, "--sync-enabled", String(syncEnabled)]).status).toBe(expected)
        expect(cli(["--sync-enabled", String(syncEnabled), ...args]).status).toBe(expected)
      })
    })

    it("passes a running container with the key mount when sync is on", () => {
      withFiles({ "inspect.json": JSON.stringify([validInspect(true, { syncMount: true })]), "image.json": JSON.stringify([validImageInspect()]) }, (dir) => {
        expect(cli(["--sync-enabled", "true", "--inspect", path.join(dir, "inspect.json"), "--image-inspect", path.join(dir, "image.json"), "--expected-image", image, "--expected-image-reference", expectedImageReference, "--expected-icon", expectedIcon, "--mount-contract", "canonical-gateway"])).toEqual({ status: 0, output: '{"ok":true,"violations":[]}\n' })
      })
    })

    it("audits staged and persistent templates with no key Config against the flag", () => {
      withFiles({ "staged.xml": gatewayTemplate([]).replace(expectedImageReference, image), "persistent.xml": gatewayTemplate([]), "policy.json": policy }, (dir) => {
        const staged = ["--template", path.join(dir, "staged.xml"), "--runtime-policy", path.join(dir, "policy.json"), "--expected-image", image, "--mount-contract", "canonical-gateway"]
        const persistent = ["--persistent-template", path.join(dir, "persistent.xml"), "--runtime-policy", path.join(dir, "policy.json"), "--expected-image-reference", expectedImageReference, "--mount-contract", "canonical-gateway"]
        for (const args of [staged, persistent]) {
          expect(cli([...args, "--sync-enabled", "true"]).status).toBe(1)
          expect(cli([...args, "--sync-enabled", "false"]).status).toBe(0)
          expect(cli(args).status).toBe(0)
        }
      })
    })

    it.each([
      [["--sync-enabled"]],
      [["--sync-enabled", ""]],
      [["--sync-enabled", "yes"]],
      [["--sync-enabled", "true", "--sync-enabled", "true"]],
    ])("rejects a malformed sync flag %j as usage", (flag) => {
      const result = cli(["--template", "/x.xml", "--runtime-policy", "/p.json", "--expected-image", image, "--mount-contract", "canonical-gateway", ...flag])
      expect(result.status).toBe(2)
      expect(result.output).toContain("--sync-enabled true|false")
    })
  })

  it("the shipped sanctuary.xml mounts the key read-only", () => {
    const shipped = fs.readFileSync(path.resolve(__dirname, "../../../../deploy/unraid/sanctuary.xml"), "utf8")
    expect(shipped).toMatch(/<Config Name="Bundle sync key \(read-only\)" Target="\/run\/ouro-sync" Default="\/mnt\/user\/appdata\/ouro-butler\/sync" Mode="ro" [^>]*>\/mnt\/user\/appdata\/ouro-butler\/sync<\/Config>/u)
  })
})
