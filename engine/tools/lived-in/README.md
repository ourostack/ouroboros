# Lived-in release gate

A synthetic week in an agent's life, run against the real binaries. Unit tests prove the parts;
this proves what a person on the other end of iMessage would actually see, and what the model
was actually shown, when the compiled `ouro-v2` daemon and `sense-imessage` run together through
the things that happen in a real week: a flaky edit, a restart, an inline reply, a photo, a
proactive reminder, and a habit, run once on its own and once while a sense connects.

```sh
cargo build --manifest-path engine/Cargo.toml --bin ouro-v2 --bin sense-imessage

python3 engine/tools/lived-in/run_lived_in.py                  # the gate: exit 1 on any failure
python3 engine/tools/lived-in/run_lived_in.py --mode audit     # measure a build: exit 0, scorecard
python3 engine/tools/lived-in/run_lived_in.py --scenario A,C --keep-artifacts
```

| Flag | Meaning |
| --- | --- |
| `--scenario` | `A`–`G`, a comma list, or `all` (default); repeatable. |
| `--mode` | `strict` (default) exits 1 when any scenario fails; `audit` always exits 0, to measure a build such as `main` before a fix lands. Exit 2 means the harness itself could not run. |
| `--bin-dir` | Where `ouro-v2` and `sense-imessage` live (default `engine/target/debug`, then `engine/target/release`). |
| `--output` | Also write the scorecard JSON to a file. stdout carries only the scorecard; progress goes to stderr. |
| `--keep-artifacts` | Keep each scenario's temp bundle, process logs and recorded traffic (`artifacts.json`); the path is printed to stderr. |
| `--edit-stall-seconds` | How long scenario A holds each edit before answering 504 (default 20, past the sense's 15-second client timeout; `0` answers 504 at once). |

## What runs

Each scenario gets a fresh world, torn down afterwards:

- **The real binaries**, launched the way an install launches them: `ouro-v2 up --foreground`
  with a credential file, and `sense-imessage` on the daemon's sense socket with the token the
  daemon minted, a webhook listener, and its staging directory under
  `<bundle>/state/senses/imessage-staging/`.
- **`synthetic-slugger.ouro`**, a complete bundle with an authentic `agent.json` (both lanes,
  iMessage enabled), psyche files, one family-trust friend whose handle is a 555-01xx number
  reserved for fiction, and a real SQLite WAL store under `state/`. Every byte is invented.
- **A fake BlueBubbles server** that records every call the sense makes (text sends, edits,
  attachments, typing, downloads) and keeps the friend's view of the chat: a send adds a
  message, a successful edit changes it, a failed edit leaves it as it was. Scenario A makes
  edits stall, then answer 504.
- **A fake model** speaking OpenAI-compatible chat completions with streamed SSE. The Copilot
  provider reaches it through a loopback `base_url` in the credential file. It replies from a
  per-scenario script and records every prompt it is sent. A scripted reply can be held, so a
  turn stays mid-flight while the scenario changes the world around it.
- **Isolation**: the processes get their own `HOME`, no proxy, credential or `OURO*` variables,
  and loopback-only endpoints, so a run cannot touch this machine's real agents.

## Scenarios

| | Life event | Passes when |
| --- | --- | --- |
| A | The model streams a reply whose first piece ends in `(`, and every message edit stalls 20s, then fails with 504. | The friend gets one message holding the whole reply, no message is left cut off mid-sentence, and the sense makes no edit calls unless it is streaming edits. |
| B | A message is answered; `ouro-v2` and `sense-imessage` restart; BlueBubbles redelivers the same webhook. | Still exactly one reply 3s after the restart and after the redelivery, the model ran once for that message, and a new message after the restart is answered. |
| C | Message 1, then an inline reply to it (`threadOriginatorGuid`), then a new top-level message. | All three are answered, the third message's prompt holds the inline reply in its history, and no `#<guid>` thread session forks off. |
| D | A message arrives with a PNG attachment. | The sense downloads and stages it under `state/senses/imessage-staging/`, the model receives the photo as an image, and it is never told `[attachment rejected: …]`. |
| E | The agent sends a proactive message through the control API, then the friend replies. | The proactive message reaches the friend once, the reply is answered, and its prompt holds the proactive message. |
| F | A habit in `habits/` asks for a tiny shell command; only the daemon runs. | The habit runs at startup, the sandboxed `shell` exits 0 with the expected output, and a `completed` receipt lands in `habit_receipts`. |
| G | The same habit, with its first model reply held until `sense-imessage` has connected and reconciled. | Everything F requires, and the habit's turn ends `completed` in the turn journal rather than reset to `pending` under it. |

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

A scenario passes when every check passes. Each check's `detail` says what was seen; `metrics`
carry the numbers behind it. `error` appears only when the harness itself could not drive the
world, for example when a binary would not start, and counts as a failure. The `build` block
names binaries by hash and version, never by an absolute path.

## Self-tests

```sh
python3 -m unittest discover -s engine/tools/lived-in
```

They cover the fake BlueBubbles server (recording, the recipient's view, faults, attachments),
the fake model (catalog, streamed and tool-call replies, recording), the synthetic bundle, and
the scorecard and exit-code logic, in about two seconds, without the binaries.

## Adding a scenario

Write `scenario_x(ctx) -> ScenarioResult` with a `World`: script the model with `add_rule`
(`Reply(hold=event)` keeps a turn mid-flight until you set the event), `start()` the processes
(or `start_daemon()` alone), `deliver()` messages, then `check()` what the friend sees
(`bb.agent_bubbles_after`) and what the model was shown (`model.asked`). Name checks after what
must hold, and put the evidence in `detail`. Register it in `SCENARIOS`, `TITLES` and
`SCENARIO_IDS`, and add its row above.
