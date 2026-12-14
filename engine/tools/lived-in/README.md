# Lived-in release gate

A synthetic week in an agent's life, run against the real binaries. Unit tests prove the parts; this proves what a person on the other end of iMessage would actually see, what the model was actually shown, and what the owner's own `ouro-v2` commands report, when the compiled `ouro-v2` daemon and `sense-imessage` run together through the things that happen in a real week: a flaky edit, a restart, an inline reply, a photo, a proactive text and reminder, a habit run once on its own and once while a sense connects, a second sense (`sense-ahp`) dropping and reconnecting while an iMessage reply is in flight, a screenshot texted to a friend, two turns in a row that must share a byte-identical prompt prefix, the owner running `ouro-v2 doctor` while work is in flight and after it lands, the owner editing the agent's psyche and hooks while it runs, a Markdown reply the friend loves with a tapback, the owner setting quiet hours in `agent.json`, with a typo first, a model that rate-limits a turn and then drops its stream in the middle of a tool call, and an MCP server that crashes between two calls.

```sh
cargo build --manifest-path engine/Cargo.toml --bin ouro-v2 --bin sense-imessage --bin sense-ahp

python3 engine/tools/lived-in/run_lived_in.py                  # the gate: exit 1 on any failure
python3 engine/tools/lived-in/run_lived_in.py --mode audit     # measure a build: exit 0, scorecard
python3 engine/tools/lived-in/run_lived_in.py --scenario A,C --keep-artifacts
```

| Flag | Meaning |
| --- | --- |
| `--scenario` | `A`–`P`, a comma list, or `all` (default); repeatable. |
| `--mode` | `strict` (default) exits 1 when any scenario fails; `audit` always exits 0, to measure a build such as `main` before a fix lands. Exit 2 means the harness itself could not run. |
| `--bin-dir` | Where `ouro-v2`, `sense-imessage` and `sense-ahp` live (default `engine/target/debug`, then `engine/target/release`). |
| `--output` | Also write the scorecard JSON to a file. stdout carries only the scorecard; progress goes to stderr. |
| `--summary` | Also append the scorecard as Markdown (verdict, one row per scenario, each failed check) to a file, such as a CI job's `$GITHUB_STEP_SUMMARY`. |
| `--keep-artifacts` | Keep each scenario's temp bundle, process logs and recorded traffic (`artifacts.json`); the path is printed to stderr. |
| `--artifacts-dir` | Copy each scenario's bundle, logs and recorded traffic to `DIR/<scenario>/` (sockets left out), for a CI job to upload. |
| `--edit-stall-seconds` | How long scenario A holds each edit before answering 504 (default 20, past the sense's 15-second client timeout; `0` answers 504 at once). |

## What runs

Each scenario gets a fresh world, torn down afterwards:

- **The real binaries**, launched the way an install launches them: `ouro-v2 up --foreground` with a credential file, and `sense-imessage` on the daemon's sense socket with the token the daemon minted, a webhook listener, and its staging directory under `<bundle>/state/senses/imessage-staging/`. Scenario H also enables `ahp` in `agent.json` and runs `sense-ahp` beside them as the second sense.
- **`synthetic-slugger.ouro`**, a complete bundle with an authentic `agent.json` (both lanes,
  iMessage enabled), psyche files, one family-trust friend whose handle is a 555-01xx number
  reserved for fiction, and a real SQLite WAL store under `state/`. Every byte is invented.
- **A fake BlueBubbles server** that records every call the sense makes (text sends, edits, attachment uploads, typing, downloads), keeps each uploaded file's exact bytes, and keeps the friend's view of the chat: a send adds a message, a successful edit changes it, a failed edit leaves it as it was. Scenario A makes edits stall, then answer 504; scenarios H and K hold a text send open (never past 10s, inside the sense's 15-second client timeout) so the reply is mid-flight while the world changes.
- **A fake model** speaking OpenAI-compatible chat completions with streamed SSE. The Copilot provider reaches it through a loopback `base_url` in the credential file. It replies from a per-scenario script and records every prompt it is sent, byte for byte as it arrived. A scripted reply can be held, so a turn stays mid-flight while the scenario changes the world around it. A reply can also fail the way a provider does: refuse with an HTTP status and its headers (a `429` with `Retry-After`), or drop the connection partway through a tool call's arguments, with no `finish_reason` and no `[DONE]`. A sequence gives each try at the same message the next reply in a list.
- **A synthetic MCP server** (scenario P): a standard-library Python stdio server named in the bundle's `agent.json` `mcpServers`, with one read-only tool, `ping`, that answers `pong-<n>`, where `<n>` counts the server's starts. Its first process exits with code 3 right after answering its first call. It logs each start (with its pid and parent pid), handshake, call and exit to `events.jsonl` beside it.
- **The owner's own commands**: scenarios K and N run `ouro-v2 --bundle <bundle> doctor --json` (and N `status --json`) the way the owner would at a terminal, and log each run to `logs/ouro-v2-cli.log`.
- **Isolation**: the processes get their own `HOME`, no proxy, credential or `OURO*` variables,
  and loopback-only endpoints, so a run cannot touch this machine's real agents.

Before the first scenario, a warm-up starts the daemon and both senses once in a throwaway world, giving each 120s, and records how long each first start took. A fresh machine can make a first start slow: on a macOS CI runner the first world once took 35s to come up, and every later one about a second. The warm-up keeps that cost out of the first scenario's 30-second start limits and still shows it in the scorecard and on the summary page. A start that fails in the warm-up is recorded, and the scenarios report what it breaks.

## Scenarios

| | Life event | Passes when |
| --- | --- | --- |
| A | The model streams a reply whose first piece ends in `(`, and every message edit stalls 20s, then fails with 504. | The friend gets one message holding the whole reply, no message is left cut off mid-sentence, and the sense makes no edit calls unless it is streaming edits. |
| B | A message is answered; `ouro-v2` and `sense-imessage` restart; BlueBubbles redelivers the same webhook. | Still exactly one reply 3s after the restart and after the redelivery, the model ran once for that message, and a new message after the restart is answered. |
| C | Message 1, then an inline reply to it (`threadOriginatorGuid`), then a new top-level message. | All three are answered, the inline reply's turn quotes message 1, the third message's prompt holds the inline reply in its history, and no `#<guid>` thread session forks off. |
| D | A message arrives with a PNG attachment. | The sense downloads and stages it under `state/senses/imessage-staging/`, the model receives the photo as an image, and it is never told `[attachment rejected: …]`. |
| E | The owner asks at the CLI, with Family trust, for the agent to text the friend, and it does with its `send_message` tool; then a reminder goes out through the control API; then the friend replies. | Each proactive message reaches the friend once, `send_message` reports `session_record: recorded`, the reply is answered, and its prompt holds each proactive message exactly once. |
| F | A habit in `habits/` asks for a tiny shell command; only the daemon runs. | The habit runs at startup with `trust: Family`, the sandboxed `shell` exits 0 with the expected output, and a `completed` receipt lands in `habit_receipts`. |
| G | The same habit, with its first model reply held until `sense-imessage` has connected and reconciled. | The habit's turn was `running` when the sense connected and is still `running` after, everything F requires holds, and the turn ends `completed` in the turn journal rather than reset to `pending` under it. |
| H | A message's model reply is held while `sense-ahp` connects and drops; the reply is then held mid-send to BlueBubbles while `sense-ahp` reconnects. | The iMessage turn stays `running` and its send stays `attempted` once through both, the friend gets one whole reply from exactly one text send, the model ran once, the journal ends with the turn `completed` once and one `receipt`, and `sense-imessage` stays connected. |
| I | The owner asks at the CLI, with Family trust, for the agent to text the friend a screenshot (a PNG in the bundle), and it does with `send_message`, attaching the file and adding a caption. | BlueBubbles gets one multipart upload holding exactly the PNG's bytes, as `image/png`, for the friend's chat; the friend sees the screenshot, then the caption; and `send_message`'s receipt says delivered and recorded, names the friend's message, and lists the screenshot's name, type, size and SHA-256. |
| J | Two messages in a row in one conversation, more than a second apart. | Each turn's evidence (time, sense, sender, trust) leads its own message and differs between the two, while turn 2's system prompt and tools are byte-identical to turn 1's and its prompt opens with turn 1's messages byte for byte, so a provider's prompt cache can reuse them. |
| K | A habit runs; a webhook signed with an old secret is refused; after `sense-imessage` restarts, a message's model reply is held, then its send to BlueBubbles. The owner runs `ouro-v2 doctor --json` at each step and once the reply lands. | The doctor's counts-only `self_healing` scorecard counts the rejected webhook, then the turn and the send while they are in flight without flagging them, and never shows the conversation's words or a secret. At the end it reports 0 incomplete turns, 0 unresolved sends, 0 rejected webhooks (read from the live sense) and 0 repeated habit failures, with nothing to repair and exit 0. |
| L | The friend sends a message. Then, while the agent runs, the owner adds a line to `psyche/TACIT.md` and writes a `hooks.json`: a turn-start hook that records what it is handed and adds a note to the turn, and a turn-end hook that records how the turn ended. The friend sends another message. | One `ouro-v2` process answers both. Turn 1 had neither edit; turn 2's system prompt is turn 1's with the new line and nothing else changed; the hook's note rides in turn 2's `<turn_context>`, not the system prompt; and each hook ran once for turn 2, handed the friend's message and then the reply the turn completed with. |
| M | The model answers in Markdown (a `###` heading, `**bold**`, a `[Docs](url)` link), its stream split mid-marker. The friend loves the reply with a tapback, BlueBubbles reports the tapback again as updated, and the friend takes the heart back. | The friend sees one message with the heading and bold markers gone and the link as `Docs (https://example.com/docs)`, and no text sent to BlueBubbles held Markdown. The sense answers the tapback `ok` and the journal keeps it as a heart on that message, with its text; the repeat is answered `duplicate` and the tapback's turn runs once; the taken-back heart is answered `ignored` and journaled nowhere; and none of it asks the model, sends a message or shows typing. |
| N | The owner sets quiet hours (22:00 to 07:00 UTC) and idle reflection (15 minutes) in `agent.json`'s `scheduler` block, first with a typo (`startHour: 24`), then fixed, and starts the agent. | With the typo, `ouro-v2 doctor --json` names an agent-runnable `scheduler_settings_invalid` warning and `status --json` shows quiet hours off. Fixed, `status --json` and the running daemon's control API both show the quiet hours (whether they are on now, and when they end) and idle reflection as the gate works them out, `status --json` with no warnings, and `doctor --json` reports no warnings or errors. |
| O | The friend asks for something the agent does with a tool. The model refuses the first try with `429` and `Retry-After: 1`. On the next try its stream drops partway through a `write_file` call's arguments, before `[DONE]`. The third try answers whole. The sense host tries again 15s after the first failure and 60s after the second, so the answer comes about 76s after the message. | The turn journal keeps the turn for another try after each failure: first the rate limit, with its 1000 ms wait, then the dropped stream. The next try comes no sooner than the `Retry-After`. The cut-off call never runs: its file is never written and no later prompt carries the call. The whole call runs once, and the try that answers shows the model the friend's message once. The friend is told once that the model can't be reached, then gets the whole answer once. The turn completes after 3 attempts with one answer sent. |
| P | The bundle's `agent.json` names the synthetic MCP server. The friend asks for a ping; the server answers `pong-1`, then exits with code 3. The owner runs `ouro-v2 status --json`, and the friend asks again. | Turn 1's call starts the server, and the friend gets `pong-1`. Between the turns the server's process is gone, and `status --json` shows it `down` with its exit status and stderr. Turn 2's call, in the same `ouro-v2` process, starts the server again, handshakes with it and gets `pong-2`, with Ouro's note that it restarted the server. `status --json` then shows the server connected, with its new pid, `restarts` of at least 1, its last failure, and a health line saying Ouro restarted it. |

## Reading the scorecard

An audit of a build from before the v2 iMessage fixes, trimmed:

```json
{
  "gate": "ouro lived-in release gate",
  "mode": "audit",
  "build": {"bin_dir": "engine/target/debug", "ouro-v2": {"sha256_12": "…", "version": "…"},
            "sense-imessage": {"sha256_12": "…"}, "checkout": {"commit": "…", "dirty": false}},
  "scenarios": [{"id": "A", "title": "…", "passed": false, "seconds": 36.3,
                 "checks": [{"name": "never_cut_mid_sentence", "passed": false,
                             "detail": "left mid-sentence: ['Here is the plan for today (']"}],
                 "metrics": {"edit_calls": 3, "recipient_sees": ["Here is the plan for today ("]}}],
  "summary": {"total": 7, "passed": 2, "failed": 5, "failed_ids": ["A", "C", "D", "E", "G"]},
  "passed": false
}
```

A scenario passes when every check passes. Each check's `detail` says what was seen; `metrics` carry the numbers behind it. `error` appears only when the harness itself could not drive the world, for example when a binary would not start, and counts as a failure. The `build` block names binaries by hash and version, never by an absolute path, and its `first_start_seconds` holds the warm-up's timings for each binary (and an `error` if a first start failed).

## Self-tests

```sh
python3 -m unittest discover -s engine/tools/lived-in
```

They cover the fake BlueBubbles server (recording, the recipient's view, faults, held sends, attachments and uploaded bytes), the fake model (catalog, streamed, held and tool-call replies, refusals, cut streams and sequences, recording byte for byte), the synthetic MCP server (run as a real process: its handshake, its tool, its crash and the next start), the raw-JSON reader behind byte-for-byte prompt comparisons, the turn-context and doctor-scorecard readers, the `ouro-v2` command runner, the synthetic bundle and the owner's edits to it (quiet hours, and hooks that really run), tapback webhooks and the readers of what the friend would see, the quiet-hours arithmetic status must match, the journal readers (including why a turn last failed), the readers of each MCP server in a status answer, the artifact copies, and the scorecard, Markdown summary and exit-code logic, in a few seconds, without the binaries. They also fail when a scenario is missing from the table above or the build command above lacks a binary the gate runs.

## Adding a scenario

Write `scenario_x(ctx) -> ScenarioResult` with a `World`: script the model with `add_rule` (`Reply(hold=event)` keeps a turn mid-flight until you set the event; `bb.hold_sends = event` does the same for text sends; `Reply(status=429, headers={...})` refuses a request; `Reply(tool_name=..., tool_args=..., cut_at=n)` drops the stream after `n` characters of the call's arguments) or `add_sequence` (each try at the message gets the next reply, then the last one again), `start()` the processes (or `start_daemon()` alone, and `start_second_sense()` for `sense-ahp`), `deliver()` messages (or post any webhook with `webhook_answer`, which returns the sense's answer), then `check()` what the friend sees (`bb.agent_bubbles_after`, and `bb.uploads` for the exact bytes of a file the sense uploaded), what the model was shown (`model.asked`, a request's `system_text()`, and its `sent()`, `sent_messages()` and `sent_system()` for the exact bytes it was sent), what the journals say (`turn`, `turn_error` for why its last try failed, `answer_sends`, and `inbound` for what a sense handed the daemon) and what the owner's commands report (`run_cli`, as in `run_cli("doctor", "--json")`, and `mcp_server` for one MCP server's entry in `status --json` or the control API's `/v1/status`). An inline reply's turn opens with a quote of the message it answers, so script a message the friend later replies to with `when_user_ends_with` instead of `when_user_says`. When a scenario depends on timing, also check that the moment it tests really happened, so it cannot pass without having tested anything. Name checks after what must hold, and put the evidence in `detail`. Register it in `SCENARIOS`, `TITLES` and `SCENARIO_IDS`, and add its row above.

## In CI

- **Release** (`.github/workflows/rust-v2-release.yml`): for a release (a `v2-*` tag, or a manual run, which publishes nothing), `build-binaries` runs the strict gate on the release binaries for `aarch64-apple-darwin` (macos-15) and `x86_64-unknown-linux-gnu` (ubuntu-latest) before they are packaged. `release` needs every build, so a failing gate stops the GitHub Release. Pull requests that touch release packaging, `Dockerfile.v2` or this gate run the self-tests and the strict gate in `pr-dry-run`, on the Linux release binaries it builds.
- **Simulator** (`.github/workflows/rust-v2-sim.yml`): the `lived-in` job runs the self-tests and the strict gate on Linux debug builds for every pull request that touches `engine/`, the merge queue and `main`.

Each run writes the scorecard to the job's summary page. The release jobs upload it, with each scenario's bundle, logs and recorded traffic, as a `lived-in-…` artifact; the simulator job uploads them only when the gate fails.
