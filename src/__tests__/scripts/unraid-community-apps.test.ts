import * as fs from "node:fs"

import { describe, expect, it } from "vitest"

const packageVersion = JSON.parse(fs.readFileSync("package.json", "utf8")) as { version: string }

// One job's block of a workflow, from its name to the next job.
function workflowJob(workflow: string, name: string): string {
  const jobs = workflow.slice(workflow.indexOf("\njobs:\n"))
  const start = jobs.indexOf(`\n  ${name}:\n`)
  expect(start).toBeGreaterThan(0)
  const next = jobs.slice(start + 1).search(/\n {2}[a-z-]+:\n/)
  return next < 0 ? jobs.slice(start) : jobs.slice(start, start + 1 + next)
}

describe("Ouro Butler Community Apps release", () => {
  it("builds and loads SQLite against the image libc instead of trusting an incompatible prebuild", () => {
    const dockerfile = fs.readFileSync("deploy/unraid/Dockerfile", "utf8")
    expect(dockerfile).toContain("npm run build-release --prefix node_modules/better-sqlite3")
    expect(dockerfile).toContain('node_modules/better-sqlite3/prebuilds/linux-$(node -p process.arch).node')
    expect(dockerfile).toContain("SELECT 1 AS ready")
    expect(dockerfile).toContain("rm -rf node_modules/better-sqlite3/build")
    const workflow = fs.readFileSync(".github/workflows/coverage.yml", "utf8")
    expect(workflow).toContain('require("/opt/ouro/node_modules/better-sqlite3")')
    expect(workflow).toContain("SELECT 1 AS ready")
  })

  it("serializes the builds and tags without cancelling one, while each run waits for npm on its own", () => {
    const workflow = fs.readFileSync(".github/workflows/container-publish.yml", "utf8")
    // A run whose npm publish failed waits out its own timeout; a workflow-wide group would hold every later image.
    expect(workflow).not.toMatch(/^concurrency:/m)
    const build = workflowJob(workflow, "build")
    expect(build).toContain("group: container-publish-build-${{ matrix.arch }}-${{ github.repository }}")
    const publish = workflowJob(workflow, "publish")
    expect(publish).toContain("group: container-publish-tag-${{ github.repository }}")
    for (const job of [build, publish]) {
      expect(job).toContain("cancel-in-progress: false")
      expect(job).toContain("queue: max")
    }
    expect(workflowJob(workflow, "npm-release")).not.toContain("concurrency:")
  })

  it("rebuilds an image by hand only on main, from the commit npm published its version from", () => {
    const workflow = fs.readFileSync(".github/workflows/container-publish.yml", "utf8")
    const dispatch = workflow.slice(workflow.indexOf('if [ "$GITHUB_EVENT_NAME" = workflow_dispatch ]; then'), workflow.indexOf("          else\n"))
    expect(dispatch).toContain('if [ "$GITHUB_REF" != refs/heads/main ]; then')
    expect(dispatch).toContain("PLAN=$(node scripts/release-version.cjs dispatch)")
    // A manual run, like a push, writes the changelog npm published for the version, so it plans nothing itself.
    expect(workflowJob(workflow, "build")).not.toContain("BEFORE:")
  })

  it("builds and tags the image under the version npm published from this commit, once it has", () => {
    const workflow = fs.readFileSync(".github/workflows/container-publish.yml", "utf8")
    const wait = workflowJob(workflow, "npm-release")
    expect(wait).toContain("needs: plan")
    expect(wait).toContain("if: needs.plan.outputs.release == 'true'")
    expect(wait).toContain('node scripts/release-version.cjs wait-published | tee -a "$GITHUB_OUTPUT"')
    expect(wait).toContain("version: ${{ steps.npm.outputs.version }}")
    // The wait covers the npm job's own run (coverage gate, then publish).
    expect(Number(/timeout-minutes: (\d+)/.exec(wait)?.[1])).toBeGreaterThanOrEqual(95)
    expect(wait).toContain("RELEASE_WAIT_SECONDS: 5400")

    const build = workflowJob(workflow, "build")
    expect(build).toMatch(/needs:\n {6}- plan\n {6}- npm-release\n/)
    expect(build).toContain('PACKAGE_VERSION="${{ needs.npm-release.outputs.version }}"')
    // The image carries the changelog npm published for that version, so the package, the image and the GitHub
    // release never differ.
    expect(build).toContain('release-version.cjs apply --version "$PACKAGE_VERSION" --npm-changelog')
    expect(build).not.toContain("needs.plan.outputs.version")
    const publish = workflowJob(workflow, "publish")
    expect(publish).toContain("- npm-release")
    expect(publish).toContain('PACKAGE_VERSION="${{ needs.npm-release.outputs.version }}"')
    expect(publish).not.toContain("needs.plan.outputs.version")
  })

  it("publishes the required repository profile from canonical project metadata", () => {
    const profile = fs.readFileSync("ca_profile.xml", "utf8")
    const profileBody = profile.match(/<Profile>([\s\S]*?)<\/Profile>/u)?.[1].trim()

    expect(profile).toContain("<CommunityApplications>")
    expect(profileBody).toBeTruthy()
    expect(profile).toContain("https://raw.githubusercontent.com/ourostack/ouroboros/main/assets/ouroboros.png")
    expect(profile).toContain("<WebPage>https://ouroboros.bot</WebPage>")
    expect(profile).toContain("<Forum>https://github.com/ourostack/ouroboros/issues</Forum>")
  })

  it("publishes one complete versioned Community Apps template", () => {
    const template = fs.readFileSync("deploy/unraid/sanctuary.xml", "utf8")

    expect(template.match(/<Name>[^<]+<\/Name>/gu)).toEqual(["<Name>ouro-butler</Name>"])
    expect(template.match(/<Repository>[^<]+<\/Repository>/gu)).toEqual([`<Repository>ghcr.io/ourostack/ouroboros-butler:${packageVersion.version}</Repository>`])
    expect(template.match(/<Config\b/gu)).toHaveLength(6)
    expect(template).toContain('Target="/run/ouro-authority"')
    expect(template).toContain('Default="/run/ouro-authority" Mode="ro"')
    expect(template).not.toContain("sanctuary.ouro/psyche")
    // The image runs the Butler as butler; the host folders keep their sanctuary names.
    expect(template).toContain('Target="/home/ouro/AgentBundles/butler.ouro" Default="/mnt/user/appdata/ouro-butler/agent/sanctuary.ouro" Mode="rw"')
    expect(template).toContain('Target="/etc/ouro/trust/butler" Default="/mnt/user/appdata/ouro-butler/trust/sanctuary" Mode="ro"')
    expect(template).toContain('Target="/run/ouro-sync" Default="/mnt/user/appdata/ouro-butler/sync" Mode="ro"')
    expect(template).toContain("<Category>Tools:Utilities</Category>")
    expect(template).toContain("<Beta>true</Beta>")
    expect(template).toContain("<Overview>Ouro Butler")
    expect(template).toContain(`<Repository>ghcr.io/ourostack/ouroboros-butler:${packageVersion.version}</Repository>`)
    expect(template).toContain("<Registry>https://github.com/ourostack/ouroboros/pkgs/container/ouroboros-butler</Registry>")
    expect(template).toContain("<Support>https://github.com/ourostack/ouroboros/issues</Support>")
    expect(template).toContain("<Project>https://ouroboros.bot</Project>")
    // The release carries the template the release job wrote; main's copy keeps the version it was committed with.
    expect(template).toContain("<TemplateURL>https://github.com/ourostack/ouroboros/releases/latest/download/sanctuary.xml</TemplateURL>")
    expect(template).toContain("<Icon>https://raw.githubusercontent.com/ourostack/ouroboros/main/assets/ouroboros.png</Icon>")
    expect(template).not.toContain("REPLACE_WITH_EXACT_LOCAL_IMAGE_ID")
    expect(template).not.toMatch(/<Registry\s*\/>/u)
    expect(template).not.toMatch(/<Support\s*\/>/u)
    expect(template).not.toMatch(/<Project\s*\/>/u)
    expect(template).not.toMatch(/<TemplateURL\s*\/>/u)
    expect(template).not.toMatch(/<Icon\s*\/>/u)
  })

  it("activates package parity in every published Sanctuary daemon and healthcheck without changing PostArgs", () => {
    const dockerfile = fs.readFileSync("deploy/unraid/Dockerfile", "utf8")
    const template = fs.readFileSync("deploy/unraid/sanctuary.xml", "utf8")
    const entrypoint = dockerfile.match(/^ENTRYPOINT (.+)$/mu)?.[1]
    const healthcheck = dockerfile.match(/^HEALTHCHECK (.+)$/mu)?.[1]

    expect(entrypoint).toBe('["node","/opt/ouro/dist/heart/daemon/daemon-entry.js","--package-managed-agent","butler"]')
    expect(healthcheck).toContain('CMD ["node","/opt/ouro/dist/heart/daemon/container-healthcheck.js","--agent","butler","--package-managed-agent","butler"]')
    expect(entrypoint?.match(/--package-managed-agent/gu)).toHaveLength(1)
    expect(healthcheck?.match(/--package-managed-agent/gu)).toHaveLength(1)
    expect(template.match(/<PostArgs\s*\/>/gu)).toHaveLength(1)
    expect(template).not.toMatch(/<PostArgs>[^<]+<\/PostArgs>/u)
    expect(JSON.parse(fs.readFileSync("package.json", "utf8")).scripts.daemon).not.toContain("--package-managed-agent")
  })

  it("mounts the root-owned privileged event spool read-only without adding secrets", () => {
    const template = fs.readFileSync("deploy/unraid/sanctuary.xml", "utf8")

    expect(template).toContain('Target="/run/ouro-events"')
    expect(template).toContain('Default="/boot/config/custom/ouro-events/spool"')
    expect(template).toContain('Mode="ro"')
    expect(template).not.toMatch(/TELEGRAM_BOT_TOKEN|MINIMAX_API_KEY|API_KEY|PASSWORD/u)
  })

  it("builds the scheduler for both published image architectures", () => {
    const dockerfile = fs.readFileSync("deploy/unraid/Dockerfile", "utf8")

    expect(dockerfile).toContain('LABEL org.opencontainers.image.source="https://github.com/ourostack/ouroboros"')
    expect(dockerfile).toContain("ARG TARGETARCH")
    expect(dockerfile).toContain("supercronic-linux-${TARGETARCH}")
    expect(dockerfile).toContain("5adff01c5a797663948e656d2b61d10932369ee437eb5cb54fa872b2960f222b")
    expect(dockerfile).toContain("c0576a8eb092e3f79108ed0a2155a25c7766af78456e5a6070e54757ef513bfe")
    expect(dockerfile).not.toContain("supercronic-linux-amd64 \\")
  })

  it("publishes one immutable public multi-architecture image per release version", () => {
    const workflow = fs.readFileSync(".github/workflows/container-publish.yml", "utf8")

    expect(workflow).toContain("packages: write")
    expect(workflow).toContain("platform: linux/amd64")
    expect(workflow).toContain("platform: linux/arm64")
    expect(workflow).toContain("runner: ubuntu-24.04-arm")
    expect(workflow).toContain("docker buildx imagetools create")
    expect(workflow).toContain("push-by-digest=true")
    expect(workflow).not.toContain("setup-qemu-action")
    expect(workflow).toContain("ghcr.io/ourostack/ouroboros-butler")
    expect(workflow).toContain("deploy/unraid/Dockerfile")
    expect(workflow).toContain('scripts/container-image-release-gate.sh "$VERSION_IMAGE" "$SHA_IMAGE"')
    expect(workflow).toContain("steps.release-gate.outputs.publish == 'true'")
    expect(workflow).toContain("Verify exact immutable references")
    expect(workflow).toContain("Verify anonymous immutable references")
    expect(workflow).toContain("provenance: mode=max")
    expect(workflow).toContain("sbom: true")
    const attestationCalls = [...workflow.matchAll(/verify_exact_attestations "\$EXACT_IMAGE"/gu)].map((match) => match.index)
    const logoutIndex = workflow.indexOf("docker logout ghcr.io")
    expect(attestationCalls).toHaveLength(2)
    expect(attestationCalls[0]).toBeLessThan(logoutIndex)
    expect(attestationCalls[1]).toBeGreaterThan(logoutIndex)
    expect(workflow).toContain('EXACT_IMAGE="$VERSION_IMAGE@${{ steps.exact-references.outputs.digest }}"')
    expect(workflow).toContain("--format '{{json .Provenance}}'")
    expect(workflow).toContain("--format '{{json .SBOM}}'")
    expect(workflow).toContain('["linux/amd64", "linux/arm64"]')
    expect(workflow).toContain("slsa?.buildDefinition?.buildType")
    expect(workflow).toContain("slsa?.runDetails?.builder?.id")
    expect(workflow).toContain("slsa?.runDetails?.metadata")
    expect(workflow).not.toContain("slsa?.builder || !slsa?.invocation || !slsa?.metadata")
    expect(workflow).toContain("gh api /orgs/ourostack/packages/container/ouroboros-butler --jq .visibility")
    expect(workflow).toContain("docker logout ghcr.io")
    const publishIndex = workflow.indexOf("uses: docker/build-push-action@v6")
    const visibilityVerificationIndex = workflow.indexOf("VISIBILITY=$(gh api /orgs/ourostack/packages/container/ouroboros-butler --jq .visibility)")
    const anonymousVerificationIndex = workflow.indexOf("docker logout ghcr.io")
    expect(workflow).not.toContain("--method PATCH")
    expect(workflow).not.toContain("visibility=public")
    expect(visibilityVerificationIndex).toBeGreaterThan(publishIndex)
    expect(anonymousVerificationIndex).toBeGreaterThan(visibilityVerificationIndex)
  })

  it("installs privileged event assets from the exact reviewed image before Butler mutation", () => {
    const runbook = fs.readFileSync("deploy/unraid/README.txt", "utf8")
    const installer = fs.readFileSync("deploy/unraid/ouro-events/install-usenet-guard.sh", "utf8")
    const defaultInstallRoot = installer.match(/^INSTALL_ROOT="([^"]+)"$/mu)?.[1]
    expect(defaultInstallRoot).toBeTruthy()
    const bootHook = `/bin/bash ${defaultInstallRoot}/ouro-events/install-usenet-guard.sh --boot --install-root ${defaultInstallRoot}`
    const update = runbook.slice(runbook.indexOf("Update:"), runbook.indexOf("\nBackup:"))
    const extractIndex = update.indexOf('docker cp "$EVENT_ASSET_CONTAINER:/opt/ouro/deploy/unraid/ouro-events/." "$EVENT_SCRIPT_STAGE/"')
    const templateExtractIndex = update.indexOf('docker cp "$EVENT_ASSET_CONTAINER:/opt/ouro/deploy/unraid/sanctuary.xml" "$STAGED_TEMPLATE"')
    const policyExtractIndex = update.indexOf('docker cp "$EVENT_ASSET_CONTAINER:/opt/ouro/deploy/unraid/container-runtime.json" "$STAGED_RUNTIME_POLICY"')
    const installIndex = update.indexOf('/bin/bash "$EVENT_SCRIPT_STAGE/install-usenet-guard.sh" --source-root "$EVENT_SCRIPT_STAGE"')
    const verifyIndex = update.indexOf("\n    verify_installed_usenet_guard\n")
    const repositoryStageIndex = update.indexOf('const repositories = [...source.matchAll(/<Repository>[^<]*<\\/Repository>/g)];')
    const stagedAuditIndex = update.indexOf('"$IMAGE_ID" --template /audit/sanctuary.exact-image.xml --runtime-policy /audit/container-runtime.json --expected-image "$IMAGE_ID"')
    const cleanupIndex = update.indexOf("\n    cleanup_event_asset_stage\n")
    const firstButlerStopIndex = update.indexOf("docker stop ouro-butler")
    const firstButlerCreateIndex = update.indexOf('create_sanctuary_container "$IMAGE_ID"')

    expect(update).toContain('docker create --pull=never --network none --read-only --entrypoint /bin/false "$IMAGE_ID"')
    expect(update).toContain('test "$(docker inspect --format \'{{.Image}}\' "$EVENT_ASSET_CONTAINER")" = "$IMAGE_ID"')
    expect(update).toContain("EXPECTED_EVENT_ASSETS=")
    expect(update).toContain("usenet-health.sh")
    expect(update).toContain("install-usenet-guard.sh")
    expect(update).toContain(`    ${bootHook}\n`)
    expect(update).toContain(`grep -Fxc '${bootHook}' /boot/config/go`)
    expect(update).toContain(`grep -Fxc '(crontab -l 2>/dev/null | grep -v usenet_health; echo "*/15 * * * * /bin/bash /boot/config/custom/usenet_health.sh") | crontab -' /boot/config/go`)
    expect(update).toContain("/bin/bash /boot/config/custom/usenet_health.sh # ouro:usenet-health")
    expect(update).toContain("INSTALLED_LEGACY_GUARD_COUNT")
    expect(update).toContain("grep -Fc '/bin/bash /boot/config/custom/usenet_health.sh'")
    expect(update).toContain("findmnt -n -o FSTYPE --target /boot/config/custom/ouro-events/spool")
    expect(update).toContain("nodev nosuid noexec")
    expect(update).not.toContain("cp deploy/unraid/ouro-events")
    expect(update).not.toContain("REPLACE_WITH_EXACT_LOCAL_IMAGE_ID")
    expect(runbook).not.toMatch(/^\s+\/boot\/config\/custom\/ouro-events\/[^ ]+\.sh(?:\s|$)/gmu)
    expect(extractIndex).toBeGreaterThan(0)
    expect(templateExtractIndex).toBeGreaterThan(extractIndex)
    expect(policyExtractIndex).toBeGreaterThan(templateExtractIndex)
    expect(repositoryStageIndex).toBeGreaterThan(policyExtractIndex)
    expect(stagedAuditIndex).toBeGreaterThan(repositoryStageIndex)
    expect(installIndex).toBeGreaterThan(stagedAuditIndex)
    expect(verifyIndex).toBeGreaterThan(installIndex)
    expect(cleanupIndex).toBeGreaterThan(verifyIndex)
    expect(firstButlerStopIndex).toBeGreaterThan(verifyIndex)
    expect(firstButlerCreateIndex).toBeGreaterThan(verifyIndex)
  })

  it("keeps DockerMan registration inside the reviewed update transaction", () => {
    const runbook = fs.readFileSync("deploy/unraid/README.txt", "utf8")
    const update = runbook.slice(runbook.indexOf("Update:"), runbook.indexOf("\nBackup:"))

    expect(update).toContain("/boot/config/plugins/dockerMan/templates-user/my-ouro-butler.xml")
    expect(update).toContain("/boot/config/custom/ouro-butler/docker-man-template-transaction.json")
    expect(update).toContain("docker-man-template-transaction.mjs")
    expect(update).toContain('docker cp "$EVENT_ASSET_CONTAINER:/opt/ouro/." "$STAGED_PACKAGE_ROOT/"')
    expect(update).toContain('STAGED_DOCKERMAN_XML_VALIDATOR="$STAGED_PACKAGE_ROOT/deploy/unraid/docker-man-template-xml.cjs"')
    expect(update).toContain('create_sanctuary_container "$IMAGE_ID"')
    expect(update).toContain('"$VERSION_IMAGE"')
    expect(runbook).toContain('--label net.unraid.docker.managed=dockerman')
    expect(runbook).toContain('--label "net.unraid.docker.icon=https://raw.githubusercontent.com/ourostack/ouroboros/main/assets/ouroboros.png"')
    expect(runbook).toContain('verify_dockerman_and_community_apps "$FINAL_PROOF_VERSION_IMAGE" "$FINAL_INSTALL_PATH"')
    expect(update).toContain("write_dockerman_final_proof")
    expect(update).toContain("recover_dockerman_template_transaction")
    expect(update.indexOf("recover_dockerman_template_transaction")).toBeLessThan(update.indexOf("recover_pending_sanctuary_bundle_migration"))
    expect(update).toContain("Docker tab Update, Force Update, Edit/Apply, Update All, and CA Action Centre updates remain visible but are unsupported")
    expect(update).toContain("Visibility, start, stop, and autostart remain supported")
    expect(update).not.toContain("update_container")
  })

  it("proves Community Apps recognition through the active inline or delegated implementation", () => {
    const runbook = fs.readFileSync("deploy/unraid/README.txt", "utf8")

    expect(runbook).toContain('$communityAppsEntryPath = "/usr/local/emhttp/plugins/community.applications/include/exec.php";')
    expect(runbook).toContain('$communityAppsHelperPath = "/usr/local/emhttp/plugins/community.applications/include/previous_apps_helpers.php";')
    expect(runbook).toContain('$communityAppsDependencies = ["/usr/local/emhttp/plugins/community.applications/include/paths.php", "/usr/local/emhttp/plugins/community.applications/include/plugin_identity.php", "/usr/local/emhttp/plugins/community.applications/include/helpers.php"];')
    expect(runbook).toContain("php_strip_whitespace($path)")
    expect(runbook).toContain("(fileperms($path) & 0022) !== 0")
    expect(runbook).toContain('proc_open(["/usr/bin/php", "-l", $path]')
    expect(runbook).toContain("$entrySource = $readActivePhp($communityAppsEntryPath)")
    expect(runbook).toContain('hash("sha256", $inlineBody) === "1914b9c6b8910b7bb116dad48fe76d4790a069becbf0d68b3822ee3df7f22b1c"')
    expect(runbook).toContain('hash("sha256", $delegatedBody) === "16b52cd87cc3f74915bf172f8a6eb46f981529208766916d4aeedf4b3344a3a4"')
    expect(runbook).toContain('"previous-apps-inline-v1"')
    expect(runbook).toContain('"previous-apps-helper-v1"')
    expect(runbook).toContain('"PreviousAppsHelpers::collectDockerApplications"')
    expect(runbook).toContain("PreviousAppsHelpers::collectDockerApplications(true, \"true\", \"docker\"")
    expect(runbook).toContain("foreach ($communityAppsDependencies as $dependencyPath) $readActivePhp($dependencyPath);")
    expect(runbook).toContain('"entryPath" => $communityAppsEntryPath')
    expect(runbook).toContain('"entryFunction" => "previous_apps"')
    expect(runbook).toContain('"implementationPath" => $communityAppsImplementationPath')
    expect(runbook).toContain('"implementationSymbol" => $communityAppsImplementationSymbol')
    expect(runbook).not.toContain("token_get_all")
    expect(runbook).not.toContain("$containsEvery")
    expect(runbook).not.toContain('$communityAppsSource = file_get_contents($communityAppsSourcePath)')
    const programStart = runbook.indexOf("timeout -s KILL 20 /usr/bin/php -r '\n", runbook.indexOf("verify_dockerman_and_community_apps()"))
    const programEnd = runbook.indexOf("\n      ' \"$VERIFY_VERSION_IMAGE\"", programStart)
    const program = runbook.slice(programStart, programEnd)
    expect(programStart).toBeGreaterThan(-1)
    expect(programEnd).toBeGreaterThan(programStart)
    expect(program.match(/'/gu)).toHaveLength(1)
  })

  it("audits and installs original version-tagged bytes separately from the transient exact-ID copy", () => {
    const runbook = fs.readFileSync("deploy/unraid/README.txt", "utf8")
    const releaseGate = fs.readFileSync("scripts/container-image-release-gate.sh", "utf8")
    const update = runbook.slice(runbook.indexOf("Update:"), runbook.indexOf("\nBackup:"))
    const persistentAudit = update.indexOf("--persistent-template /audit/sanctuary.xml")
    const transientCopy = update.indexOf('const [sourcePath, destinationPath, imageId] = process.argv.slice(1);')
    const transientAudit = update.indexOf("--template /audit/sanctuary.exact-image.xml")
    const templateInstall = update.indexOf("prepare --source-template \"$STAGED_TEMPLATE\"")

    expect(persistentAudit).toBeGreaterThan(-1)
    expect(transientCopy).toBeGreaterThan(persistentAudit)
    expect(transientAudit).toBeGreaterThan(transientCopy)
    expect(templateInstall).toBeGreaterThan(transientAudit)
    expect(update).toContain('--expected-image-reference "$VERSION_IMAGE"')
    expect(update).toContain('--expected-image "$IMAGE_ID"')
    expect(update).toContain('test "$(docker image inspect --format \'{{.Id}}\' \"$VERSION_IMAGE\")" = "$IMAGE_ID"')
    expect(runbook.match(/inspect_registry_manifest_digest "\$VERSION_IMAGE"/gu)).toHaveLength(2)
    expect(update.match(/inspect_registry_manifest_digest "\$VERSION_IMAGE"/gu)).toHaveLength(2)
    expect(runbook).not.toContain("{{.Manifest.Digest}}")
    expect(releaseGate).not.toContain("{{.Manifest.Digest}}")
    expect(update).not.toContain('validate_exact_image_id "$MANIFEST_DIGEST"')
    expect(update).not.toContain('fs.writeFileSync(templatePath, staged)')
  })

  it("stages guard scripts as executable while verifying their vfat-installed Unraid modes", () => {
    const installer = fs.readFileSync("deploy/unraid/ouro-events/install-usenet-guard.sh", "utf8")
    const runbook = fs.readFileSync("deploy/unraid/README.txt", "utf8")
    const defaultInstallRoot = installer.match(/^INSTALL_ROOT="([^"]+)"$/mu)?.[1]
    const targetNames = installer.match(/^ASSET_NAMES=\(([^)]+)\)$/mu)?.[1].split(/\s+/u) ?? []
    const verifiedModes = [...runbook.matchAll(/stat -c '%u:%g:%a' \/boot\/config\/custom\/(?:ouro-events\/)?(?:usenet_health\.sh|bootstrap-spool\.sh|emit-event\.mjs|emit-usenet-event\.sh|install-usenet-guard\.sh)\)" = ([0-9:]+)/gu)].map((match) => match[1])

    expect(targetNames).toEqual(["usenet-health.sh", "bootstrap-spool.sh", "emit-event.mjs", "emit-usenet-event.sh", "install-usenet-guard.sh"])
    expect(installer).toContain('atomic_install "$stage/${ASSET_NAMES[$index]}" "${TARGET_PATHS[$index]}" 0700')
    expect(installer).not.toMatch(/TARGET_PATHS=.*(?:credential|secret|token|\.ini)/iu)
    expect(runbook).toContain(`test "$(findmnt -n -o FSTYPE --target ${defaultInstallRoot})" = vfat`)
    expect(verifiedModes).toEqual(Array(5).fill("0:0:600"))
  })

  it("documents the exact two read-write and three read-only gateway production mounts, with no separate psyche mount", () => {
    const runbook = fs.readFileSync("deploy/unraid/README.txt", "utf8")

    expect(runbook).toContain("mounts the runtime and sanctuary.ouro bundle read-write, plus the privileged event spool read-only")
    expect(runbook).toContain("appends /run/ouro-authority -> /run/ouro-authority, readonly, rprivate, and the operator trust mount")
    expect(runbook).not.toContain("dst=/home/ouro/AgentBundles/sanctuary.ouro/psyche")
    expect(runbook).not.toContain("and the psyche mount (<bundle>/psyche")
    expect(runbook).toContain("authority-activate starts the exact five-mount target")
    expect(runbook).toContain("recreate the resident once by hand with the five-mount create")
    expect(runbook.match(/six-mount/gu)).toEqual(["six-mount"])
    expect(runbook).toContain("every audit still accepts that six-mount shape")
    expect(runbook).not.toContain("SAB configuration read-only")
    expect(runbook).not.toContain("SAB readiness")
    expect(runbook).not.toContain("Confirm Config.Image equals the exact reviewed local image ID")
    expect(runbook).toContain("Confirm `Config.Image` equals the canonical package-version tag and `.Image` equals the exact reviewed local image ID.")
  })

  it("checks the installed template's URL against the release URL and main's older one", () => {
    const runbook = fs.readFileSync("deploy/unraid/README.txt", "utf8")
    expect(runbook).toContain('$expectedUrls = ["https://github.com/ourostack/ouroboros/releases/latest/download/sanctuary.xml", "https://github.com/ourostack/butler/releases/latest/download/sanctuary.xml", "https://raw.githubusercontent.com/ourostack/ouroboros/main/deploy/unraid/sanctuary.xml"];')
    expect(runbook).toContain("!in_array((string)$xml->TemplateURL, $expectedUrls, true)")
    expect(runbook).not.toContain("$expectedUrl =")
  })
})
