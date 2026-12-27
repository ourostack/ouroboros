"use strict";
var __createBinding = (this && this.__createBinding) || (Object.create ? (function(o, m, k, k2) {
    if (k2 === undefined) k2 = k;
    var desc = Object.getOwnPropertyDescriptor(m, k);
    if (!desc || ("get" in desc ? !m.__esModule : desc.writable || desc.configurable)) {
      desc = { enumerable: true, get: function() { return m[k]; } };
    }
    Object.defineProperty(o, k2, desc);
}) : (function(o, m, k, k2) {
    if (k2 === undefined) k2 = k;
    o[k2] = m[k];
}));
var __setModuleDefault = (this && this.__setModuleDefault) || (Object.create ? (function(o, v) {
    Object.defineProperty(o, "default", { enumerable: true, value: v });
}) : function(o, v) {
    o["default"] = v;
});
var __importStar = (this && this.__importStar) || (function () {
    var ownKeys = function(o) {
        ownKeys = Object.getOwnPropertyNames || function (o) {
            var ar = [];
            for (var k in o) if (Object.prototype.hasOwnProperty.call(o, k)) ar[ar.length] = k;
            return ar;
        };
        return ownKeys(o);
    };
    return function (mod) {
        if (mod && mod.__esModule) return mod;
        var result = {};
        if (mod != null) for (var k = ownKeys(mod), i = 0; i < k.length; i++) if (k[i] !== "default") __createBinding(result, mod, k[i]);
        __setModuleDefault(result, mod);
        return result;
    };
})();
Object.defineProperty(exports, "__esModule", { value: true });
exports.refreshInstalledLauncher = refreshInstalledLauncher;
exports.diagnoseOuroPath = diagnoseOuroPath;
exports.installOuroCommand = installOuroCommand;
const fs = __importStar(require("fs"));
const os = __importStar(require("os"));
const path = __importStar(require("path"));
const runtime_1 = require("../../nerves/runtime");
const ouro_recovery_launcher_1 = require("./ouro-recovery-launcher");
const WRAPPER_SCRIPT = ouro_recovery_launcher_1.OURO_WRAPPER_SCRIPT;
function writeWrapperScript(scriptPath, mkdirSync, writeFileSync, chmodSync, renameSync, existsSync, readFileSync) {
    const assets = (0, ouro_recovery_launcher_1.resolveOuroRecoveryLauncherAssets)();
    mkdirSync(path.dirname(scriptPath), { recursive: true });
    const launcherPath = path.join(path.dirname(scriptPath), "ouro-launcher.js");
    const launcherTempPath = `${launcherPath}.next-${process.pid}`;
    writeFileSync(launcherTempPath, assets.launcherScript, { mode: 0o755 });
    chmodSync(launcherTempPath, 0o755);
    renameSync(launcherTempPath, launcherPath);
    if (existsSync(launcherPath) && readFileSync(launcherPath, "utf8") !== assets.launcherScript) {
        throw new Error("failed to verify installed Ouro recovery launcher");
    }
    writeFileSync(scriptPath, assets.wrapperScript, { mode: 0o755 });
    chmodSync(scriptPath, 0o755);
}
/**
 * The unattended updater switches versions without touching `~/.ouro-cli/bin`, so each daemon that starts from an
 * installed version puts that version's launcher there. The launcher runs older versions too, so a rollback needs nothing.
 * Returns whether it replaced one. A daemon started from anywhere else, or a machine with no launcher, is left alone.
 */
function refreshInstalledLauncher(options) {
    const cliHome = path.join(options.homeDir, ".ouro-cli");
    const launcherPath = path.join(cliHome, "bin", "ouro-launcher.js");
    try {
        const versions = fs.realpathSync(path.join(cliHome, "versions"));
        if (!fs.realpathSync(options.runningFrom).startsWith(versions + path.sep))
            return false;
        if (fs.readFileSync(launcherPath, "utf8") === ouro_recovery_launcher_1.OURO_RECOVERY_LAUNCHER_SCRIPT)
            return false;
    }
    catch {
        return false;
    }
    const next = `${launcherPath}.next-${process.pid}`;
    try {
        fs.writeFileSync(next, ouro_recovery_launcher_1.OURO_RECOVERY_LAUNCHER_SCRIPT, { mode: 0o755 });
        fs.renameSync(next, launcherPath);
    }
    catch (error) {
        fs.rmSync(next, { recursive: true, force: true });
        (0, runtime_1.emitNervesEvent)({
            level: "warn",
            component: "daemon",
            event: "daemon.ouro_launcher_refresh_failed",
            message: "could not replace the ouro launcher with this version's",
            meta: { launcherPath, error: String(error) },
        });
        return false;
    }
    (0, runtime_1.emitNervesEvent)({
        component: "daemon",
        event: "daemon.ouro_launcher_refreshed",
        message: "replaced the ouro launcher with this version's",
        meta: { launcherPath },
    });
    return true;
}
function detectShellProfile(homeDir, shell, platform) {
    if (!shell)
        return null;
    const base = path.basename(shell);
    if (base === "zsh")
        return path.join(homeDir, ".zshrc");
    if (base === "bash") {
        // macOS uses .bash_profile; Linux/WSL uses .bashrc (the default
        // interactive shell config on Debian/Ubuntu). Writing to .bash_profile
        // on Linux often has no effect because non-login shells skip it.
        /* v8 ignore next -- ?? fallback: callers always pass platform from deps @preserve */
        const effectivePlatform = platform ?? process.platform;
        return effectivePlatform === "darwin"
            ? path.join(homeDir, ".bash_profile")
            : path.join(homeDir, ".bashrc");
    }
    if (base === "fish")
        return path.join(homeDir, ".config", "fish", "config.fish");
    return null;
}
function isBinDirInPath(binDir, envPath) {
    return envPath.split(path.delimiter).some((p) => p === binDir);
}
function samePath(a, b) {
    return path.resolve(a) === path.resolve(b);
}
function buildPathExportLine(binDir, shell) {
    const base = shell ? path.basename(shell) : /* v8 ignore next -- unreachable: only called when detectShellProfile returns non-null, which requires shell @preserve */ "";
    if (base === "fish") {
        return `\n# Added by ouro\nset -gx PATH ${binDir} $PATH\n`;
    }
    return `\n# Added by ouro\nexport PATH="${binDir}:$PATH"\n`;
}
function isWrapperCurrent(scriptPath, existsSync, readFileSync) {
    if (!existsSync(scriptPath))
        return false;
    try {
        return readFileSync(scriptPath, "utf-8") === WRAPPER_SCRIPT;
    }
    catch {
        return false;
    }
}
function isRecoveryLauncherCurrent(scriptPath, existsSync, readFileSync) {
    if (!existsSync(scriptPath))
        return false;
    try {
        return readFileSync(scriptPath, "utf-8") === ouro_recovery_launcher_1.OURO_RECOVERY_LAUNCHER_SCRIPT;
    }
    catch {
        return false;
    }
}
function isOwnedOuroLauncherPath(resolvedPath) {
    const normalized = path.normalize(resolvedPath);
    return (normalized.includes(`${path.sep}node_modules${path.sep}@ouro.bot${path.sep}cli${path.sep}`) ||
        normalized.includes(`${path.sep}node_modules${path.sep}ouro.bot${path.sep}`));
}
function isOwnedOuroLauncherContent(content) {
    return (content.includes("@ouro.bot/cli") ||
        content.includes("ouro.bot@latest") ||
        content.includes("ouro.bot@alpha") ||
        content.includes('exec npx --yes ouro.bot "$@"') ||
        content.includes("CurrentVersion/node_modules/@ouro.bot/cli") ||
        content.includes(".ouro-cli/bin/ouro-launcher.js"));
}
function canRepairShadowedLauncher(shadowPath, existsSync, readFileSync, realpathSync) {
    if (!existsSync(shadowPath))
        return false;
    try {
        if (isOwnedOuroLauncherPath(realpathSync(shadowPath)))
            return true;
    }
    catch {
        // Fall through to content detection below.
    }
    try {
        return isOwnedOuroLauncherContent(readFileSync(shadowPath, "utf-8"));
    }
    catch {
        return false;
    }
}
function repairShadowedLauncher(input) {
    if (!canRepairShadowedLauncher(input.shadowPath, input.existsSync, input.readFileSync, input.realpathSync)) {
        return null;
    }
    (0, runtime_1.emitNervesEvent)({
        component: "daemon",
        event: "daemon.ouro_path_shadow_repair_start",
        message: "repairing stale shadowed ouro launcher",
        meta: { shadowPath: input.shadowPath },
    });
    try {
        if (input.lstatSync(input.shadowPath).isSymbolicLink()) {
            input.unlinkSync(input.shadowPath);
        }
        input.writeFileSync(input.shadowPath, WRAPPER_SCRIPT, { mode: 0o755 });
        input.chmodSync(input.shadowPath, 0o755);
        (0, runtime_1.emitNervesEvent)({
            component: "daemon",
            event: "daemon.ouro_path_shadow_repair_end",
            message: "repaired stale shadowed ouro launcher",
            meta: { shadowPath: input.shadowPath },
        });
        return input.shadowPath;
    }
    catch (error) {
        (0, runtime_1.emitNervesEvent)({
            level: "warn",
            component: "daemon",
            event: "daemon.ouro_path_shadow_repair_error",
            message: "failed to repair stale shadowed ouro launcher",
            meta: {
                shadowPath: input.shadowPath,
                error: error instanceof Error ? error.message : String(error),
            },
        });
        return null;
    }
}
function firstOuroOnPath(envPath, existsSync) {
    for (const dir of envPath.split(path.delimiter)) {
        if (!dir)
            continue;
        const candidate = path.join(dir, "ouro");
        if (existsSync(candidate))
            return candidate;
    }
    return null;
}
function diagnoseOuroPath(deps) {
    const binDir = path.join(deps.homeDir, ".ouro-cli", "bin");
    const expectedPath = path.join(binDir, "ouro");
    const resolvedPath = firstOuroOnPath(deps.envPath, deps.existsSync);
    if (!resolvedPath) {
        return {
            status: "missing",
            expectedPath,
            resolvedPath: null,
            detail: `PATH does not resolve ouro; expected ${expectedPath}`,
            remediation: `add ${binDir} to PATH or open a new shell after ouro up updates your shell profile`,
        };
    }
    if (samePath(resolvedPath, expectedPath)) {
        return {
            status: "ok",
            expectedPath,
            resolvedPath,
            detail: `PATH resolves ouro to ${expectedPath}`,
            remediation: null,
        };
    }
    if (isWrapperCurrent(resolvedPath, deps.existsSync, deps.readFileSync)) {
        return {
            status: "ok",
            expectedPath,
            resolvedPath,
            detail: `PATH resolves ouro through a compatible wrapper at ${resolvedPath}`,
            remediation: null,
        };
    }
    const shadowDir = path.dirname(resolvedPath);
    return {
        status: "shadowed",
        expectedPath,
        resolvedPath,
        detail: `PATH resolves ouro to ${resolvedPath} before ${expectedPath}`,
        remediation: `move ${binDir} before ${shadowDir} in PATH, or remove/replace ${resolvedPath} after confirming it is the stale ouro launcher`,
    };
}
function installOuroCommand(deps = {}) {
    /* v8 ignore start -- dep defaults: only used in real runtime, tests always inject @preserve */
    const platform = deps.platform ?? process.platform;
    const homeDir = deps.homeDir ?? os.homedir();
    const existsSync = deps.existsSync ?? fs.existsSync;
    const mkdirSync = deps.mkdirSync ?? fs.mkdirSync;
    const writeFileSync = deps.writeFileSync ?? fs.writeFileSync;
    const readFileSync = deps.readFileSync ?? ((p, enc) => fs.readFileSync(p, enc));
    const appendFileSync = deps.appendFileSync ?? fs.appendFileSync;
    const chmodSync = deps.chmodSync ?? fs.chmodSync;
    const realpathSync = deps.realpathSync ?? fs.realpathSync;
    const lstatSync = deps.lstatSync ?? fs.lstatSync;
    const unlinkSync = deps.unlinkSync ?? fs.unlinkSync;
    const renameSync = deps.renameSync ?? fs.renameSync;
    const envPath = deps.envPath ?? process.env.PATH ?? "";
    const shell = deps.shell ?? process.env.SHELL;
    /* v8 ignore stop */
    if (platform === "win32") {
        (0, runtime_1.emitNervesEvent)({
            component: "daemon",
            event: "daemon.ouro_path_install_skip",
            message: "skipped ouro PATH install on Windows",
            meta: { platform },
        });
        return { installed: false, scriptPath: null, pathReady: false, shellProfileUpdated: null, skippedReason: "windows", repairedOldLauncher: false };
    }
    // Ensure ~/.ouro-cli/ directory layout exists
    if (deps.ensureCliLayout) {
        deps.ensureCliLayout();
    }
    const binDir = path.join(homeDir, ".ouro-cli", "bin");
    const scriptPath = path.join(binDir, "ouro");
    const recoveryLauncherPath = path.join(binDir, "ouro-launcher.js");
    const oldScriptPath = path.join(homeDir, ".local", "bin", "ouro");
    const resolvePath = () => diagnoseOuroPath({ homeDir, envPath, existsSync, readFileSync });
    const modernCurrent = isWrapperCurrent(scriptPath, existsSync, readFileSync)
        && isRecoveryLauncherCurrent(recoveryLauncherPath, existsSync, readFileSync);
    const oldExists = existsSync(oldScriptPath);
    const oldCurrent = oldExists && isWrapperCurrent(oldScriptPath, existsSync, readFileSync);
    // ── Repair old ~/.local/bin/ouro launcher ──
    // If the old launcher exists with stale content it can shadow the modern
    // path and cause the wrong CLI version to run.  Overwrite it with the
    // current wrapper so both paths resolve to ~/.ouro-cli/CurrentVersion.
    let repairedOldLauncher = false;
    if (oldExists && !oldCurrent) {
        (0, runtime_1.emitNervesEvent)({
            component: "daemon",
            event: "daemon.ouro_path_repair_old",
            message: "repairing stale old launcher at ~/.local/bin/ouro",
            meta: { oldScriptPath },
        });
        try {
            writeFileSync(oldScriptPath, WRAPPER_SCRIPT, { mode: 0o755 });
            chmodSync(oldScriptPath, 0o755);
            repairedOldLauncher = true;
        }
        catch {
            // Best effort — old launcher repair failure must not block modern install
        }
    }
    // ── Fast-path: modern wrapper already current ──
    if (modernCurrent) {
        let pathResolution = resolvePath();
        const repairedShadowedLauncherPath = pathResolution.status === "shadowed" && pathResolution.resolvedPath
            ? repairShadowedLauncher({
                shadowPath: pathResolution.resolvedPath,
                existsSync,
                readFileSync,
                writeFileSync,
                chmodSync,
                realpathSync,
                lstatSync,
                unlinkSync,
            })
            : null;
        if (repairedShadowedLauncherPath) {
            pathResolution = resolvePath();
        }
        if (pathResolution.status === "shadowed") {
            (0, runtime_1.emitNervesEvent)({
                level: "warn",
                component: "daemon",
                event: "daemon.ouro_path_shadowed",
                message: "PATH resolves ouro to a stale external launcher",
                meta: { resolvedPath: pathResolution.resolvedPath, expectedPath: pathResolution.expectedPath, remediation: pathResolution.remediation },
            });
        }
        (0, runtime_1.emitNervesEvent)({
            component: "daemon",
            event: "daemon.ouro_path_install_skip",
            message: "ouro command already installed",
            meta: { scriptPath, pathStatus: pathResolution.status, resolvedPath: pathResolution.resolvedPath },
        });
        return {
            installed: false,
            scriptPath,
            pathReady: isBinDirInPath(binDir, envPath),
            shellProfileUpdated: null,
            skippedReason: "already-installed",
            repairedOldLauncher,
            repairedShadowedLauncherPath,
            pathResolution,
        };
    }
    (0, runtime_1.emitNervesEvent)({
        component: "daemon",
        event: "daemon.ouro_path_install_start",
        message: existsSync(scriptPath) ? "repairing stale ouro wrapper script" : "installing ouro command to PATH",
        meta: { scriptPath, binDir },
    });
    try {
        if (!modernCurrent) {
            writeWrapperScript(scriptPath, mkdirSync, writeFileSync, chmodSync, renameSync, existsSync, readFileSync);
        }
    }
    catch (error) {
        (0, runtime_1.emitNervesEvent)({
            level: "warn",
            component: "daemon",
            event: "daemon.ouro_path_install_error",
            message: "failed to install ouro command",
            meta: { error: error instanceof Error ? error.message : /* v8 ignore next -- defensive: non-Error catch branch @preserve */ String(error) },
        });
        return { installed: false, scriptPath: null, pathReady: false, shellProfileUpdated: null, skippedReason: error instanceof Error ? error.message : /* v8 ignore next -- defensive @preserve */ String(error), repairedOldLauncher };
    }
    // Check if ~/.ouro-cli/bin is already in PATH
    const pathReady = isBinDirInPath(binDir, envPath);
    let shellProfileUpdated = null;
    if (!pathReady) {
        const profilePath = detectShellProfile(homeDir, shell, platform);
        if (profilePath) {
            try {
                let existing = "";
                try {
                    existing = readFileSync(profilePath, "utf-8");
                }
                catch {
                    // Profile doesn't exist yet — that's fine, we'll create it
                }
                if (!existing.includes(binDir)) {
                    appendFileSync(profilePath, buildPathExportLine(binDir, shell));
                    shellProfileUpdated = profilePath;
                }
            }
            catch (error) {
                (0, runtime_1.emitNervesEvent)({
                    level: "warn",
                    component: "daemon",
                    event: "daemon.ouro_path_profile_error",
                    message: "failed to update shell profile for PATH",
                    meta: { profilePath, error: error instanceof Error ? error.message : /* v8 ignore next -- defensive: non-Error catch branch @preserve */ String(error) },
                });
            }
        }
    }
    let pathResolution = resolvePath();
    const repairedShadowedLauncherPath = pathResolution.status === "shadowed" && pathResolution.resolvedPath
        ? repairShadowedLauncher({
            shadowPath: pathResolution.resolvedPath,
            existsSync,
            readFileSync,
            writeFileSync,
            chmodSync,
            realpathSync,
            lstatSync,
            unlinkSync,
        })
        : null;
    if (repairedShadowedLauncherPath) {
        pathResolution = resolvePath();
    }
    if (pathResolution.status === "shadowed") {
        (0, runtime_1.emitNervesEvent)({
            level: "warn",
            component: "daemon",
            event: "daemon.ouro_path_shadowed",
            message: "PATH resolves ouro to a stale external launcher",
            meta: { resolvedPath: pathResolution.resolvedPath, expectedPath: pathResolution.expectedPath, remediation: pathResolution.remediation },
        });
    }
    (0, runtime_1.emitNervesEvent)({
        component: "daemon",
        event: "daemon.ouro_path_install_end",
        message: "ouro command installed",
        meta: {
            scriptPath,
            pathReady,
            shellProfileUpdated,
            oldScriptPath: oldExists ? oldScriptPath : null,
            repairedShadowedLauncherPath,
            pathStatus: pathResolution.status,
            resolvedPath: pathResolution.resolvedPath,
        },
    });
    return {
        installed: true,
        scriptPath,
        pathReady,
        shellProfileUpdated,
        repairedOldLauncher,
        repairedShadowedLauncherPath,
        pathResolution,
    };
}
