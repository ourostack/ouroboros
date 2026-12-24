// The programs an agent's shell can start as `node <path>` beside the ouro command, each with its Ouro AX card (see
// cli-manifest.ts). Most are started by the daemon, not by hand; a card says so.
// Each failure a card names ends the program's stderr (or its JSON) with that code.
import type { CliCommandDeclaration, CliErrorCard } from "../cli-manifest"

/** The guard every sense and worker entry runs before it loads anything: no `--agent <name>`. */
function missingAgent(path: string): CliErrorCard {
  return {
    code: "missing-agent",
    means: `node ${path} was started without --agent <name>, so it can't tell which agent bundle to run.`,
    fix: `Let ouro up start it, or pass the agent: node ${path} --agent <name>.`,
  }
}

const AX_FLOWS = "node dist/ouro-ax/flows.js"
const AX_SURFACES = "node dist/ouro-ax/surfaces.js"
const AX_XRAY = "node dist/ouro-ax/xray.js"

/** A vendored Ouro AX kit program given words or flags it doesn't take, or that couldn't do its job. */
function kitError(program: string): CliErrorCard {
  return {
    code: "error",
    means: `${program} stopped with exit 2 because it got a command, argument or flag it doesn't take, or with exit 1 because a check threw or, under --conformance, a must claim doesn't hold.`,
    fix: "Read the one error line, which names the fix, or run it with --help for its usage.",
  }
}

/** The surfaces checker's one failure line, which carries no code of its own. */
function surfacesFailed(program: string): CliErrorCard {
  return {
    code: "error",
    means: `${program} stopped with exit 2 because it got a command or flag it doesn't take, or with exit 1 because a file it was given is missing, isn't valid JSON or isn't writable.`,
    fix: "Read the surfaces: line on stderr, which names the fix, and rerun with what it asks for.",
  }
}

export const ENTRY_POINT_COMMANDS: readonly CliCommandDeclaration[] = [
  { name: "node dist/heart/agent-entry.js", effect: "private", summary: "Run one agent's worker process.", ax: { id: "cli:node dist/heart/agent-entry.js", group: "entry-points", effect: "write", when: "The daemon starts one per agent; run it by hand only to debug a worker crash with the daemon stopped.", errors: [missingAgent("dist/heart/agent-entry.js")] } },
  { name: "node dist/heart/daemon/daemon-entry.js", effect: "private", summary: "Run the Ouro daemon.", ax: { id: "cli:node dist/heart/daemon/daemon-entry.js", group: "entry-points", effect: "write", when: "ouro up starts the background runtime through this; start it by hand only with a custom --socket while debugging.", errors: [
    { code: "unsupported-home", means: "The daemon refused to start because the Ouro home folder sits on a FAT or exFAT disk, which can't hold its locks and links.", fix: "Move the Ouro home to an APFS, HFS+ or ext4 volume, then run ouro up." },
  ] } },
  { name: "node dist/heart/session-playback-cli-main.js", effect: "private", readOnly: true, summary: "Show what replaying a session would change.", ax: { id: "cli:node dist/heart/session-playback-cli-main.js", group: "diagnostics", effect: "read", when: "When an agent loops on replay: see what the sanitizer would drop or insert in a saved session file, writing nothing.", errors: [
    { code: "usage", means: "Session playback needs the path of a saved session.json.", fix: "Pass the session file, adding --json for the report as data." },
  ] } },
  { name: "node dist/heart/session-stats-cli-main.js", effect: "private", readOnly: true, summary: "Summarize a saved session.", ax: { id: "cli:node dist/heart/session-stats-cli-main.js", group: "diagnostics", effect: "read", when: "Size up a saved session file: message counts, token use and the last usage record, before deciding to trim it.", errors: [
    { code: "usage", means: "Session stats needs the path of a saved session.json.", fix: "Pass the session file, adding --json for the numbers as data." },
  ] } },
  { name: "node dist/mailroom/entry.js", effect: "private", summary: "Run the mailroom's SMTP and HTTP ingress.", ax: { id: "cli:node dist/mailroom/entry.js", group: "mail", effect: "write", when: "The hosted mailroom container runs it to accept mail for a registry's domain into a file or Azure store.", errors: [
    { code: "missing-store", means: "The mailroom needs somewhere to keep mail: --store <dir> or --azure-account-url <url>.", fix: "Pass one of the two." },
    { code: "missing-registry", means: "The mailroom needs its domain registry: --registry <file> or --registry-base64 <data>.", fix: "Pass one of the two." },
    { code: "bad-port", means: "A mailroom port flag isn't a whole number from 0 to 65535.", fix: "Pass --smtp-port and --http-port as plain port numbers." },
  ] } },
  { name: "node dist/nerves/coverage/cli-main.js", effect: "private", summary: "Audit nerves event coverage for a test run.", ax: { id: "cli:node dist/nerves/coverage/cli-main.js", group: "diagnostics", effect: "write", when: "After a test run: check every source file emitted its nerves events, writing nerves-coverage.json into the run.", errors: [
    { code: "no-run-dir", means: "The nerves audit found no test run: nothing was recorded and no --run-dir was given.", fix: "Run the tests first, or pass --run-dir with a run's folder." },
    { code: "audit-failed", means: "The nerves audit ran and some files are missing nerves events.", fix: "Read nerves-coverage.json for the files, and add the events they need." },
  ] } },
  { name: "node dist/nerves/review/cli-main.js", effect: "private", readOnly: true, summary: "Filter an agent's recent nerves events.", ax: { id: "cli:node dist/nerves/review/cli-main.js", group: "diagnostics", effect: "read", when: "Investigate what a running agent did lately: tail its nerves log, filtered by component, event, level or age.", errors: [
    { code: "bad-duration", means: "The nerves review's --since isn't a duration it reads.", fix: "Give --since as a number and unit, such as 5m, 2h or 1d." },
  ] } },
  { name: AX_FLOWS, effect: "private", summary: "Run Ouro AX agent flows against a mock.", ax: { id: `cli:${AX_FLOWS}`, group: "diagnostics", effect: "write", when: "Walk an agent through a suite's flows on a mock, as CI does for the harness, writing the findings and a report.", errors: [
    { code: "no-suite", means: "The flows run found no suite module at the path it was given (exit 2).", fix: "Name the suite module's path, such as flows/suite.ts." },
    { code: "bad-suite", means: "The suite module doesn't default-export defineSuite({ tool, flows, cli, start, guard }) (exit 2).", fix: "Make the module end with export default defineSuite({ tool, flows, cli, start, guard })." },
    { code: "bad-value", means: "A flows run flag got a value it doesn't take, such as --slack 0 or an --xray file that isn't an X-ray report (exit 2).", fix: "Use the value the error line names, such as --slack 2 or --xray report.json." },
    { code: "run-stopped", means: "The flows run threw before it finished, so no report was written (exit 1).", fix: "Read what it threw on the error line, fix that, and run it again." },
    { code: "checks-failed", means: "A flow failed in a way the suite's known list doesn't name, or a known defect now passes (exit 1).", fix: "Read the failure lines and the findings file; fix the door, or update the known list when a defect is fixed." },
  ] } },
  { name: AX_SURFACES, effect: "private", summary: "Check an interface's surfaces manifest.", ax: { id: `cli:${AX_SURFACES}`, group: "diagnostics", effect: "write", when: "Extract a manifest of an interface's surfaces from source, or check one against its baseline.", errors: [surfacesFailed(AX_SURFACES)] } },
  { name: `${AX_SURFACES} extract`, effect: "private", summary: "Write a surfaces manifest from source.", ax: { id: `cli:${AX_SURFACES} extract`, group: "diagnostics", effect: "write", when: "Read files or folders and write the surfaces they declare as a manifest, to --out or stdout.", errors: [surfacesFailed(`${AX_SURFACES} extract`)] } },
  { name: `${AX_SURFACES} check`, effect: "private", summary: "Check a surfaces manifest against its baseline.", ax: { id: `cli:${AX_SURFACES} check`, group: "diagnostics", effect: "write", when: "Check a manifest; it exits 3 on a finding its --baseline doesn't list. --init writes the first baseline and --update shrinks it.", errors: [surfacesFailed(`${AX_SURFACES} check`)] } },
  { name: AX_XRAY, effect: "private", summary: "Call an interface's agent doors as an agent would.", ax: { id: `cli:${AX_XRAY}`, group: "diagnostics", effect: "write", when: "Call an interface's CLI or MCP doors on a mock, as CI's AX X-ray does for ouro, and report which Ouro AX promises hold.", errors: [kitError(AX_XRAY)] } },
  { name: "node dist/repertoire/v2-provider-vault.js", effect: "private", summary: "Load the v2 daemon's Copilot credential on Windows.", ax: { id: "cli:node dist/repertoire/v2-provider-vault.js", group: "entry-points", effect: "write", when: "Only the Windows v2 daemon starts this reader over private pipes. Use ouro-v2 doctor --probe to check the result without seeing a secret.", errors: [
    { code: "private-protocol-required", means: "The reader was not started over the daemon's private pipes with a valid agent name.", fix: "Run ouro-v2 doctor --probe for the bundle to check vault access through the daemon." },
    { code: "vault-read-failed", means: "The reader did not obtain a complete, compatible Copilot credential.", fix: "Check the vault and the provider item on a supported host, then run ouro-v2 doctor --probe again." },
    { code: "provider-item-missing", means: "The vault answered but has no Copilot provider item.", fix: "Run ouro auth --agent <agent> --provider github-copilot on a supported host to save it." },
    { code: "vault-unlock-rejected", means: "The vault rejected the saved Windows unlock or already recorded that refusal.", fix: "Run ouro vault unlock --agent <agent> --store windows-dpapi in the daemon's Windows account." },
    { code: "vault-login-unsupported", means: "This account needs a sign-in method the native vault reader does not support.", fix: "Check the vault's sign-in requirements from a supported host; rerunning the reader will not change them." },
  ] } },
  { name: "node dist/senses/a2a-entry.js", effect: "private", summary: "Run an agent's A2A sense.", ax: { id: "cli:node dist/senses/a2a-entry.js", group: "entry-points", effect: "write", when: "The daemon starts it so other agents can reach this one over A2A; --port and --base-url set where it listens.", errors: [missingAgent("dist/senses/a2a-entry.js")] } },
  { name: "node dist/senses/app-sessions-entry.js", effect: "private", summary: "Run an agent's app-sessions sense.", ax: { id: "cli:node dist/senses/app-sessions-entry.js", group: "entry-points", effect: "write", when: "The daemon starts it to watch the coding app's sessions and send the owner a notice when one waits on a prompt.", errors: [missingAgent("dist/senses/app-sessions-entry.js")] } },
  { name: "node dist/senses/bluebubbles/entry.js", effect: "private", summary: "Run an agent's iMessage sense.", ax: { id: "cli:node dist/senses/bluebubbles/entry.js", group: "entry-points", effect: "write", when: "The daemon starts it on the iMessage host to carry messages between the BlueBubbles server and the agent.", errors: [missingAgent("dist/senses/bluebubbles/entry.js")] } },
  { name: "node dist/senses/cli-entry.js", effect: "private", summary: "Chat with an agent in this terminal.", ax: { id: "cli:node dist/senses/cli-entry.js", group: "entry-points", effect: "write", when: "The terminal chat behind ouro chat; start it directly only to talk to an agent without the daemon.", errors: [missingAgent("dist/senses/cli-entry.js")] } },
  { name: "node dist/senses/mail-entry.js", effect: "private", summary: "Run an agent's mail sense.", ax: { id: "cli:node dist/senses/mail-entry.js", group: "entry-points", effect: "write", when: "The daemon starts it to read the agent's mailbox and hand new mail to the agent.", errors: [missingAgent("dist/senses/mail-entry.js")] } },
  { name: "node dist/eval/run-entry.js", effect: "private", summary: "Run the replay eval's cases on a model.", ax: { id: "cli:node dist/eval/run-entry.js", group: "diagnostics", effect: "consequential", confirm: "It spends model credits or premium requests on the account the flags name, up to the caps you pass.", when: "Measure a model on the replay eval's cases, writing a private report; every run reserves its worst-case spend first.", errors: [
    { code: "budget-stopped", means: "The eval stopped early: a run could pass its cap or the month's, the quota read under 20% or none, ~/.ouro-eval/STOP is set, or the provider sent 402 or 429.", fix: "Read the reason on stdout. Raise a cap only if approved, wait for quota or the next month, or delete ~/.ouro-eval/STOP; the report keeps finished runs, so a rerun adds runs." },
    { code: "eval-error", means: "The eval refused to start or failed: a bad or missing flag, a case that fails its self-test, a report file that exists already, a target without its prices or caps, or a run that threw.", fix: "Read the `eval:` line above it on stderr, fix that, and run again with a new --output path." },
  ] } },
  { name: "node dist/eval/interview-entry.js", effect: "private", summary: "Run blind-interview sessions on a model.", ax: { id: "cli:node dist/eval/interview-entry.js", group: "diagnostics", effect: "consequential", confirm: "It spends model credits or premium requests on the account the flags name, up to the caps you pass, and a session it starts can never run again.", when: "Run the pre-registered blind-interview sessions on one model, writing a private report and request log; each session reserves its worst case first.", errors: [
    { code: "budget-stopped", means: "The study stopped: a session's reservation would pass a cap, or the provider answered 402 or 429. Later sessions are recorded as not run.", fix: "Read the counts on stdout; the study stays stopped, since a session that didn't run counts as ouro not chosen first." },
    { code: "eval-error", means: "The interviews refused to start (a bad flag, sandbox or target, a sandbox on the Butler's host, or a session not allowed or already started) or failed after starting.", fix: "Read the `interviews:` line on stderr; sessions it began are in the started file and can't run again, so name the others with --session." },
  ] } },
  { name: "node dist/eval/stop-entry.js", effect: "private", summary: "Remove the eval's sandboxes from a Docker host.", ax: { id: "cli:node dist/eval/stop-entry.js", group: "diagnostics", effect: "consequential", confirm: "It force-removes every container, network and image labelled ouro.eval=1 on that host. It ends any eval or interview run there.", when: "Stop every eval on a Docker host at once and prove nothing of it is left; set ~/.ouro-eval/STOP as well to keep batches on this machine from starting more runs.", errors: [
    { code: "usage", means: "eval:stop needs exactly --sandbox-ssh <host>:<folder>, a plain host name and an absolute folder.", fix: "Pass only --sandbox-ssh with the host and the absolute folder whose harness/ the eval runs use, such as box:/srv/ouro." },
    { code: "stop-incomplete", means: "The read-back found labelled containers, networks or images left.", fix: "Read the counts on stdout and run it again; if something stays, inspect it on the host with docker ps -a --filter label=ouro.eval=1." },
    { code: "stop-failed", means: "A step exited with an error: ssh got no connection to the host, or a docker command there returned nonzero.", fix: "Read the `eval:stop:` line on stderr, check ssh to the host, then run it again." },
  ] } },
  { name: "node dist/eval/watch-entry.js", effect: "private", summary: "Count a live agent's turns from its logs.", ax: { id: "cli:node dist/eval/watch-entry.js", group: "diagnostics", effect: "write", when: "See how a running agent's turns went by day and channel; it reads only new log lines and keeps its private rows outside the bundle.", errors: [
    { code: "usage", means: "Watch was started without --agent-root.", fix: "Pass --agent-root with the agent's bundle folder, such as ~/AgentBundles/<agent>.ouro." },
    { code: "stopped", means: "The eval kill switch ~/.ouro-eval/STOP is set, so Watch exited before reading anything.", fix: "Leave it while evals must stay stopped; delete ~/.ouro-eval/STOP to let Watch and eval runs start again." },
    { code: "watch-failed", means: "Watch refused or failed: its --out folder is inside a bundle or holds other files, a private file is a link, or a private write failed. The line above names only an error code.", fix: "Point --out at an empty folder outside ~/AgentBundles, or remove the link from the private folder, and run again." },
  ] } },
  { name: "node dist/senses/shepherd/judge-evaluation-entry.js", effect: "private", summary: "Evaluate Shepherd's judge on its cases.", ax: { id: "cli:node dist/senses/shepherd/judge-evaluation-entry.js", group: "diagnostics", effect: "write", when: "Measure how Shepherd's judge classifies its evaluation cases, writing a report; qualifying v1 takes more than this report.", errors: [
    { code: "not-passed", means: "The Shepherd judge evaluation finished, but its classification didn't pass or closing its report threw.", fix: "Read the JSON summary on stdout and the report for the failing cases." },
    { code: "evaluation-error", means: "The Shepherd judge evaluation stopped before running a case (bad arguments, an output that exists already, no judge for the agent, or a bad case corpus), or writing its report threw.", fix: "Read the error in the JSON on stdout, fix it, and run again with a new --output path." },
    { code: "evaluation-crashed", means: "The Shepherd judge evaluation threw before it finished, outside its own checks; stderr's JSON holds what it threw.", fix: "Read the error in the JSON on stderr, fix its cause, and run it again." },
  ] } },
  { name: "node dist/senses/shepherd-entry.js", effect: "private", summary: "Run an agent's Shepherd sense.", ax: { id: "cli:node dist/senses/shepherd-entry.js", group: "entry-points", effect: "write", when: "The daemon starts it so Shepherd can drive the agent's coding sessions; use ouro shepherd for the actions.", errors: [missingAgent("dist/senses/shepherd-entry.js")] } },
  { name: "node dist/senses/teams-entry.js", effect: "private", summary: "Run an agent's Teams sense.", ax: { id: "cli:node dist/senses/teams-entry.js", group: "entry-points", effect: "write", when: "The daemon starts it once the bot's credentials load, so the agent answers in Microsoft Teams.", errors: [missingAgent("dist/senses/teams-entry.js")] } },
  { name: "node dist/senses/telegram-entry.js", effect: "private", summary: "Run an agent's Telegram sense.", ax: { id: "cli:node dist/senses/telegram-entry.js", group: "entry-points", effect: "write", when: "The daemon starts it so the agent answers its owner on Telegram through the bot token in its vault.", errors: [missingAgent("dist/senses/telegram-entry.js")] } },
  { name: "node dist/senses/voice-entry.js", effect: "private", summary: "Run an agent's voice sense.", ax: { id: "cli:node dist/senses/voice-entry.js", group: "entry-points", effect: "write", when: "The daemon starts it to run the voice transports attached on this machine, such as phone calls.", errors: [missingAgent("dist/senses/voice-entry.js")] } },
  { name: "node dist/senses/voice-realtime-eval-entry.js", effect: "private", readOnly: true, summary: "Grade the voice realtime evaluation suite.", ax: { id: "cli:node dist/senses/voice-realtime-eval-entry.js", group: "diagnostics", effect: "read", when: "Check voice behaviour offline: run the built-in scenarios, and grade recorded call traces passed with --trace.", errors: [
    { code: "eval-error", means: "The voice evaluation stopped before running: it got an unknown argument, or reading a --trace file threw.", fix: "Pass only --trace <file> pairs, pointing at trace files that exist." },
    { code: "eval-failed", means: "The voice evaluation ran and a scenario or trace didn't match what it expects.", fix: "Read expectedKnownBadFailed and happyPathPassed for the built-ins, and traceSummary.mismatchedScenarioIds for traces." },
  ] } },
  { name: "node dist/senses/voice-twilio-entry.js", effect: "private", summary: "Run a standalone Twilio phone bridge.", ax: { id: "cli:node dist/senses/voice-twilio-entry.js", group: "entry-points", effect: "write", when: "For local voice testing only: bridge Twilio calls to the agent through a tunnel given as --public-url.", errors: [missingAgent("dist/senses/voice-twilio-entry.js")] } },
]
