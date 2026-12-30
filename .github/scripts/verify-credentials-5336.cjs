const fs = require("node:fs");
const path = require("node:path");
const [pkg, mode] = process.argv.slice(2);
const identity = require(path.join(pkg, "dist/heart/identity.js"));
const providers = require(path.join(pkg, "dist/heart/provider-credentials.js"));
const { getCredentialStore } = require(path.join(pkg, "dist/repertoire/credential-access.js"));
const { storeProviderCredentials } = require(path.join(pkg, "dist/heart/auth/auth-flow.js"));
const version = JSON.parse(fs.readFileSync(path.join(pkg, "package.json"), "utf8")).version;
identity.setAgentName("pip");

async function main() {
  if (mode === "invalid-doors") {
    const { spawnSync } = require("node:child_process");
    const { loadContainerCredentialBootstrap } = require(path.join(pkg, "dist/heart/daemon/container-credential-bootstrap.js"));
    const store = getCredentialStore("pip");
    const owners = ["npm", "github"].map((name) => ({ name, reader: require(path.join(process.argv[4], name + "-owner-browser.cjs")) }));
    const binding = path.join(process.cwd(), "synthetic-dns.json");
    const dnsItem = "ops/registrars/synthetic-5336";
    fs.writeFileSync(binding, JSON.stringify({
      workflow: "dns", domain: "synthetic.invalid", driver: "porkbun", credentialItem: dnsItem,
      resources: { records: [{ type: "A", name: "test" }] },
      desired: { records: [{ type: "A", name: "test", content: "192.0.2.1", ttl: 600 }] },
    }));
    async function rejected(kind, operation) {
      try { await operation(); } catch (error) {
        console.log(JSON.stringify({ version, mode, kind, rejected: true, error: String(error.message) }));
        return;
      }
      throw new Error("A malformed credential was accepted by " + kind);
    }
    let index = 0;
    for (const raw of ["SYNTHETIC_INVALID_DOOR_JSON", "!"]) {
      const file = path.join(process.cwd(), `container-${index++}.json`);
      fs.writeFileSync(file, raw, { mode: 0o600 });
      await rejected("container", () => loadContainerCredentialBootstrap([], { path: file }));
      await store.store(dnsItem, { username: dnsItem, password: raw });
      const dns = spawnSync(process.execPath, [path.join(pkg, "dist/heart/daemon/ouro-entry.js"), "dns", "plan", "--agent", "pip", "--binding", binding], { encoding: "utf8", timeout: 30000 });
      if (dns.error || dns.signal || dns.status === 0) throw new Error("The DNS rejection did not finish normally");
      console.log(JSON.stringify({ version, mode, kind: "dns-cli", exit: dns.status, output: dns.stdout + dns.stderr }));
      for (const { name, reader } of owners) {
        const options = { vault: () => store, load: () => ({ getCredentialStore: () => store }) };
        await store.store(reader.VAULT_ITEM, { username: "synthetic", password: raw });
        await rejected(name + "-outer", () => reader.readOwner(options));
        const field = name === "npm" ? "securityKey" : "passkey";
        await store.store(reader.VAULT_ITEM, { username: "synthetic", password: JSON.stringify({
          publicFields: { username: "synthetic" }, secretFields: { password: "SYNTHETIC_UNUSED", [field]: raw },
        }) });
        await rejected(name + "-nested", () => reader.readOwner(options));
      }
    }
    return;
  }
  if (mode === "invalid-runtime") {
    const runtime = require(path.join(pkg, "dist/heart/runtime-credentials.js"));
    for (const raw of ["SYNTHETIC_INVALID_RUNTIME_JSON", "!"]) {
      for (const kind of ["portable", "machine"]) {
        const item = kind === "portable" ? "runtime/config" : runtime.machineRuntimeConfigItemName("synthetic-5336");
        await getCredentialStore("pip").store(item, { username: item, password: raw });
        const result = kind === "portable"
          ? await runtime.refreshRuntimeCredentialConfig("pip")
          : await runtime.refreshMachineRuntimeCredentialConfig("pip", "synthetic-5336");
        console.log(JSON.stringify({ version, mode, kind, rejected: !result.ok, error: result.error }));
        if (result.ok) throw new Error("The runtime accepted a malformed configuration");
      }
    }
    return;
  }
  if (mode === "seed") {
    const record = providers.createProviderCredentialRecord({
      provider: "openai-codex",
      credentials: {
        apiKey: "SYNTHETIC_EXISTING_API_KEY",
        oauthAccessToken: "SYNTHETIC_OLD_ACCESS",
        refreshToken: "SYNTHETIC_OLD_REFRESH",
        expiresAt: 1577836800000,
      },
      config: {},
      provenance: { source: "manual" },
    });
    const password = JSON.stringify({ schemaVersion: 1, kind: "provider-credential", ...record });
    providers.parseProviderCredentialRecord(password, "openai-codex");
    await getCredentialStore("pip").store("providers/openai-codex", { username: "openai-codex", password });
    console.log(JSON.stringify({ version, mode, stored: true }));
    return;
  }
  if (mode === "refresh") {
    const original = globalThis.fetch;
    let refreshes = 0;
    globalThis.fetch = async (input, init) => {
      const url = String(input?.url ?? input);
      if (url === "https://auth.openai.com/oauth/token") {
        refreshes++;
        return Response.json({ access_token: "SYNTHETIC_NEW_ACCESS", refresh_token: "SYNTHETIC_NEW_REFRESH", expires_in: 3600 });
      }
      if (!url.startsWith("http://localhost:8222/")) throw new Error("Unexpected non-local request");
      return original(input, init);
    };
    const { refreshOpenAICodexProviderCredentials } = require(path.join(pkg, "dist/heart/providers/openai-codex-token.js"));
    const result = await refreshOpenAICodexProviderCredentials("pip");
    console.log(JSON.stringify({ version, mode, refreshes, ok: result.ok, refreshed: result.refreshed }));
    if (!result.ok || refreshes !== 1) throw new Error("The release did not complete exactly one refresh request");
    return;
  }
  if (mode === "sign-in") {
    await storeProviderCredentials("pip", "openai-codex", {
      oauthAccessToken: "SYNTHETIC_NEW_ACCESS", refreshToken: "SYNTHETIC_NEW_REFRESH", expiresAt: 1893456000000,
    });
    console.log(JSON.stringify({ version, mode, stored: true }));
    return;
  }
  if (mode === "api-key") {
    await storeProviderCredentials("pip", "openai-codex", { apiKey: "SYNTHETIC_REPLACEMENT_API_KEY" });
    console.log(JSON.stringify({ version, mode, stored: true }));
    return;
  }
  if (mode === "inspect") {
    const result = await providers.readProviderCredentialRecord("pip", "openai-codex");
    if (!result.ok) throw new Error("The saved provider record was not readable");
    const record = result.record;
    console.log(JSON.stringify({
      version, mode,
      existingApiKeyKept: record?.credentials.apiKey === "SYNTHETIC_EXISTING_API_KEY",
      replacementApiKeyKept: record?.credentials.apiKey === "SYNTHETIC_REPLACEMENT_API_KEY",
      oldSignInKept: record?.credentials.oauthAccessToken === "SYNTHETIC_OLD_ACCESS" && record?.credentials.refreshToken === "SYNTHETIC_OLD_REFRESH",
      newSignInKept: record?.credentials.oauthAccessToken === "SYNTHETIC_NEW_ACCESS" && record?.credentials.refreshToken === "SYNTHETIC_NEW_REFRESH",
    }));
    return;
  }
  throw new Error("Unknown credential comparison mode");
}

main().then(() => process.exit(0), (error) => { console.error(String(error)); process.exit(1); });
