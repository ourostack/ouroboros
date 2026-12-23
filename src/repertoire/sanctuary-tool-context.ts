import type { UnraidRestartExecution } from "./unraid-restart"

/** What the Butler's tools reach the house through: its Unraid server, downloads and media, each read or changed live. */
export interface SanctuaryHouseRuntime {
  listContainers(): Promise<unknown>;
  getContainerLogs(args: { container: string; tailLines: number }): Promise<unknown>;
  getStorage(): Promise<unknown>;
  getDisks(): Promise<unknown>;
  getNotifications(): Promise<unknown>;
  getSystem(): Promise<unknown>;
  getInstallState(): Promise<unknown>;
  checkServices(): Promise<unknown>;
  getDownloadQueue(): Promise<unknown>;
  getMediaOptimization(): Promise<unknown>;
  searchMediaCatalog(args: { query?: string; limit?: number }): Promise<unknown>;
  resumeDownloadQueue(): Promise<unknown>;
  restartContainer(args: { container: string }, execution?: UnraidRestartExecution): Promise<unknown>;
  /** Settles restarts that were still in flight when the Butler last stopped. */
  recoverRoutineActions?(): Promise<unknown>;
}

// The Butler's own field on core's tool context. Core carries it to the tools without naming it.
declare module "../heart/product/types" {
  interface ProductToolContext {
    sanctuary?: SanctuaryHouseRuntime
  }
}
