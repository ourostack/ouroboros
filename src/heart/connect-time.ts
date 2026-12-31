/**
 * How long each of a server's addresses gets to connect, for every request this process makes, `fetch` included.
 *
 * Node gives each 250 ms and then drops it for the next, so on a busy machine a healthy server can miss with all of
 * them. An address that never answers now costs up to this long before the next is tried.
 *
 * Imported for this effect by each entry point that makes requests, and by the vault client for whoever loads it alone.
 */
import { setDefaultAutoSelectFamilyAttemptTimeout } from "node:net"

// 2.5 s: #4992 2026-12-29, 12 of 12 vault requests connected on a Mac at load 210-275, where 250 ms got none; measured
setDefaultAutoSelectFamilyAttemptTimeout(2_500)
