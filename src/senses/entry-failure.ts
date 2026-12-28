import { emitNervesEvent } from "../nerves/runtime"

/** What a failing sense tells the daemon over IPC just before it exits; the daemon puts it in its own log. */
export const EXIT_REASON_MESSAGE = "ouro.exitReason"

/**
 * Ends a sense that failed, after telling the daemon why. The daemon keeps none of a sense's output, and the exit beats
 * the sense's own log to disk, so without this the reason is lost and the daemon's log says only "exited, code 1".
 */
export function exitSense(entry: string, label: string, agentName: string, error: unknown): void {
  const reason = error instanceof Error ? error.message : String(error)
  emitNervesEvent({
    level: "error",
    component: "senses",
    event: "senses.entry_error",
    message: `${label} entrypoint failed`,
    meta: { entry, agentName, error: reason },
  })
  // eslint-disable-next-line no-console -- fatal startup guard for sense process
  console.error(reason)
  const exit = (): void => { process.exit(1) }
  // The callback also runs when the message can't be sent, so a daemon that is gone never keeps the sense alive.
  if (process.connected && process.send) process.send({ type: EXIT_REASON_MESSAGE, reason }, undefined, undefined, exit)
  else exit()
}
