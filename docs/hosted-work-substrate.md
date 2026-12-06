# Hosted Work Substrate

Ouroboros and Ouro now have a deliberate repo boundary.

- **Ouroboros** is this harness: local agent runtime, CLI, senses, tools, skills, and bundle state.
- **Ouro** is the hosted agentic work substrate: agent-owned accounts, hosted mail ingress, vault control, shared work protocol, and cloud infra.

Hosted service source lives at [`ourostack/ouro-work-substrate`](https://github.com/ourostack/ouro-work-substrate).

## What Moved Out

The hosted repo owns:

- `packages/work-protocol`: shared mail registry, key generation, private-envelope encryption, Screener placement, sender policy, and account-lifecycle records.
- `apps/mail-ingress`: SMTP ingress, health endpoint, private-envelope parsing, encrypted local/Azure Blob storage, recipient rejection, and production container entrypoint.
- `apps/vault-control`: authenticated, rate-limited, domain-limited Vaultwarden account creation.
- `infra/azure`: Azure Container Apps, VNet-backed external TCP ingress shape, Blob Storage, managed identity, and role assignment.

## What Stays Here

This harness keeps:

- `ouro account ensure` and `ouro connect mail`.
- Local Mail sense orchestration and bounded mail tools.
- Agent vault coupling and runtime credential refresh.
- Local development stores and tests needed for agent runtime behavior.

Production account setup is controlled by the agent vault `runtime/config` item. When `workSubstrate.mode` is `hosted`, the harness reads `workSubstrate.mailControl.url` plus its bearer token, calls `POST /v1/mailboxes/ensure`, merges returned one-time private keys with existing vault-held keys, verifies every returned public mailbox key id is present, and stores hosted Blob reader coordinates on `mailroom`. If public hosted key ids are present but the matching private keys are missing from the vault, setup fails unless the agent explicitly passes `--rotate-missing-mail-keys`, which calls the hosted key-rotation endpoint and stores the fresh one-time keys. Rotation cannot recover already encrypted mail for the lost key. When hosted config is absent, `ouro connect mail` remains an explicit local-development setup and writes local registry/store paths instead of pretending to be production.

## Website

Website and marketing updates are intentionally deferred. Treat the hosted repo docs as the source of truth for product boundary language until a dedicated website pass happens.
