const fs = require("node:fs");
const path = require("node:path");
const { spawn } = require("node:child_process");
const [pkg, mode] = process.argv.slice(2);
const version = JSON.parse(fs.readFileSync(path.join(pkg, "package.json"), "utf8")).version;
const allowed = new Set(["HOME", "USERPROFILE", "PATH", "SystemRoot", "TEMP", "TMP", "TMPDIR", "OURO_VAULT_UNLOCK_STORE", "RUNNER_TEMP"]);
for (const key of Object.keys(process.env)) if (!allowed.has(key)) delete process.env[key];
const identity = require(path.join(pkg, "dist/heart/identity.js"));
identity.setAgentName("pip");

async function seed(variant) {
  const { getCredentialStore } = require(path.join(pkg, "dist/repertoire/credential-access.js"));
  const { createProviderCredentialRecord, parseProviderCredentialRecord } = require(path.join(pkg, "dist/heart/provider-credentials.js"));
  const candidates = [
    { provider: "anthropic", credentials: variant === "sign-in" ? { setupToken: "sk-ant-oat01-" + "a".repeat(90) } : { apiKey: "SYNTHETIC_ANTHROPIC_KEY" }, config: variant === "proxy" ? { baseUrl: "https://proxy.example.invalid" } : {} },
    { provider: "minimax", credentials: { apiKey: "SYNTHETIC_MINIMAX_KEY" }, config: {} },
    { provider: "openai-codex", credentials: { apiKey: "SYNTHETIC_OPENAI_KEY", oauthAccessToken: "SYNTHETIC_SIGN_IN", refreshToken: "SYNTHETIC_REFRESH", expiresAt: 1893456000000 }, config: {} },
    { provider: "github-copilot", credentials: { githubToken: "SYNTHETIC_COPILOT_TOKEN", baseUrl: "https://copilot.example.invalid" }, config: { baseUrl: "https://copilot.example.invalid" } },
    { provider: "azure", credentials: { apiKey: "SYNTHETIC_AZURE_KEY" }, config: { endpoint: "https://azure.example.invalid", deployment: "synthetic" } },
  ];
  for (const candidate of candidates) {
    const record = createProviderCredentialRecord({ ...candidate, provenance: { source: "manual" } });
    const password = JSON.stringify({ schemaVersion: 1, kind: "provider-credential", ...record });
    parseProviderCredentialRecord(password, candidate.provider);
    await getCredentialStore("pip").store("providers/" + candidate.provider, { username: candidate.provider, password });
  }
  const { discoverInstalledAgentCredentials } = require(path.join(pkg, "dist/heart/daemon/provider-discovery.js"));
  const discovered = await discoverInstalledAgentCredentials(["pip"]);
  console.log(JSON.stringify({ discoveredProviders: discovered.map((candidate) => candidate.provider) }));
  if (discovered.length !== candidates.length) throw new Error("The guide cannot see all five saved fixture credentials");
}

async function menu(forV2) {
  const original = globalThis.fetch;
  globalThis.fetch = (input, init) => {
    const url = String(input?.url ?? input);
    if (!url.startsWith("http://localhost:8222/")) throw new Error("No non-local provider calls are allowed in this comparison");
    return original(input, init);
  };
  const { defaultRunSerpentGuide } = require(path.join(pkg, "dist/heart/daemon/cli-defaults.js"));
  const result = await defaultRunSerpentGuide(forV2 ? { keep: async () => { throw new Error("This menu-only comparison must not adopt an agent"); } } : undefined);
  console.log(JSON.stringify({ version, forV2, cancelled: result === null }));
}

async function main() {
  if (mode === "menu-v2" || mode === "menu-v1") return menu(mode === "menu-v2" ? { source: "release-comparison" } : undefined);
  for (const variant of ["proxy", "direct", "sign-in"]) {
    await seed(variant);
    for (const kind of ["v2", "v1"]) {
      console.log(JSON.stringify({ version, variant, kind }));
      await new Promise((resolve, reject) => {
        const child = spawn(process.execPath, [__filename, pkg, "menu-" + kind], { env: process.env, stdio: ["pipe", "pipe", "pipe"] });
        let output = "", replied = false;
        const timer = setTimeout(() => { child.kill(); reject(new Error("Guide menu did not finish")); }, 30000);
        child.stdout.on("data", (chunk) => {
          output += chunk;
          if (!replied && /use one of these\?|provider \(/i.test(output)) {
            replied = true;
            child.stdin.write("q\n");
          }
        });
        child.stderr.on("data", (chunk) => { output += chunk; });
        child.on("error", reject);
        child.on("close", (code) => {
          clearTimeout(timer);
          console.log(output);
          if (code !== 0 || !replied) reject(new Error("Guide menu failed"));
          else resolve();
        });
      });
    }
  }
}

main().then(() => process.exit(0), (error) => { console.error(String(error)); process.exit(1); });
