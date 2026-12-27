import * as fs from "node:fs"
import * as path from "node:path"

import { writeFileAtomicSync } from "../../heart/atomic-file"
import { emitNervesEvent } from "../../nerves/runtime"

/**
 * Orca takes no environment for an agent it launches, so the OURO_TURN of the turn that started a coding session is kept
 * under the names Orca gives the session's pane in every process there: its terminal handle, known when the launch
 * returns, and its pane key, which outlives the handle when Orca restarts. Each name has a file of its own because every
 * process of an agent rewrites orca-sessions.json from its own memory, which would drop another's. Orca never reuses a
 * name, so the files stay.
 */
const TURNS_FOLDER = "orca-turns"

/** `codingState` is the agent's state/coding folder. */
const turnFile = (codingState: string, paneName: string): string => path.join(codingState, TURNS_FOLDER, encodeURIComponent(paneName))

export function keepOrcaPaneTurn(codingState: string, paneName: string, turn: string): void {
  writeFileAtomicSync(turnFile(codingState, paneName), turn)
}

/** The OURO_TURN kept for the pane this process runs in, or undefined when Ouro started no coding session there. */
export function orcaPaneTurn(bundlesRoot: string, env: NodeJS.ProcessEnv = process.env): string | undefined {
  const names = [env.ORCA_TERMINAL_HANDLE, env.ORCA_PANE_KEY, env.ORCA_AGENT_PANE].filter((name): name is string => Boolean(name))
  if (names.length === 0 || !fs.existsSync(bundlesRoot)) return undefined
  const file = fs.readdirSync(bundlesRoot)
    .flatMap((bundle) => names.map((name) => turnFile(path.join(bundlesRoot, bundle, "state", "coding"), name)))
    .find((candidate) => fs.existsSync(candidate))
  if (file === undefined) return undefined
  try {
    return fs.readFileSync(file, "utf-8")
  } catch (error) {
    emitNervesEvent({
      level: "warn",
      component: "repertoire",
      event: "repertoire.orca_pane_turn_unreadable",
      message: "could not read the turn kept for this Orca pane; it counts as a friend's at most",
      meta: { path: file, reason: error instanceof Error ? error.message : String(error) },
    })
    return "unreadable"
  }
}
