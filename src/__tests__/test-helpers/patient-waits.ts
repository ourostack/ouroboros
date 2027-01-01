import { vi } from "vitest"

// Vitest gives `vi.waitFor` and `vi.waitUntil` one second and has no setting for it. A busy runner can stall for
// longer, which failed tests with nothing wrong in them (#5727). A wait ends as soon as its check passes, so this
// only delays the failure of a test that is broken. A limit written in the test still wins.
// 30 s: slugger-mini-refused-answered 2026-12-31, half a test's limit, so the wait says what it missed first; healthy turns have stood still for up to 6 s on a Windows runner (d5c53de4e1), the margin is a guess
export const PATIENCE_MS = 30_000

type WaitOptions = Parameters<typeof vi.waitFor>[1]
const patient = (options: WaitOptions) => (typeof options === "number" ? options : { timeout: PATIENCE_MS, ...options })

const { waitFor, waitUntil } = vi
vi.waitFor = (check, options) => waitFor(check, patient(options))
vi.waitUntil = (check, options) => waitUntil(check, patient(options))
