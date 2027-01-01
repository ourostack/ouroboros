import { expect } from "vitest"

const PIECES = 20
// 5x: a guess between 1x, for work in step with its input, and the 20x that quadratic work costs in one piece.
const MOST = 5
// 100 ms: a guess, so that work too short to measure (Windows counts in steps of about 16 ms) isn't compared by its noise.
const SLACK_MS = 100

function processorMs(work: () => void): number {
  const from = process.cpuUsage()
  work()
  const { user, system } = process.cpuUsage(from)
  return (user + system) / 1_000
}

/**
 * Expects `work` on one long input to cost about as much as on the same length in pieces.
 *
 * It counts this process's processor time, which stands still while a busy machine runs something else, and compares
 * it with the same work done smaller, so a slow machine counts for nothing either. Waiting costs no processor time:
 * this can't show that something didn't wait. Nothing can interrupt `work`, so choose a length that also ends, within
 * seconds, with the fault you guard against.
 */
export function expectLinearTime(work: (length: number) => void, length: number, pieces = PIECES): void {
  const inPieces = processorMs(() => { for (let piece = 0; piece < pieces; piece += 1) work(length / pieces) })
  const whole = processorMs(() => work(length))
  expect(whole, `processor time in ms for a length of ${length}; in ${pieces} pieces it took ${inPieces}`).toBeLessThan(inPieces * MOST + SLACK_MS)
}
