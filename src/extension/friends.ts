/**
 * What a product built on the harness uses from `@ouro.bot/friends`. npm keeps that package inside the harness's own
 * folder, where a product can't import it, and a second copy would not share its records.
 */
export { FileFriendStore, getChannelCapabilities } from "@ouro.bot/friends"
export type { FriendRecord, TrustLevel } from "@ouro.bot/friends"
