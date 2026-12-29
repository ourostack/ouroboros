# Silent-chat controlled comparison

The child-only implementation starts at `53a4c63533c1b5c387f620b2631e9445d67c8140`, whose parent integration base is `8590bc1f0b595bef75f0371c34e40836bba0f796`. It is independent of the older held draft #4839 and the separately owned #4825.

The branch-scoped `.github/workflows/silent-chat-proof.yml` is the single comparison entry. A source change on `lane/silent-chat-4823-current` starts one Ubuntu hosted job; documentation/evidence-only pushes do not repeat it. No installed profile, real message, model call or paid service is involved.

The job runs rustfmt and focused Clippy, then runs the real daemon's two winner paths, all provider regressions, cancelled-owner liveness and discarded-ledger reopen. It disables only the provider's silent-chat gate in the hosted checkout and runs:

```text
cargo test --locked -p ouro-daemon --lib one_set_of_tools_without_waiting_for_the_loser -- --test-threads=1
```

The control is accepted only when Cargo returns 101, both named tests actually fail, and each reports exactly `accepted silent chat had no second request after virtual 30000 ms` with no other panics. Setup, compilation, empty filtering and unrelated failures are not evidence. The fixture releases its initial request and joins its worker before reporting the behavioral failure.

The original source is restored byte-for-byte, checked with `git diff --exit-code`, and all positive checks run again. Both winners must produce one answer and one tool execution, suppress loser output/tools, finish before loser release, and persist the loser's delayed usage without changing winner totals. Other checks cover cancellation liveness, unchanged slow jobs, transient refusals, empty completions and available Anthropic partial usage. Commands and raw logs are retained as a workflow artifact with the exact source SHA.

Read by: fresh full-change and independent resolution readers. They caught retry metadata loss, partial/late usage loss across interruption, empty or answerless contender selection, buffered wire progress, and incomplete empty-EOF coverage. The final resolution reader checked every latest correction against the previously reviewed integration and found no remaining high-confidence bugs. Compilation and execution were not part of those static reads.

Caught by: the real daemon's separately named original-winner and second-winner fixtures; `an_unhedged_empty_chat_keeps_the_existing_empty_response_recovery` (both transports and all three endings); the provider regressions required by the workflow, including real decoder partial usage, buffered tool-argument progress, abandoned streams and cancellation between Usage and Stop; existing core liveness and durable-ledger reopen checks.

Hosted results: pending. Patch whitespace checks pass. The unchanged release preflight passes using a shell that supports its quoting. Local TypeScript checking is blocked by missing Teams module declarations; the limit-origin check reports 33 findings outside this change. Those checks have not been waived or represented as passing.

No new release or installation is claimed. No graphical surface is available in this assignment; raw running-test logs will be retained rather than a fabricated screenshot.
