# Security Policy

## Reporting a Vulnerability

**Do not open a public GitHub issue for security vulnerabilities.**

Report security issues privately using GitHub Security Advisories for this repository:

- **Report privately:** <https://github.com/ourostack/ouroboros/security/advisories/new>

Please include:

- Affected component (`engine/` Rust v2 crate or sense, `src/` v1 runtime, `engine/apps/` companion, `plugins/`, or release packaging)
- Steps to reproduce or a minimal proof of concept
- Impact assessment and any suggested remediation

We aim to acknowledge reports within 48 hours and coordinate a fix and disclosure timeline with the reporter.

## Security Architecture

Ouroboros is built to give personal and coding agents real capability while keeping trust boundaries, secrets, and consequential actions enforced in code — not in prompt prose.

### Credentials & Secret Custody

- **One vault per agent:** Raw provider, sense, integration, and tool credentials live only in the owning agent's Bitwarden/Vaultwarden vault (`providers/<provider>`, `runtime/config`, `runtime/machines/<machine-id>/config`, and freeform vault items). There is no machine-wide secret pool and no raw secrets in `.ouro` bundles or git sync.
- **OS-native unlock & memory-only cache:** Unlock material is stored in macOS Keychain, Windows DPAPI / Credential Locker, or Linux Secret Service (plaintext fallback only by explicit human choice with non-echoing confirmation and strength checks). Credentials stay in process memory and are never written to an on-disk credential cache.
- **Automatic secret redaction:** `ouro-core::redact` scrubs logs, flight-recorder frames, telemetry, errors, hooks, and outbound notices across 17 structured token classes plus exact/substring matches against every live value in the agent's in-memory vault cache.

### Process Confinement & Sandbox Isolation (`ouro-sandbox`)

- A Family-trust turn (the owner, their family, and the habits and scheduled tasks that carry their trust) acts as the owner: its shell, file tools and attachments reach whatever the owner's own terminal can, including the keychain and the network. This includes turns that read web pages or mail, so give a habit that handles untrusted content `trust: friend`.
- Every other turn can read but not write what in the agent's bundle acts for the owner: habits, hooks, friends' trust, `agent.json`, psyche, skills, plugins, Git's own files and the runtime's state.
- Shell commands in every other turn execute inside native OS sandboxes:
  - **macOS:** Seatbelt profiles (`sandbox-exec`) restricting reads, writes, and network egress.
  - **Linux:** Landlock LSM + `seccomp-bpf` syscall filtering.
  - **Windows:** [foreground commands](engine/README.md#windows-shell-below-family-trust) run in a per-copy AppContainer without network capabilities or access to bundle contents. The shell refuses if the account's profile or the non-inheriting bundle entry is missing, so until the owner sets it up these commands are refused. A Job Object ends the process tree. Confined background jobs are refused. Everyone below Family trust shares the profile's temporary folder, so a file one person's command leaves there can be read or changed by another person's command. On macOS and Linux each guest chat has its own: guests in the same chat share it, and commands from other guest chats can't reach it. On every system the agent's own work, the owner and their family can reach what a guest leaves there.
  - **Fail-closed probing:** `ouro-sandbox` probes what the host can actually enforce with live canary checks, at startup on macOS and Linux and when a command needs it on Windows, and returns a typed `SandboxUnavailable` error rather than silently downgrading. The crate can also use a verified OCI container, but the daemon has no setting for one yet.

### Trust Boundaries, Approvals & Consent

- **Host-owned transport trust ceilings:** In Sense Protocol v1, plugins report `(transport, sender_external_id)` only as evidence and can never assert friend identity or elevate trust. Effective trust is always `min(friend_trust, host_transport_ceiling)` (for example, unauthenticated PSTN caller ID is capped below `friend`).
- **Digest-bound approvals:** Consequential actions compute a `SHA-256` digest over canonical arguments, bundle, session, and a single-use CSPRNG nonce. Any argument mutation, replay, or expiry fails closed.
- **Person-only refusals:** Actions classified as `person-only` under Ouro Actions (such as bundle migration or irreversible payment steps) refuse agent execution with a typed `person-only` refusal.
- **Loopback-only Control API:** `ouro-daemon`'s HTTP/WebSocket Control API binds strictly to `127.0.0.1`, enforces constant-time bearer-token authentication, and validates loopback `Host` and `Origin` headers to prevent cross-site WebSocket hijacking.
- **Zero embedded cleartext SMTP in v2:** `sense-mail` uses the canonical `ouro-work-substrate` RSA-OAEP (SHA-256) + AES-256-GCM contract with fail-closed auth quarantine and removes v1's embedded cleartext SMTP listener completely.
- **Signed A2A:** `sense-a2a` uses `did:key` Ed25519 signatures, ephemeral X25519 + XChaCha20-Poly1305 sealing, restart-safe replay seen-ledgers, and OS keychain/vault key custody.

### Supply Chain & Code Safety

- **Rust v2 workspace invariants:** `unsafe_code = "forbid"` workspace-wide, zero `unwrap()`/`expect()`/`panic!()` in non-test production code, acyclic crate DAG verified in CI (`engine/tools/check-dag.py`), and `crates.io`-only `engine/Cargo.lock`.
- **Pinned Agent Plugins 1.0:** Plugin and skill installs require exact 40-character commit SHAs and 64-character `ouro-plugin-tree/1` SHA-256 tree digests; mutable branch refs (`main`, `master`, `HEAD`, `latest`) are rejected.
- **Release provenance:** Tagged releases ship with `SHA256SUMS.txt` and GitHub SLSA build provenance attestations (`actions/attest-build-provenance`).
