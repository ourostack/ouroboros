// Starts the census child so that everything it starts can be stopped with it, on every system. Linux and macOS have
// process groups, but a process can leave its group, so the system's list of processes finds those by their parent and by
// the run's own HOME. Windows has no groups; there job.ps1 runs the child in a job object, which ends with it.
import { execFile, type ChildProcess } from "node:child_process";
import { readFileSync, readdirSync } from "node:fs";
import { dirname, join } from "node:path";
import { setImmediate as turn, setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

const HERE = dirname(fileURLToPath(import.meta.url));
/** How long finding and stopping what the child started may take. */
const STOP_MS = 30_000;

export interface Launch {
  file: string;
  args: string[];
  env: Record<string, string>;
  /** Its own process group, which only Linux and macOS have. */
  detached: boolean;
  /** The line the launcher writes to stderr as it starts the child, or null when `file` is the child itself. */
  started: string | null;
}

/** One argument as Windows programs split their command line: quoted, with the backslashes before a quote doubled. */
export function quoteWindowsArg(arg: string): string {
  if (/^[^\s"]+$/.test(arg)) return arg;
  return `"${arg.replace(/(\\*)"/g, '$1$1\\"').replace(/(\\+)$/, "$1$1")}"`;
}

/** How to start `node <args>` so `stopWalkers` can end it and all it started. */
export function launchWalkers(node: string, args: string[], env: Record<string, string>, platform: string = process.platform): Launch {
  if (platform !== "win32") return { file: node, args, env, detached: true, started: null };
  // Read as text, because a machine's policy can refuse to run a script file that isn't signed.
  return {
    file: join(process.env.SystemRoot ?? "C:\\Windows", "System32", "WindowsPowerShell", "v1.0", "powershell.exe"),
    args: ["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", "& ([ScriptBlock]::Create([IO.File]::ReadAllText($env:OURO_CENSUS_JOB)))"],
    env: { ...env, OURO_CENSUS_JOB: join(HERE, "job.ps1"), OURO_CENSUS_NODE: node, OURO_CENSUS_ARGS: args.map(quoteWindowsArg).join(" ") },
    detached: false,
    started: "ax-census: starting the walkers\n",
  };
}

export interface Listed {
  pid: number;
  parent: number;
  /** Its process group. */
  group: number;
  /** Its environment, and on macOS its command before that. */
  text: string;
}

function readProc(pid: string, file: string): string {
  try {
    return readFileSync(`/proc/${pid}/${file}`, "utf8");
  } catch {
    // It has ended, or it is another user's.
    return "";
  }
}

/** Every process in /proc that hasn't ended, or null when they can't all be read in time. */
export async function listProc(ms: number): Promise<Listed[] | null> {
  const until = Date.now() + ms;
  try {
    const listed: Listed[] = [];
    for (const pid of readdirSync("/proc").filter((name) => /^\d+$/.test(name))) {
      if (Date.now() >= until) throw new Error("out of time");
      const stat = /.*\) ([^Z]) (\d+) (\d+)/s.exec(readProc(pid, "stat"));
      if (stat) listed.push({ pid: Number(pid), parent: Number(stat[2]), group: Number(stat[3]), text: readProc(pid, "environ") });
      // An interrupt is heard only between turns.
      await turn();
    }
    return listed;
  } catch {
    return null;
  }
}

/** Every process `ps` lists that hasn't ended, or null when it didn't list them all in time: a row cut short can name another process. It is the system's own `ps`, without the census's environment, so nothing on PATH runs with a person's credentials. */
export async function listPs(ms: number, ps = "/bin/ps"): Promise<Listed[] | null> {
  try {
    const { stdout } = await promisify(execFile)(ps, ["-A", "-E", "-ww", "-o", "pid=,ppid=,pgid=,stat=,command="], { env: {}, encoding: "utf8", maxBuffer: 256 * 1024 * 1024, timeout: ms, killSignal: "SIGKILL" });
    return [...stdout.matchAll(/^ *(\d+) +(\d+) +(\d+) +([^Z\s]\S*)(.*)$/gm)].map((m) => ({ pid: Number(m[1]), parent: Number(m[2]), group: Number(m[3]), text: m[5]! }));
  } catch {
    return null;
  }
}

/** Finds the run's own `home` as a variable in a process's environment, never as an argument: someone may be reading that folder. `ps` rewrites letters that aren't ASCII. */
function inHome(home: string): RegExp {
  const path = home.replace(/[\\^$.*+?()[\]{}|]/g, "\\$&").replace(/[^\0-\x7f]+/g, ".+?");
  return new RegExp(`(?:^|[\\s\\0])(?:HOME|TMPDIR|OURO_CENSUS_HOME)=${path}(?:[\\s\\0/]|$)`);
}

/** Whether the signal was sent. It isn't when the process has ended, or is another user's. */
function send(pid: number, signal: NodeJS.Signals): boolean {
  try {
    return process.kill(pid, signal);
  } catch {
    return false;
  }
}

const INTERRUPTS = ["SIGINT", "SIGTERM", "SIGHUP", "SIGQUIT"] as const;

/**
 * Stop the child and everything it started, and return what to tell the reader when that can't be confirmed. `home` is
 * the run's own HOME, which what it starts inherits (guard.mjs adds it where a walker clears the environment).
 *
 * Each process is frozen before any is killed: a frozen one starts nothing, keeps its children findable by their parent,
 * and keeps its id. One is killed once, and only when a second list still says it is the run's, since an id in an old
 * list may by then be another process's. Whatever ends the stop early, an interrupt too, leaves nothing frozen.
 */
export async function stopWalkers(child: ChildProcess, home: string, platform: string = process.platform, list: (ms: number) => Promise<Listed[] | null> = platform === "linux" ? listProc : listPs, stopMs = STOP_MS): Promise<string | null> {
  // Ending the launcher closes the job, and Windows ends every process in it.
  if (platform === "win32") {
    child.kill("SIGKILL");
    return null;
  }
  const until = Date.now() + stopMs;
  const mark = inHome(home);
  const frozen = new Set<number>();
  const killed = new Set<number>();
  let members = new Set<number>();
  let group: number | null = null;
  const killGroup = () => {
    if (group !== null) send(-group, "SIGKILL");
    group = null;
  };
  const letGo = () => {
    killGroup();
    for (const pid of frozen) if (!killed.has(pid)) send(pid, "SIGCONT");
  };
  const interrupted = (signal: NodeJS.Signals) => {
    letGo();
    unhook();
    process.kill(process.pid, signal);
  };
  const unhook = () => INTERRUPTS.forEach((signal) => process.off(signal, interrupted));
  INTERRUPTS.forEach((signal) => process.on(signal, interrupted));
  try {
    // A frozen member keeps the group's id. An empty group's id can go to another process, so then there is no group.
    if (send(-child.pid!, "SIGSTOP")) group = child.pid!;
    for (;;) {
      const all = await list(Math.max(1, until - Date.now()));
      if (all === null) {
        // A timer can fire just before its time.
        const late = Date.now() + 50 >= until;
        const loose = [...frozen].filter((pid) => !killed.has(pid) && !members.has(pid));
        return `ax-census: couldn't list this machine's processes${late ? ` within ${stopMs / 1000} seconds` : ""}, so one a walker started may still be running. ${
          late ? "A machine this busy can't confirm it: run the census again when it is less busy" : `The census reads ${platform === "linux" ? "/proc" : "/bin/ps"}, which a sandbox can refuse: run it where that is allowed`
        }${loose.length === 0 ? "" : `. It found these and let them go, and some may not be the run's: ${loose.join(", ")}`}`;
      }
      members = new Set(all.filter((p) => p.group === group).map((p) => p.pid));
      const ours = new Set(all.filter((p) => !killed.has(p.pid) && (p.group === group || mark.test(p.text))).map((p) => p.pid));
      // A set's loop also visits what is added during it, so this reaches every depth.
      for (const parent of ours) for (const p of all) if (p.parent === parent && !killed.has(p.pid)) ours.add(p.pid);
      const fresh = [...ours].filter((pid) => !frozen.has(pid));
      for (const pid of fresh) {
        frozen.add(pid);
        send(pid, "SIGSTOP");
      }
      if (fresh.length === 0) {
        for (const pid of frozen) {
          if (ours.has(pid) || killed.has(pid)) continue;
          send(pid, "SIGCONT");
          frozen.delete(pid);
        }
        // The last found first: a parent's end can wake a frozen child.
        for (const pid of [...ours].reverse()) {
          killed.add(pid);
          send(pid, "SIGKILL");
        }
        killGroup();
      }
      const left = all.filter((p) => frozen.has(p.pid)).map((p) => p.pid);
      if (left.length === 0) return null;
      if (Date.now() >= until) return `ax-census: these processes a walker started may still be running: ${left.join(", ")}`;
      if (fresh.length === 0) await sleep(20);
    }
  } finally {
    letGo();
    unhook();
  }
}
