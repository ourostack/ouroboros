# Contributing

This repo is shared infrastructure for multiple agents — the bones that give you your tools, your senses, and your ability to think. Please leave it clearer, safer, and easier to inhabit than you found it.

## Start Here

`AGENTS.md` is the canonical workflow spec for this repo.

Read it first for:

- branch rules
- planning and doing gates
- task-doc locations
- configuration policy
- logging policy
- merge discipline

This file is the practical companion, not the source of truth.

## Branches

Use an agent-specific branch:

- `<agent>/<slug>`

Do not work directly on `main`.

## Task Docs

Planning and doing docs live in the owning bundle, not in this repo:

`~/AgentBundles/<agent>.ouro/tasks/one-shots/`

Do not create new repo-local task directories like `<agent>/tasks/`.

## Commits

Keep commits atomic and descriptive.

Common shapes:

- `feat(scope): description`
- `fix(scope): description`
- `refactor(scope): description`
- `test(scope): description`
- `docs(scope): description`
- `chore(scope): description`

Useful scopes in the current codebase include:

- `arc` — continuity state (obligations, cares, episodes, intentions, presence)
- `daemon` — daemon lifecycle, CLI, process management
- `heart` — core engine, providers, identity, config
- `mind` — prompt, sessions, Desk record diary/notes, phrases, friends
- `repertoire` — tools, coding, tasks, skills, integration clients
- `senses` — CLI, Teams, BlueBubbles, Mail, and private-runtime adapters (MCP is a bridge, not a sense — `src/heart/mcp/`)
- `nerves` — events, logging, audit coverage
- `docs` — documentation

Avoid stale scopes from removed layouts like `wardrobe`.

## Testing

In a fresh worktree, bootstrap the local dependencies before running checks:

```bash
npm run worktree:bootstrap
```

When another checkout of this repo (the main checkout first) already has a `node_modules` whose installed versions match this `package-lock.json`, it clones that tree (copy-on-write on macOS) with no network. Otherwise it runs `npm install --ignore-scripts` against the repo lockfile, and if npm fails it names the package the registry lacked and the next command to run. Do not run direct `npx vitest` or `npx tsc` commands before this bootstrap; the repo `.npmrc` rejects new transient `npx` downloads, and Vitest config prints bootstrap guidance if an existing npm exec cache is reused without `node_modules`.

For v1 TypeScript runtime changes (`src/`), keep these green:

```bash
npm test
npx tsc --noEmit
npm run test:coverage
npm run release:preflight
```

For v2 Rust engine changes (`engine/`), see [`engine/README.md`](engine/README.md) and keep these green:

```bash
python3 engine/tools/check-dag.py
(cd engine && cargo fmt --all --check && cargo clippy --workspace --all-targets --locked -- -D warnings && cargo test --workspace --locked)
(cd engine && cargo test -p ouro-sim --locked)
node scripts/validate-v2-plugins.mjs && node scripts/validate-v2-plugins.mjs --self-test
```

Detailed policy lives in:

- `docs/testing-conventions.md`

Operator smoke coverage lives in:

- `docs/testing-guide.md`

## Merge Workflow

PR-based merge policy, conflict resolution, and retry rules live in:

- `docs/sync-and-merge-conventions.md`

Every pull request that changes something a person would notice adds a new change note under `changes/<branch-name>.md` instead of bumping `package.json` or editing `changelog.json` directly (see [`changes/README.md`](changes/README.md)). The built-in `skill-management` skill ships directly inside this repo (`engine/crates/ouro-tools/skills/skill-management/SKILL.md` and `assets/skill-management/SKILL.md`).

## Dev Mode

When working on the harness, use `ouro dev` instead of `ouro up`:

```bash
ouro dev                         # auto-detects repo from CWD, builds, starts daemon
ouro dev --repo-path /path       # explicit repo path (persisted for next time)
```

This rebuilds from source, disables the production daemon's launchd auto-restart, and force-starts a fresh daemon from your local build. The repo path is saved to `~/.ouro-cli/dev-config.json` so you don't need to specify it again.

To return to production mode: `ouro up` (cleans up dev-config, re-enables launchd).

If you're also working with the MCP bridge, register your dev tool after starting the dev daemon:

```bash
ouro setup --tool claude-code --agent <name>
```

This points the MCP server at your local build so your agent uses your dev code, not the installed version.

## Code Expectations

- `src/` is shared harness code. Changes here affect every agent.
- Keep runtime behavior truthful, testable, and reversible.
- Do not hide failing checks or add silent fallback behavior where the repo explicitly forbids it.
- Use `emitNervesEvent()` for runtime observability. Do not add raw `console.*` to production code.
- Prefer the smallest change that satisfies the approved scope.

## Config Expectations

- `agent.json` is the agent-facing source of truth, with `outward: { provider, model }` and `inner: { provider, model }` for provider+model selection per lane (legacy `humanFacing`/`agentFacing` keys remain read-only compatibility aliases).
- Each agent has one credential vault. Provider credentials live in `providers/<provider>` vault items, portable runtime/sense/integration credentials live in `runtime/config`, machine-local attachments live in `runtime/machines/<machine-id>/config`, and travel/tool credentials live as ordinary vault credential items.
- Secrets do not belong in the repo, bundle files, app settings, or local JSON credential stores.
- Agent durable continuity state (episodes, obligations, cares, intentions) lives under `~/AgentBundles/<agent>.ouro/arc/` (in Rust v2, live state runs in git-ignored SQLite WAL `state/ouro.db` with deterministic git-synced snapshots exported to `arc/`).
- Agent record diary and notes live under `~/AgentBundles/<agent>.ouro/desk/_record/`; old top-level diary, notes, and journal roots are migrated or quarantined there.
- Agent habits (rhythms) live at `~/AgentBundles/<agent>.ouro/habits/`.
- Machine-scoped harness artifacts belong under `~/.ouro-cli/...`.

If either lane config is incomplete, fail fast with explicit guidance. Do not silently fall back to another provider or between lanes.

## Docs Expectations

Docs are part of the runtime surface for both humans and agents.

- If a doc is stale, fix it or remove it.
- Prefer one accurate page over three contradictory ones.
- Git history is the archive; the current repo should tell the truth.
- Write so the next agent can feel oriented, safe, and a little more at home.
- Remember: agents read these docs too. When you write, imagine someone waking up for the first time and trying to understand where their hands are.
