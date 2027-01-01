---
name: skill-management
description: Use when asked to list, create, edit, remove, or install skills or Agent Plugins, or when a recurring task deserves its own reusable skill.
---

# Skill management

A skill is one folder with one `SKILL.md`. It teaches a move: when to use it
and how to do the job well. Tools make moves; skills carry judgment.

## Where skills live

- Built-in skills are compiled into the harness. They cannot be edited.
- Bundle-local skills live in `<bundle>/skills/<name>/SKILL.md`. These are
  yours to create, edit and remove.
- Plugin skills arrive with an installed Agent Plugin and are read-only.

A bundle-local skill may shadow a built-in skill of the same name. Two plugins
(or a plugin and a built-in) that declare the same skill name are a conflict
and the registry refuses to load until one is removed.

## List

List the directories under `<bundle>/skills/`; each one is a skill. Read a
skill's `SKILL.md` before relying on it. The registry also reports which
built-in skills a bundle skill shadows.

## Create

1. Pick a kebab-case name (`a-z`, `0-9`, single hyphens). The folder name and
   the `name:` field must be identical.
2. Create `<bundle>/skills/<name>/SKILL.md` with this shape:

```
---
name: expense-reports
description: Use when the user asks to file, check or chase an expense report.
allowed-tools: read_file, shell
---

# Expense reports

Steps, checks and pitfalls go here.
```

Frontmatter rules, enforced strictly:

- It starts on the very first line with `---` and ends with a `---` line.
- Only `name`, `description` and `allowed-tools` are accepted; each at most once.
- Every value is a single line. `allowed-tools` is a comma-separated list.
- `description` is required and not empty.

## Write good skills

- Make the description trigger-oriented: say when to use the skill ("Use when
  ..."), not what the skill is.
- Put the words that tell it from other skills first. Your instructions show
  about 45 characters of a description, without its "Use when"; `find_tools`
  gives the rest.
- One job per skill. If the body needs "or", split it in two.
- Put the steps an agent would otherwise get wrong first; leave out what any
  agent already knows.
- Never put secrets, tokens or personal data in a skill. Keep them in the vault.

## Edit and remove

Edit the file in place, keeping the name equal to the folder. To remove a
skill, delete its folder. Do not leave symlinks inside `skills/`: they are
rejected.

## Install an Agent Plugin

Plugins are third-party code, so they are installed only from a commit-pinned
lockfile entry, never from a branch or tag:

1. Get the full 40-character lowercase commit SHA of the exact revision to trust.
2. Fetch that commit, compute the tree SHA-256 digest, and read the plugin's
   files before trusting it.
3. Record `source`, `commit` and `sha256` for the plugin in `plugins.lock.json`.
4. Install from that entry. A digest that does not match, or a ref such as
   `main`, `HEAD`, a tag or a short SHA, is refused.

To update a plugin, repeat the steps with the new commit and replace the pin
deliberately. Never track a moving branch.

## Verify

A skill is not finished until a fresh agent, with no memory of writing it, has
been given a real task that should trigger it and has used it correctly. If it
did not trigger or went wrong, fix the description or the steps and run it
again.
