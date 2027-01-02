//! `ouro-v2 doctor`'s report, and the lines it prints: is this agent working for the people who
//! talk to it?
//!
//! [`report`] is the one place the report is put together (the `doctor` command, chat's
//! `/doctor` and `doctor --fix` all use it). [`lines`] reads only the report's JSON, so a report
//! fetched from another machine prints the same lines: one per sense, one for the model lanes,
//! one per piece of stuck work or failing plugin, the rest of the bundle and the build each
//! binary runs. Each red line says what is broken and who fixes it.

use crate::ax::TOOL_NAME;
use crate::doctor_fix::STATE_PERMISSIONS_LOOSE;
use ouro_core::exec::OutputOnceEnded;
use ouro_core::ouro_cli::{agent_word, path_word, shell_word};
use ouro_daemon::credentials::SECOND_COPILOT;
use ouro_daemon::hands::desk::BROWSER;
use ouro_daemon::heart::launchd;
use ouro_daemon::nerves::sense_checks::codes::{
    SENSE_ANSWERS_SLOW, SENSE_MESSAGE_UNANSWERED, SENSE_MODEL_REJECTED, SENSE_SENDS_UNCONFIRMED,
};
use ouro_daemon::providers::SIGN_IN_ENDS_SOON_MS;
use ouro_daemon::providers::{LaneProbe, NONE_REACHED, Silence, lane_probe_diagnostics};
use ouro_daemon::senses::peers::SIGN_IN_ENDS;
use ouro_daemon::{
    Daemon, HABIT_CANNOT_RUN, HABIT_LATE, PLUGIN_CHECK,
    nerves::{imessage_health, plugin_health},
};
use ouro_mind::{Diagnostic, RepairActor, Severity};
use serde_json::{Value, json};
use std::path::Path;

#[cfg(any(test, target_os = "macos"))]
mod login;

/// Every finding a doctor report can hold, gathered: bundle, lanes and their live `/models`
/// offer, plugins, sandbox, launchd, each enabled sense and stuck runtime work.
/// With `probe`, each model in each lane's chain is also called once, live, and each green
/// sense runs its own round trip ([`probe_senses`]).
pub(crate) fn report(daemon: &Daemon, agent: &str, probe: bool) -> Value {
    report_in(crate::user_home_dir().as_deref(), daemon, agent, probe)
}

/// [`report`] for a machine whose home is `home`.
pub(crate) fn report_in(home: Option<&Path>, daemon: &Daemon, agent: &str, probe: bool) -> Value {
    report_with(
        home,
        daemon,
        agent,
        probe,
        ProviderChecks {
            offers: Daemon::model_offer_diagnostics,
            ask_models: |d: &Daemon| d.probe_lane_models(&|_, _| true),
            sign_ins: &daemon.sign_in_context(),
        },
        &crate::doctor_build::gh_api,
        &crate::doctor_progress::checking,
    )
}

fn installed_tag(
    auto_update: bool,
    job: crate::launchd_check::UpdateJob,
    status: Option<&Value>,
    local_tag: impl FnOnce() -> Option<String>,
) -> Option<String> {
    // A different CLI can ask about this agent. Only a matching job ties a health-only
    // response to this executable; an explicitly unknown build stays unknown.
    if !auto_update && let Some(status) = status {
        if status["installed_build_unknown"] == true {
            return None;
        }
        if status.get("installed_engine").is_some()
            || job != crate::launchd_check::UpdateJob::Loaded
        {
            return status["installed_engine"]["version"]
                .as_str()
                .map(str::to_owned);
        }
    }
    local_tag()
}

/// How `ouro-v2` and `ouro` keep themselves up to date on this machine.
fn add_updates(
    daemon: &Daemon,
    home: Option<&Path>,
    status: Option<&Value>,
    update_job: crate::launchd_check::UpdateJob,
    launchctl: launchd::Runner<'_>,
    data: &mut Value,
) {
    let auto_update = daemon.bundle().agent.auto_update;
    let installed = installed_tag(auto_update, update_job, status, || {
        std::env::current_exe()
            .ok()
            .and_then(|exe| ouro_daemon::installation::Record::read(&exe))
            .and_then(|record| record.tag)
    });
    let mut state = crate::auto_update::read_state(home);
    // Only what launchd's job is doing now, not what one that died left there.
    state.restarting = crate::auto_update::restarting(state.clone(), launchctl);
    let update = crate::auto_update::line(
        auto_update,
        update_job,
        installed.as_deref(),
        &state,
        crate::updater::default_install_dir()
            .ok()
            .and_then(|dir| crate::previous::hold(&dir, daemon.clock().now_ms()))
            .as_ref(),
    );
    if !update.ok {
        data["ok"] = json!(false);
    }
    data["auto_update"] = update.to_json();
    if let Some(ouro) = home.and_then(|home| crate::ouro_update::line(home, launchctl)) {
        if !ouro.ok {
            data["ok"] = json!(false);
        }
        data["auto_update_ouro"] = ouro.to_json();
    }
}

/// Whether BlueBubbles, at `app`, still has our fixes, for an agent that texts through this Mac.
fn add_bluebubbles_fixes(
    home: Option<&Path>,
    app: &Path,
    redact: impl Fn(&str) -> String,
    data: &mut Value,
) {
    use crate::doctor_bluebubbles::{line, texts_here};
    let home = home.filter(|_| texts_here(data));
    if let Some(fixes) = home.and_then(|home| line(home, app, redact)) {
        if !fixes.ok {
            data["ok"] = json!(false);
        }
        data["bluebubbles_fixes"] = fixes.to_json();
    }
}

pub(super) struct ProviderChecks<'a, Offers, AskModels> {
    pub offers: Offers,
    pub ask_models: AskModels,
    pub sign_ins: &'a ouro_providers::BuildContext,
}

/// [`report`] with its live calls handed in.
/// `checking` hears each check as it starts, with what was found before it.
#[allow(clippy::too_many_arguments)]
pub(super) fn report_with(
    home: Option<&Path>,
    daemon: &Daemon,
    agent: &str,
    probe: bool,
    providers: ProviderChecks<
        '_,
        impl FnOnce(&Daemon) -> Vec<Diagnostic>,
        impl FnOnce(&Daemon) -> Vec<ouro_daemon::providers::LaneProbe>,
    >,
    github: crate::doctor_build::Github<'_>,
    checking: &dyn Fn(&str, &Value),
) -> Value {
    let ProviderChecks {
        offers,
        ask_models,
        sign_ins,
    } = providers;
    checking("its running daemon", &Value::Null);
    let database = database_lock(daemon.bundle().root());
    if let Some((pid, false)) = database {
        let mut data = json!({"ok": false, "database": {"pid": pid, "locked": false}});
        let lost = Diagnostic::new(
            Severity::Error,
            DATABASE_LOCK_LOST,
            format!(
                "the daemon (pid {pid}) has lost its lock on state/ouro.db, so the next process to open the database can crash it or lose what it writes; doctor's other checks open it, so they were skipped"
            ),
            RepairActor::AgentRunnable,
            format!(
                "run `ouro-v2 restart --bundle {}`, then doctor again; the new daemon takes the lock",
                path_word(daemon.bundle().root())
            ),
        );
        crate::doctor_fix::add_findings(&mut data, &[lost]);
        crate::copy_inventory::add(&mut data, daemon, daemon.clock().now_ms());
        return data;
    }
    let crate::LiveStatus { status, silent } = crate::live_status_for(daemon.bundle().root());
    let restarting = crate::auto_update::restarting_now(home);
    checking("its bundle, senses and stuck work", &Value::Null);
    let mut data = bundle_report(daemon, status.as_ref(), restarting.as_ref());
    if let Some((pid, _)) = database {
        data["database"] = json!({"pid": pid, "locked": true});
    }
    let unasked = silent
        .as_ref()
        .map(|_| json!({"senses": {"daemon_silent": true}}));
    let live = status.as_ref().or(unasked.as_ref());
    imessage_health::extend_doctor(daemon, live, &mut data);
    checking("its launchd job", &data);
    let update_job =
        crate::launchd_check::extend_doctor(agent, daemon.bundle().root(), home, &mut data);
    crate::push_line_check::extend_doctor(&mut data);
    if let Some(failed) = crate::restart_cli::last_failure(daemon.bundle().root()) {
        if failed.severity == ouro_mind::Severity::Error {
            data["ok"] = json!(false);
        }
        crate::doctor_fix::add_findings(&mut data, &[failed]);
    }
    checking("for updates", &data);
    add_updates(daemon, home, live, update_job, &launchd::system, &mut data);
    let held = status.as_ref().map(|s| &s["credentials_held"]);
    let over_ssh = std::env::var_os("SSH_CONNECTION").is_some();
    checking("which models are offered", &data);
    let unoffered: Vec<_> = offers(daemon)
        .into_iter()
        .filter(|d| match d.code.as_str() {
            "lane_credential_not_stored" => probe || unheld(held, d),
            // An ssh login can't open the login keychain, whatever the daemon can.
            "lane_credential_unreadable" => !over_ssh || unheld(held, d),
            _ => true,
        })
        .collect();
    if !unoffered.is_empty() {
        data["ok"] = json!(false);
    }
    crate::doctor_fix::add_findings(&mut data, &unoffered);
    let instead = vault_instead_findings(daemon, status.as_ref());
    crate::doctor_fix::add_findings(&mut data, &instead);
    let lane = |l: &ouro_mind::Lane| json!({"provider": l.provider, "model": l.model, "complete": l.is_complete()});
    let agent_cfg = &daemon.bundle().agent;
    let real = agent_cfg.outward.provider.as_deref() != Some(crate::SYNTHETIC_PROVIDER);
    data["lanes"] = json!({"outward": lane(&agent_cfg.outward), "inner": lane(&agent_cfg.inner)});
    for shared in ouro_daemon::providers::backups_on_the_same_sign_in(agent_cfg) {
        data["lanes"][shared.lane]["backups_share_sign_in"] = json!(shared.says());
    }
    if probe {
        checking("where its sign-ins are kept", &data);
        let mut found = crate::doctor_custody::probe(daemon, sign_ins, &mut data);
        // After the probe opened the vault, which makes the second copy.
        if let Some(kept) = UnlockKept::find(
            &agent_cfg.vault,
            home,
            daemon.bundle().root(),
            &keychain_has_vault_unlock,
        ) {
            data["vault_unlock_kept"] = json!(kept.places());
            found.extend(kept.custody(&agent_cfg.name, daemon.bundle().root()));
        }
        #[cfg(target_os = "macos")]
        if real {
            login::probe(&mut data);
        }
        if !found.is_empty() {
            data["ok"] = json!(false);
            crate::doctor_fix::add_findings(&mut data, &found);
        }
    }
    use ouro_daemon::senses::peers::this_kvm;
    if probe {
        checking("that each model answers", &data);
        let probes = ask_models(daemon);
        // A model never asked for want of a credential already has that credential's finding.
        let said = |p: &LaneProbe| {
            let credential = format!("`{}` credential", p.provider);
            p.answered
                .as_ref()
                .is_err_and(|e| e.cause == Silence::NotBuilt)
                && unoffered.iter().any(|d| {
                    d.code.starts_with("lane_credential_") && d.message.contains(&credential)
                })
        };
        let unsaid: Vec<_> = probes.iter().filter(|p| !said(p)).cloned().collect();
        let failed = lane_probe_diagnostics(
            &ouro_core::ouro_cli::agent_word(daemon.bundle().root()),
            &unsaid,
        );
        if !failed.is_empty() {
            data["ok"] = json!(false);
        }
        crate::doctor_fix::add_findings(&mut data, &failed);
        data["probe"] = json!({"lanes": probes.iter().map(|p| json!({
            "lane": p.lane, "provider": p.provider, "model": p.model, "fallback": p.fallback,
            "answered_ms": p.answered.as_ref().ok(),
        })).collect::<Vec<_>>()});
        let next = |id: &str, so_far: &Value| {
            checking(&format!("that its {id} sense answers"), so_far);
        };
        if let Some((_, client)) = crate::live_client_for(daemon.bundle().root()) {
            let word = agent_word(daemon.bundle().root());
            probe_senses(&mut data, &word, next, |id| client.ask_sense(id, "probe"));
        } else {
            // Said even so: a look that finds the daemon and one that doesn't take as many steps.
            for s in data["senses"].as_array().into_iter().flatten() {
                next(&text(&s["sense"]), &data);
            }
        }
    }
    let here = ouro_core::turn::read_local_machine_id();
    use ouro_daemon::senses::peers;
    checking("its peers", &data);
    if let Some(peers) = peers::report(
        daemon,
        here.as_deref(),
        &peers::probe_card,
        &peers::kvm_here,
    ) {
        if !peers_line(&peers).ok {
            data["ok"] = json!(false);
        }
        data["peers"] = peers;
    }
    checking("its events, sync, memory and copies", &data);
    if let Some(events) = ouro_daemon::senses::events::doctor(daemon) {
        if events["ok"] == json!(false) {
            data["ok"] = json!(false);
        }
        data["events"] = events;
    }
    if let Some(sync) = crate::sync::report(daemon.bundle().root(), daemon.clock().now_ms()) {
        if !sync_line(&sync).ok {
            data["ok"] = json!(false);
        }
        data["sync"] = sync;
    }
    if let Some(opening) =
        crate::doctor_opening::report(daemon.bundle().root(), daemon.clock().now_ms())
    {
        if crate::doctor_opening::line(&opening).is_some_and(|line| !line.ok) {
            data["ok"] = json!(false);
        }
        data["opening"] = opening;
    }
    if let Some(memory) = crate::memory::read() {
        note_memory(&mut data, &memory);
        data["memory"] = memory;
    }
    let mut copies =
        ouro_daemon::heart::copies::report(daemon.bundle().root(), daemon.clock().now_ms());
    // Its last note outlives a daemon that died. One that is only slow is judged by its note's age.
    let here = copies.as_array_mut().into_iter().flatten();
    let gone = status.is_none() && silent.is_none();
    for c in here.filter(|c| c["here"] == true && gone) {
        c["alive"] = json!(false);
    }
    if let Some(status) = &status {
        check_here(&mut copies, status);
    }
    if copies["unread"].is_string()
        && let Some(status) = &status
    {
        copies["daemon_reads"] = status["senses"]["reads_copies"].clone();
    }
    if !real && agent_cfg.name == crate::tryout::NAME {
        // Nobody needs a second copy of a throwaway.
        copies = Value::Null;
    } else if !copies_line(&copies).ok {
        data["ok"] = json!(false);
    }
    if answering_line(&copies).is_some_and(|line| !line.ok) {
        data["ok"] = json!(false);
    }
    let bot_red = teams_bot_line(&copies).is_some_and(|line| !line.ok);
    if bot_red {
        data["ok"] = json!(false);
    }
    // What tells a red of this build's from one that was there before it or only takes long
    // ([`crate::passing_reds`]).
    if (status.is_some() || silent.is_some())
        && let Some(desc) = crate::read_descriptor(daemon.bundle().root())
    {
        data["started_ms"] = json!(desc.started_at_ms);
        // For one that left its lines alone before: whether it has settled since.
        // Read before the time up, or a wait could begin with this very run as the one before it.
        data["settled_run"] = json!(ouro_daemon::heart::progress::settled_run(
            daemon.bundle().root()
        ));
        // For a reader on another machine, whose clock can be off.
        data["up_ms"] = json!(daemon.clock().now_ms().saturating_sub(desc.started_at_ms));
        if (bot_red || !copies_line(&copies).ok)
            && let Some(place) = ouro_daemon::heart::copies::Place::of(daemon.bundle().root())
        {
            let mut own = place.own_note(desc.started_at_ms);
            if let Some(at) = own["at_ms"].as_u64() {
                own["age_ms"] = json!(daemon.clock().now_ms().saturating_sub(at));
            }
            data["own_note"] = own;
        }
    }
    data["copies"] = copies;
    let now = daemon.clock().now_ms();
    crate::copy_inventory::add(&mut data, daemon, now);
    let quiet = ouro_daemon::heart::copies::doctor_report(daemon.bundle().root(), now).1;
    data["silent_copies"] = json!(quiet);
    data["answers"] = json!(status.is_some());
    data["running"] = json!(status.is_some() || crate::runs(daemon.bundle().root()));
    if !data["copies"].is_null() && !copies_line_in(&data).ok {
        data["ok"] = json!(false);
    }
    // An agent on the stand-in model has no work to be missing anything for.
    if cfg!(target_os = "linux") && real && crate::doctor_tools::gets_files(&agent_cfg.senses) {
        use ouro_daemon::sense_bridge::Ffmpeg;
        let (tools, missing) = crate::doctor_tools::photo_report(
            status.as_ref(),
            Ffmpeg::missing_for_photos,
            Ffmpeg::photo_download,
        );
        if !tools.ok {
            data["ok"] = json!(false);
        }
        data["tools"] = tools.to_json();
        data["tools"]["missing"] = missing;
    }
    if cfg!(target_os = "macos") && real {
        checking("this machine's tools", &data);
        let missing = crate::doctor_tools::missing(daemon, home);
        let one_mac =
            crate::doctor_tools::one_mac(daemon, home, status.as_ref(), &data["copies"], probe);
        let tools = crate::doctor_tools::line(&missing);
        if !tools.ok || one_mac.iter().any(|t| !t.line.ok) {
            data["ok"] = json!(false);
        }
        data["tools"] = tools.to_json();
        data["tools"]["missing"] = crate::doctor_tools::to_json(&missing, &one_mac);
        for tool in one_mac {
            data[tool.line.area.as_str()] = tool.line.to_json();
        }
    }
    if cfg!(target_os = "macos") {
        let redactor = daemon.redactor();
        let app = Path::new(crate::doctor_bluebubbles::APP);
        checking("our fixes to BlueBubbles", &data);
        add_bluebubbles_fixes(home, app, |log| redactor.redact(log), &mut data);
    }
    let waiting = status.as_ref().map(|s| s["waiting_for_home"].clone());
    if let Some(waiting) = waiting.filter(|w| waiting_line(w).is_some()) {
        data["ok"] = json!(false);
        data["waiting"] = waiting;
    }
    checking("its Desk and tool servers", &data);
    if !agent_cfg.desk {
        data["desk"] = json!({"off": true});
    } else if let Some(desk) = daemon.desk() {
        let running = status.as_ref().map(|s| &s["mcp_servers"]["servers"]);
        data["desk"] = match desk {
            Ok(d) => json!({"version": d.version, "skills": d.skills.len(), "servers": running}),
            Err(why) => json!({"error": why, "servers": running}),
        };
        if desk_line(&data["desk"]).is_some_and(|line| !line.ok) {
            data["ok"] = json!(false);
        }
    }
    let named = ouro_daemon::hands::mcp_client::named_servers(daemon.bundle().root());
    let configured = daemon.mcp_tools().status_snapshot();
    if let Some(unlisted) = unlisted_servers(status.as_ref(), &configured, &named) {
        data["mcp"] = unlisted;
    } else if let Some(servers) = status.as_ref().map(|s| &s["mcp_servers"]["servers"]) {
        let asked = probe.then(|| {
            let (_, client) = crate::live_client_for(daemon.bundle().root())?;
            let list = || Some(crate::live_status(&client).ok()?["mcp_servers"]["servers"].clone());
            ask_sign_ins(list, || client.mcp_sign_ins().ok())
        });
        // Null when the daemon couldn't be asked.
        let (mut servers, sign_ins, changed) = match asked.flatten() {
            Some(asked) => asked,
            None => (servers.clone(), Value::Null, false),
        };
        let kept = daemon.bundle().root().join("state").join("mcp");
        let redactor = daemon.redactor();
        for server in servers.as_array_mut().into_iter().flatten() {
            let tail = server["stderr_file"]
                .as_str()
                .and_then(|file| stderr_tail(&kept, std::path::Path::new(file)))
                .map(|tail| redactor.redact(&tail));
            if let Some(tail) = tail {
                server["stderr_tail"] = json!(tail);
            }
        }
        data["mcp"] = json!({"servers": servers});
        if probe {
            data["mcp"]["sign_ins"] = sign_ins;
            data["mcp"]["changed"] = json!(changed);
        }
        if mcp_lines(&data["mcp"]).iter().any(|line| !line.ok) {
            data["ok"] = json!(false);
        }
    }
    checking("the build it runs", &data);
    data["build"] = crate::doctor_build::report(
        status.as_ref(),
        silent.as_deref(),
        probe.then_some(github),
        restarting.as_ref(),
    );
    // As `--agent` takes it; agent.json may call the agent something else.
    let root = daemon.bundle().root();
    let folder = root.file_stem().unwrap_or_default().to_string_lossy();
    if let Some(turns) = status.as_ref().and_then(|s| s["detached_turns"].as_array()) {
        let mut turns = turns.clone();
        for turn in &mut turns {
            turn["agent"] = json!(folder);
        }
        if turns.iter().any(|t| !detached_line(t).ok) {
            data["ok"] = json!(false);
        }
        data["detached_turns"] = json!(turns);
    }
    if let Some(waits) = status
        .as_ref()
        .and_then(|s| s["credential_waits"].as_array())
    {
        let mut waits = waits.clone();
        for wait in &mut waits {
            wait["agent"] = json!(folder);
        }
        if waits.iter().any(|w| !credential_wait_line(w).ok) {
            data["ok"] = json!(false);
        }
        data["credential_waits"] = json!(waits);
    }
    // After the models were asked, since this process then knows how each sign-in was taken too.
    checking("when its sign-ins end", &data);
    let checked = daemon.check_sign_ins_with_context(sign_ins);
    let here = daemon.credentials().sign_ins(daemon.clock().now_ms());
    let running = status.as_ref().map(|s| &s["sign_ins"]);
    if let Some(sign_ins) = copilot_sign_ins(checked.both.as_deref(), &here, running, &folder) {
        if copilot_lines(&sign_ins).iter().any(|line| !line.ok) {
            data["ok"] = json!(false);
        }
        data["copilot_sign_ins"] = sign_ins;
    }
    let now = daemon.clock().now_ms();
    add_sign_in_ends(&mut data, checked.ends, checked.undated, &folder, now);
    if data["build"]["ok"] == json!(false) {
        data["ok"] = json!(false);
    }
    if let Some(status) = &status {
        data["macos"] = json!({"full_disk_access": status["full_disk_access"], "version": status["engine"]["version"]});
        if status["full_disk_access"] == json!("lost") {
            data["macos"]["kvm"] = json!(this_kvm());
        }
        if macos_line(&data["macos"]).is_some_and(|line| !line.ok) {
            data["ok"] = json!(false);
        }
    }
    data
}

/// The bundle's own findings. This binary looks for the plugins of the release it is from, so while
/// the update job has installed it and has yet to restart the agent, one the running daemon has
/// isn't missing.
fn bundle_report(
    daemon: &Daemon,
    status: Option<&Value>,
    restarting: Option<&crate::auto_update::Restarting>,
) -> Value {
    let waits = |s: &&Value| {
        restarting.is_some_and(|r| {
            s["installed_engine"]["commit"] == r.commit && s["engine"]["commit"] != r.commit
        })
    };
    let has = status.filter(waits).and_then(|s| s["plugins"].as_array());
    let has = has.into_iter().flatten().filter_map(Value::as_str);
    daemon.doctor_beside(status, &has.collect::<Vec<_>>())
}

const DATABASE_LOCK_LOST: &str = "database_lock_lost";

/// The running daemon's pid, and whether it holds the lock that says the database is in use: byte
/// 128 of `-shm`, which SQLite holds as long as it has the database open (`UNIX_SHM_DMS` in
/// sqlite3.c). Asked before anything here opens the database. `None` when no daemon runs, this
/// process has the database open itself, or the system can't say.
pub(crate) fn database_lock(root: &std::path::Path) -> Option<(u32, bool)> {
    let shm = ouro_arc::bundle_db_path(root).with_extension("db-shm");
    let (daemon, _) = crate::live_client_for(root)?;
    let shm = ouro_arc::not_live_db(&shm).ok()?;
    Some((daemon.pid, ouro_daemon::holds_lock(shm, daemon.pid, 128)?))
}

/// The agent works on the vault's credential, so this turns nothing red.
const VAULT_INSTEAD: &str = "credential_from_vault_instead";

/// The running daemon says which it uses, whatever this shell can read. With none running, what was
/// read here says which one an agent would use. One that runs and doesn't answer leaves it unknown.
pub(crate) fn vault_instead_findings(daemon: &Daemon, live: Option<&Value>) -> Vec<Diagnostic> {
    let root = daemon.bundle().root();
    let found = match live {
        Some(live) => agents_vault_instead(live),
        None if matches!(
            crate::Reached::look(root, crate::SOON),
            crate::Reached::Gone
        ) =>
        {
            daemon.credentials().vault_instead()
        }
        None => Vec::new(),
    };
    found
        .iter()
        .map(|v| vault_instead_finding(root, v))
        .collect()
}

/// What the running agent uses from its vault because its machine's own couldn't be read.
pub(crate) fn agents_vault_instead(live: &Value) -> Vec<ouro_daemon::VaultInstead> {
    serde_json::from_value(live["vault_instead"].clone()).unwrap_or_default()
}

fn vault_instead_finding(root: &Path, v: &ouro_daemon::VaultInstead) -> Diagnostic {
    Diagnostic::new(
        if v.only_maybe {
            Severity::Info
        } else {
            Severity::Warning
        },
        VAULT_INSTEAD,
        format!(
            "the agent uses the `{}` credential from its vault, because this machine's own couldn't be read ({}); one kept here may be newer",
            v.provider, v.why
        ),
        RepairActor::HumanChoice,
        vault_instead_repair(root, v),
    )
}

/// How to settle which of the two credentials is used.
pub(crate) fn vault_instead_repair(root: &Path, v: &ouro_daemon::VaultInstead) -> String {
    let bundle = shell_word(&root.display().to_string());
    // A host like this may have nowhere to keep it, and would be told to run this again.
    let needs = if v.only_maybe {
        format!(" (it can be kept here only with {KEEPS_ONE})")
    } else {
        String::new()
    };
    format!(
        "to keep using the vault's, run `{TOOL_NAME} auth --provider {} --from-vault --replace --bundle {bundle}`{needs}; to use this machine's, make it readable (unlock its keyring), then run `{TOOL_NAME} restart --bundle {bundle}`",
        crate::named(&v.provider)
    )
}

/// What lets a Linux machine keep a credential.
pub(crate) const KEEPS_ONE: &str = "a working keyring or a readable `/etc/machine-id`";

/// A credential nothing stores is only a finding when a running daemon lacks it too: a daemon
/// handed one at `up` serves on it, and with none running there is nothing to say yet.
fn unheld(held: Option<&Value>, finding: &Diagnostic) -> bool {
    let Some(held) = held.and_then(Value::as_array) else {
        return false;
    };
    !held
        .iter()
        .filter_map(Value::as_str)
        .any(|p| finding.message.contains(&format!("`{p}`")))
}

/// Where the agent's Ouro vault unlock secret is kept, and whether that survives losing one
/// keychain or this whole machine. The local stores are the ones `ouro vault unlock` writes
/// (macOS Keychain service `ouro.vault`, or a file named for the vault under `~/.ouro-cli`); a
/// copy off this machine is a buddy escrow in the bundle's `vault/escrow/`. None at all means the
/// vault is locked, which the credential lines already say.
struct UnlockKept {
    /// The vault's `<email> at <server>`.
    vault: String,
    in_keychain: bool,
    /// When each file last changed.
    sealed: Option<std::time::SystemTime>,
    plain: Option<std::time::SystemTime>,
    escrow: Option<std::time::SystemTime>,
}

impl UnlockKept {
    fn find(
        vault: &ouro_mind::VaultCoordinates,
        home: Option<&std::path::Path>,
        bundle: &std::path::Path,
        keychain_has: &dyn Fn(&str) -> bool,
    ) -> Option<Self> {
        use sha2::{Digest, Sha256};
        let email = vault.email.as_deref()?.trim();
        let server = vault
            .server_url
            .as_deref()
            .unwrap_or("https://vault.ouro.bot")
            .trim()
            .trim_end_matches('/');
        let account = format!("{server}:{email}");
        let digest: String = Sha256::digest(account.as_bytes())
            .iter()
            .take(12)
            .map(|b| format!("{b:02x}"))
            .collect();
        let modified = |path: std::path::PathBuf| {
            std::fs::metadata(path)
                .ok()
                .filter(|m| m.is_file())
                .and_then(|m| m.modified().ok())
        };
        let file = |dir: &str, ext: &str| {
            home.and_then(|h| {
                modified(
                    h.join(".ouro-cli")
                        .join(dir)
                        .join(format!("{digest}.{ext}")),
                )
            })
        };
        let in_keychain = keychain_has(&account);
        let sealed = file("vault-unlock-sealed", "sealed");
        let plain = file("vault-unlock", "secret");
        let escrow = std::fs::read_dir(bundle.join("vault").join("escrow"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .filter_map(modified)
            .max();
        (in_keychain || sealed.is_some() || plain.is_some()).then(|| Self {
            vault: format!("{email} at {server}"),
            in_keychain,
            sealed,
            plain,
            escrow,
        })
    }

    /// Said even when nothing is wrong, so a reader sees whether a replaced keychain matters.
    fn places(&self) -> String {
        let mut at = Vec::new();
        if self.in_keychain {
            at.push("the login keychain");
        }
        if self.sealed.is_some() {
            at.push("a file encrypted to this machine");
        }
        if self.plain.is_some() {
            at.push("a plaintext file");
        }
        if self.escrow.is_some() {
            at.push("a buddy's copy");
        }
        let only = self.in_keychain && self.sealed.or(self.plain).is_none();
        let warn = if only {
            ". No second copy on this machine, so a replaced keychain locks the vault"
        } else {
            ""
        };
        format!("{}{warn}", at.join(", "))
    }

    fn custody(&self, agent: &str, bundle: &std::path::Path) -> Option<Diagnostic> {
        let in_keychain = self.in_keychain;
        let local_file = self.sealed.max(self.plain);
        let in_file = local_file.is_some();
        let word = agent_word(bundle);
        let escrow = format!(
            "`ouro vault escrow --agent {word}` seals it to a buddy agent's key, off this machine"
        );
        if let Some(sealed) = self.escrow {
            // A copy sealed before the local unlock last changed may be a secret the vault no longer takes.
            // The keychain's has no date, and the file beside it is only a copy v2 made.
            if in_keychain || local_file.is_none_or(|local| sealed >= local) {
                return None;
            }
            return Some(Diagnostic::new(
                Severity::Error,
                "custody_vault_unlock_escrow_stale",
                format!(
                    "{}'s buddy copy of the Ouro vault unlock was sealed before the unlock on this machine last changed, so it may not open the vault",
                    agent[..1].to_uppercase() + &agent[1..]
                ),
                RepairActor::AgentRunnable,
                escrow,
            ));
        }
        let whose = format!(
            "{}'s Ouro vault unlock ({})",
            agent[..1].to_uppercase() + &agent[1..],
            self.vault
        );
        Some(if in_file {
            Diagnostic::new(
                Severity::Error,
                "custody_vault_unlock_not_escrowed",
                format!(
                    "{whose} has no copy off this machine: if this machine is lost, so is the vault"
                ),
                RepairActor::AgentRunnable,
                escrow,
            )
        } else {
            Diagnostic::new(
                Severity::Error,
                "custody_vault_unlock_single_keychain",
                format!(
                    "{whose} has one copy, in this machine's login keychain: if macOS sets that keychain aside, the agent is cut off from its vault"
                ),
                RepairActor::AgentRunnable,
                format!(
                    "`ouro-v2 doctor --probe` opens the vault, which makes a copy that survives a keychain swap; then {escrow}"
                ),
            )
        })
    }
}

/// The listed sign-ins that need nothing done, those a shared list names for another Mac included.
fn sign_ins_line(stand: &Value) -> Option<Line> {
    let said: Vec<_> = [
        ("kept", "copies in the agent's vault"),
        ("signed_out", "signed out here"),
        (
            "never_found",
            "never found on this Mac, so another Mac's or a wrong name",
        ),
    ]
    .into_iter()
    .filter_map(|(key, what)| {
        let names: Vec<_> = stand[key]
            .as_array()?
            .iter()
            .filter_map(Value::as_str)
            .collect();
        (!names.is_empty()).then(|| format!("{what}: {}", names.join(", ")))
    })
    .collect();
    (!said.is_empty())
        .then(|| Line::green("custody", format!("tools' sign-ins: {}", said.join("; "))))
}

fn keychain_has_vault_unlock(account: &str) -> bool {
    cfg!(target_os = "macos")
        && std::process::Command::new("/usr/bin/security")
            .args(["find-generic-password", "-s", "ouro.vault", "-a", account])
            .output_once_ended()
            .is_ok_and(|out| out.status.success())
}

const LOGIN_REPLACED: &str = "custody_login_keychain_replaced";
pub(super) const LOGIN_AT_BOOT: &str = "login_keychain_at_restart";

fn login_line(retained: bool) -> Line {
    let says = if retained {
        "the login at the last restart opened and kept the original login keychain"
    } else {
        "macOS auto-login: the login keychain's status at the last restart is unknown"
    };
    Line {
        unread: !retained,
        problem: Some(LOGIN_AT_BOOT.into()),
        ..Line::green("custody", says)
    }
}

/// [`probe_senses`] for one sense alone.
pub(crate) fn probe_sense(data: &mut Value, bundle_root: &std::path::Path, sense: &str) {
    if let Some((_, client)) = crate::live_client_for(bundle_root) {
        let ask = |id: &str| match id == sense {
            true => client.ask_sense(id, "probe"),
            false => Err("not asked for".into()),
        };
        probe_senses(data, &agent_word(bundle_root), |_, _| (), ask);
    }
}

/// Asks each green sense for its live round trip (`sense.probe`; a Teams bot credential
/// refresh, for one) and adds the answer to its line; one that fails turns it red. A sense with
/// no round trip keeps its line as it was. `word` is the name `ouro --agent` takes for this agent,
/// which a sense doesn't know: its fix has `--agent <agent>` where the name goes. `next`
/// hears each sense before its turn, with the report so far: asking it may be the last thing that
/// runs. It hears those not asked too, so that two runs that got as far heard as many.
fn probe_senses(
    data: &mut Value,
    word: &str,
    next: impl Fn(&str, &Value),
    probe: impl Fn(&str) -> Result<Value, String>,
) {
    let count = data["senses"].as_array().map_or(0, Vec::len);
    // A line shows one problem. Another it was red for before has not cleared until it is green.
    for i in 0..count {
        if data["senses"][i]["ok"] == false {
            data["senses"][i]["unread"] = json!(true);
        }
    }
    // One whose replies go missing or come slowly is asked too: what it answers may be why.
    let asked = |s: &Value| {
        s["ok"] == true
            || matches!(
                s["code"].as_str(),
                Some(
                    "sense_sends_unconfirmed"
                        | "sense_message_unanswered"
                        | "sense_answers_slow"
                        | "sense_model_rejected"
                )
            )
    };
    for i in 0..count {
        let s = &data["senses"][i];
        let id = text(&s["sense"]);
        next(&id, data);
        if !s["runs_on"].is_null() || !asked(s) {
            continue;
        }
        // A daemon too old to know `sense.probe`, or one that stopped, can't be asked.
        let Ok(answer) = probe(&id) else {
            continue;
        };
        let s = &mut data["senses"][i];
        if let Some(says) = answer["says"].as_str() {
            s["tried"] = json!(true);
            if s["ok"] == false {
                continue;
            }
            s["says"] = json!(format!("{}; {says}", text(&s["says"])));
        } else if answer["has_none"] == json!(true) {
            s["has_no_test"] = json!(true);
        } else if answer["ok"] == json!(false) {
            // A sense that knows the repair ends its error with `Fix: ` and what to do.
            let error = text(&answer["error"]);
            let (error, fix) = error.split_once(" Fix: ").unwrap_or((
                &error,
                "run `ouro-v2 doctor --fix`, which asks the sense to repair its own wiring; if it stays red, check the credential file its launchd job names and its service's status",
            ));
            s["says"] = json!(format!("its live round trip failed: {error}"));
            s["fix"] = json!(fix.replace("--agent <agent>", &format!("--agent {word}")));
            if s["ok"] == true || s["code"] == SENSE_ANSWERS_SLOW {
                s["code"] = json!("sense_probe_failed");
            }
            s["actor"] = json!("agent-runnable");
            s["ok"] = json!(false);
            s["unread"] = json!(true);
            s["incoming"] = Value::Null;
            data["ok"] = json!(false);
        }
    }
}

/// One printed line: an area (a sense, `lanes`, `work`, `imessage`, `bundle` or `build`), green or red,
/// what it says, and for red, the fix and who makes it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Line {
    pub area: String,
    pub ok: bool,
    pub says: String,
    pub fix: Option<String>,
    pub actor: Option<String>,
    /// Which problem a red line is, when its words change while the problem doesn't.
    pub problem: Option<String>,
    /// Part of this area couldn't be read or proven, so a problem missing from it may still be
    /// there. Such a line that is `ok` prints as `unproven`, not `green`.
    /// With a `problem` too, a line that is `ok` says that only for the problem.
    pub unread: bool,
    /// Problems that may still be there though no line is red for them: what they are about hasn't
    /// been tried yet.
    pub untried: Vec<String>,
    /// Traffic alone can't prove delivery. Unlike an unread check, it doesn't keep a
    /// previous fault open after the sense has recovered.
    pub incoming_unproven: bool,
    /// When a sign-in that a red line is about ends. The agent is told each such date once.
    pub ends_ms: Option<u64>,
    pub owner: Option<crate::doctor_fleet::Owner>,
    /// This report actually completed the live lane probe.
    pub probed: bool,
    /// Of the line of a doctor that ran out of time: how many checks it had started.
    pub got_to: u64,
    /// On a report's first line: how long its daemon has run.
    pub up: Option<ouro_daemon::senses::peers::Uptime>,
    /// Each red is about messages of its own, so perhaps about another person than the last one.
    pub about_messages: bool,
    /// A daemon that has just started can be red here with nothing wrong, until it has settled
    /// ([`crate::passing_reds::settles`]). Whoever reads it judges by [`Self::up`] how long to allow.
    /// Only [`crate::doctor_tell`] makes such a line `ok`, when it leaves it alone for now.
    pub settles: bool,
}

/// Whether the finding `code`, which says `says`, is about messages left without a reply or sends
/// that failed.
fn about_messages(code: &Value, says: &str) -> bool {
    [
        SENSE_MESSAGE_UNANSWERED,
        SENSE_MODEL_REJECTED,
        SENSE_SENDS_UNCONFIRMED,
        imessage_health::codes::IMESSAGE_SEND_FAILING,
        imessage_health::codes::OUTBOUND_SEND_UNRESOLVED,
        imessage_health::codes::TURN_STUCK,
    ]
    .iter()
    .any(|about| code == about)
        // A refused sign-in can be said beside another error.
        || says.contains("go unanswered")
        // Mail, Teams and A2A name their failed sends only in words.
        || (says.contains(" sends ") && says.contains(" failed in a row"))
}

impl Line {
    pub(crate) fn unproven(&self) -> bool {
        self.ok && (self.unread || self.incoming_unproven || self.settles)
    }

    pub(crate) fn plugin_fault(&self) -> bool {
        ouro_daemon::senses::peers::plugin_fault(&self.area, self.problem.as_deref())
    }

    pub(crate) fn green(area: &str, says: impl Into<String>) -> Self {
        Self {
            area: area.into(),
            ok: true,
            says: says.into(),
            ..Self::default()
        }
    }

    fn red(area: &str, d: &Value) -> Self {
        Self {
            area: area.into(),
            ok: false,
            says: text(&d["message"]),
            fix: d["repair"]
                .as_str()
                .filter(|r| !r.is_empty())
                .map(str::to_string),
            actor: d["actor"].as_str().map(str::to_string),
            about_messages: about_messages(&d["code"], &text(&d["message"])),
            ..Self::default()
        }
    }

    /// What tells it from another red line.
    pub(crate) fn as_red(&self) -> ouro_daemon::senses::doctor_owners::Red<'_> {
        ouro_daemon::senses::doctor_owners::Red {
            area: &self.area,
            problem: self.problem.as_deref(),
            says: &self.says,
        }
    }

    pub(crate) fn owner_note(&self) -> String {
        self.owner
            .as_ref()
            .map_or_else(String::new, crate::doctor_fleet::Owner::note)
    }

    pub fn to_json(&self) -> Value {
        let mut line = json!({"area": self.area, "ok": self.ok, "says": self.says, "fix": self.fix, "actor": self.actor, "problem": self.problem, "unread": self.unread, "unproven": self.unproven()});
        if let Some(owner) = &self.owner {
            line["owner"] = json!(owner);
        }
        if let Some(ends) = self.ends_ms {
            line["ends_ms"] = json!(ends);
        }
        if self.settles {
            line["settles"] = json!(true);
        }
        line
    }
}

/// What begins the problem of a failed turn, before when it started.
pub(crate) const TURN_FAILED_AT: &str = "turn failed at ";

/// How long a stopped turn may take to end before its line is red.
const SLOW_STOP_MS: u64 = 60_000;

// 10 min: harness-small-fixes lane 2026-12-23, well past the 2 min a vault took to open after a
// restart that day, so a restart alone wakes nobody; guess.
const LONG_CREDENTIAL_WAIT_MS: u64 = 10 * 60_000;

/// The turns waiting for a credential the daemon can't read yet, or that its provider refuses. Red
/// once the wait is longer than a restart explains.
fn credential_wait_line(wait: &Value) -> Line {
    let waited = wait["waiting_ms"].as_u64().unwrap_or(0);
    let turns = match wait["turns"].as_u64().unwrap_or(0) {
        1 => "1 turn has".to_string(),
        n => format!("{n} turns have"),
    };
    let ok = waited < LONG_CREDENTIAL_WAIT_MS;
    let provider = text(&wait["provider"]);
    let refused = wait["refused"] == true;
    let (wrong, then) = if refused {
        (
            "the provider refuses",
            "goes on by itself once a new one is stored",
        )
    } else {
        ("the daemon can't read yet", "runs by itself once it can")
    };
    Line {
        area: "turns".into(),
        ok,
        says: format!(
            "{turns} waited up to {} for the `{provider}` credential, which {wrong} ({}); each {then}",
            imessage_health::age_text(waited),
            text(&wait["why"])
        ),
        fix: (!ok).then(|| {
            let agent = shell_word(&text(&wait["agent"]));
            if refused {
                return format!("sign in again: {}", ouro_daemon::providers::sign_in(&agent, &provider));
            }
            format!(
                "fix what it says (often `ouro vault unlock --agent {agent}`); `ouro vault status --agent {agent}` says whether the vault is open"
            )
        }),
        actor: (!ok).then(|| "agent-runnable".into()),
        problem: Some(format!("credential_wait {provider}")),
        ..Line::default()
    }
}

/// The agent's two Copilot sign-ins, or `None` when it holds fewer: what doctor's own check made of
/// each (`checked`, and `here` as the credential manager kept it) and what turns did in the
/// `running` daemon.
fn copilot_sign_ins(
    checked: Option<&[Value]>,
    here: &[Value],
    running: Option<&Value>,
    agent: &str,
) -> Option<Value> {
    let running = running
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let of = |from: &[Value], name: &str| {
        let found = from.iter().find(|s| s["credential"] == name);
        found.cloned().unwrap_or_default()
    };
    let names = ["github-copilot", SECOND_COPILOT];
    // An ssh login can't read them, but the daemon may have used both.
    if checked.is_none() && names.iter().any(|name| of(running, name).is_null()) {
        return None;
    }
    let both = names.map(|name| {
        let (now, turns) = (of(here, name), of(running, name));
        // A listing that works doesn't prove that a model answers, so it ends no model's refusal.
        let listed = !now["listed_ms_ago"].is_null() && turns["refused"]["of_listings"] == true;
        let over = listed || !now["answered_ms_ago"].is_null();
        let earlier = if over {
            Value::Null
        } else {
            turns["refused"].clone()
        };
        let refused = [earlier, now["refused"].clone()];
        let check = of(checked.unwrap_or_default(), name);
        json!({
            "credential": name,
            "agent": agent,
            "kind": check["kind"],
            "same_token": check["same_token"],
            "unchecked": check["unchecked"],
            "listed": !now["listed_ms_ago"].is_null(),
            "answered_ms_ago": turns["answered_ms_ago"],
            "refused": refused.into_iter().find(|r| !r.is_null()),
        })
    });
    Some(json!(both))
}

/// One line per Copilot sign-in of an agent that holds two: red while GitHub refuses it, even when
/// the other answers every turn, since the agent is then back to one.
fn copilot_lines(sign_ins: &Value) -> Vec<Line> {
    let empty = Vec::new();
    let both = sign_ins.as_array().unwrap_or(&empty);
    let refused = |s: &Value| s["refused"].is_object();
    let used = both.iter().find(|s| !refused(s));
    let answered = |s: &Value| {
        let ago = s["answered_ms_ago"].as_u64().map(imessage_health::age_text);
        ago.map_or_else(
            || "no model has answered with it since the daemon started".to_string(),
            |ago| format!("a model last answered with it {ago} ago"),
        )
    };
    let only_listed = |s: &Value| s["listed"] == true && s["refused"]["of_listings"] == false;
    let line = |s: &Value| {
        let name = text(&s["credential"]);
        let ok = !refused(s);
        let is_used = used.is_some_and(|used| used["credential"] == s["credential"]);
        let says = if !ok {
            let since = imessage_health::age_text(s["refused"]["for_ms"].as_u64().unwrap_or(0));
            let then = match used {
                Some(other) => format!("turns try `{}` meanwhile", text(&other["credential"])),
                None => "the other is refused too, so turns wait".into(),
            };
            let why = text(&s["refused"]["why"]);
            if only_listed(s) {
                let last =
                    imessage_health::age_text(s["refused"]["last_ms_ago"].as_u64().unwrap_or(0));
                format!(
                    "a model refused the `{name}` sign-in {last} ago ({why}), and only a listing of models has worked since, which doesn't prove that they answer; {then}"
                )
            } else {
                format!(
                    "GitHub refuses the `{name}` sign-in, first seen {since} ago ({why}); {then}"
                )
            }
        } else if is_used {
            let used = match s["answered_ms_ago"].is_null() {
                true => "is the one turns try",
                false => "is in use",
            };
            format!("`{name}` {used}; {}", answered(s))
        } else if s["listed"] == true {
            format!(
                "`{name}` is the spare: GitHub just listed its models for it, which doesn't prove that they answer; {}",
                answered(s)
            )
        } else if !s["answered_ms_ago"].is_null() {
            format!("`{name}` is the spare; {}", answered(s))
        } else {
            let why = s["unchecked"].as_str().map(|why| format!(" ({why})"));
            format!(
                "`{name}` is the spare, not checked yet{}",
                why.unwrap_or_default()
            )
        };
        Line {
            area: "copilot".into(),
            ok,
            says,
            fix: (!ok).then(|| {
                let agent = shell_word(&text(&s["agent"]));
                let again = ouro_daemon::providers::sign_in(&agent, &name);
                // Turns ask the first again by themselves, and the spare only when they need it.
                if only_listed(s) && name == SECOND_COPILOT {
                    return format!(
                        "`ouro-v2 models --agent {agent} --test --second` asks its models with it, and clears this when they answer. If they don't, sign in again: {again}"
                    );
                }
                format!("sign in again: {again}")
            }),
            actor: (!ok).then(|| "agent-runnable".into()),
            problem: Some(format!("sign_in_refused {name}")),
            unread: ok && s["listed"] != true && s["answered_ms_ago"].is_null(),
            ..Line::default()
        }
    };
    let mut lines: Vec<Line> = both.iter().map(line).collect();
    if let Some(second) = both.iter().find(|s| s["same_token"] == true) {
        let agent = shell_word(&text(&second["agent"]));
        lines.push(Line {
            area: "copilot".into(),
            says:
                "there is really only one sign-in: both are the same token, so they stop together"
                    .into(),
            fix: Some(format!(
                "store a token from another app or account as the second: {}",
                ouro_daemon::providers::sign_in(&agent, SECOND_COPILOT)
            )),
            actor: Some("agent-runnable".into()),
            problem: Some("sign_ins_same_token".into()),
            ..Line::default()
        });
    } else if let [first, second] = &both[..]
        && let Some((one, other)) = first["kind"].as_str().zip(second["kind"].as_str())
    {
        let says = if one == other {
            format!(
                "both sign-ins are the same kind ({one}), and whether they share an app or an account can't be told from here, so one cancelled approval may end both"
            )
        } else {
            format!(
                "the sign-ins are of different kinds ({one}, {other}), so not from the same app; whether they share an account can't be told from here"
            )
        };
        lines.push(Line::green("copilot", says));
    }
    lines
}

/// Adds to `data` when each sign-in ends, and which have no known end: those of the models, and
/// those of the tool servers `data` says were asked.
pub(crate) fn add_sign_in_ends(
    data: &mut Value,
    mut ends: Vec<Value>,
    mut undated: Vec<Value>,
    folder: &str,
    now_ms: u64,
) {
    let servers = server_sign_ins(&data["mcp"]["sign_ins"], now_ms);
    ends.extend(servers.0);
    undated.extend(servers.1);
    for end in &mut ends {
        let left = |at: u64| at.saturating_sub(now_ms);
        end["left_ms"] = json!(end["ends_ms"].as_u64().map(left));
        end["agent"] = json!(folder);
    }
    if ends.iter().any(|end| !sign_in_end_line(end).ok) {
        data["ok"] = json!(false);
    }
    data["sign_in_ends"] = json!(ends);
    data["sign_ins_undated"] = json!(undated);
}

/// What the tool servers say of when their sign-ins end, as [`sign_in_end_line`] and
/// [`undated_line`] read it. One that is signed out or couldn't be asked is among the first, so
/// that a date it gave before isn't taken for replaced.
fn server_sign_ins(sign_ins: &Value, now_ms: u64) -> (Vec<Value>, Vec<Value>) {
    let (mut ends, mut undated) = (Vec::new(), Vec::new());
    for (name, said) in sign_ins.as_object().into_iter().flatten() {
        let dated = |ends_ms: Option<u64>, unknown: Option<String>| json!({"credential": name, "server": true, "ends_ms": ends_ms, "unknown": unknown});
        let without = |none: bool, why: &str| json!({"credential": name, "none": none, "why": why});
        if let Some(why) = said["error"].as_str() {
            let why = why.lines().next().unwrap_or_default();
            ends.push(dated(None, Some(why.into())));
        } else if said["authenticated"] == false {
            ends.push(dated(None, Some("it is signed out".into())));
        } else if said["authenticated"] == true {
            match said.get("ends_at") {
                None => undated.push(without(false, "its tool server doesn't say")),
                Some(Value::Null) => undated.push(without(true, "its tool server says so")),
                Some(at) => {
                    let end = at
                        .as_str()
                        .and_then(|at| ouro_arc::parse_iso8601_utc_ms(at).ok())
                        .filter(|end| *end > now_ms);
                    let unread = end.is_none().then(|| format!("its tool server said {at}"));
                    ends.push(dated(end, unread));
                }
            }
        }
    }
    (ends, undated)
}

/// When a sign-in ends: a personal access token, or one a tool server gave a date for. Red in the
/// last days, while it still works.
fn sign_in_end_line(end: &Value) -> Line {
    let name = text(&end["credential"]);
    let of_server = end["server"] == true;
    let what = if of_server { "sign-in" } else { "token" };
    let left = end["left_ms"].as_u64();
    let ok = left.is_none_or(|left| left > SIGN_IN_ENDS_SOON_MS);
    let date = end["ends_ms"]
        .as_i64()
        .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok());
    let says = match date.zip(left) {
        Some((date, left)) => format!(
            "the `{name}` {what} ends on {} UTC, in {}",
            date.strftime("%Y-%m-%d %H:%M"),
            imessage_health::age_text(left)
        ),
        None => format!(
            "can't tell when the `{name}` {what} ends: {}",
            text(&end["unknown"])
        ),
    };
    Line {
        area: if of_server { "mcp" } else { "copilot" }.into(),
        ok,
        says,
        fix: (!ok).then(|| {
            if of_server {
                return format!(
                    "it works until then, so sign `{name}` in again now, with its own sign-in tools, or with a newer token in your vault and then `ouro-v2 restart`, since it reads your vault only when it starts. `ouro-v2 doctor --probe` then shows the later date. If that takes a person's approval, ask yours for it once. If you also run on other machines, do the same there: each keeps the old sign-in until then"
                );
            }
            let agent = shell_word(&text(&end["agent"]));
            format!(
                "it works until then, so replace it now: {}. Only a person can approve a sign-in or make a new token on GitHub, so ask yours for that once. Once it is in your vault, your other machines take it from there. If the new one is a personal access token, choose its expiry yourself",
                ouro_daemon::providers::sign_in(&agent, &name)
            )
        }),
        actor: (!ok).then(|| "agent-runnable".into()),
        problem: Some(format!("{SIGN_IN_ENDS}{name}")),
        unread: left.is_none(),
        ends_ms: end["ends_ms"].as_u64().filter(|_| !ok),
        ..Line::default()
    }
}

/// The credentials whose end can't be read, in one line: those that have none, and those for which
/// it isn't known. `None` when there are none of either.
fn undated_line(undated: &Value) -> Option<Line> {
    let empty = Vec::new();
    let all = undated.as_array().unwrap_or(&empty);
    let (none, unknown): (Vec<&Value>, Vec<&Value>) =
        all.iter().partition(|one| one["none"] == true);
    let list = |ones: &[&Value]| {
        let said = |one: &&Value| format!("`{}` ({})", text(&one["credential"]), text(&one["why"]));
        ones.iter().map(said).collect::<Vec<_>>().join(", ")
    };
    let mut says = Vec::new();
    if !unknown.is_empty() {
        says.push(format!("not known when these end: {}", list(&unknown)));
    }
    if !none.is_empty() {
        says.push(format!("no end date: {}", list(&none)));
    }
    (!says.is_empty()).then(|| Line {
        area: "sign-ins".into(),
        ok: true,
        says: says.join("; "),
        problem: Some("sign_ins_undated".into()),
        unread: !unknown.is_empty(),
        ..Line::default()
    })
}

/// One line per turn whose client has gone: how long it has run and when it last made progress.
/// Red only when it was stopped and won't end, since one that stands still is stopped by itself.
fn detached_line(turn: &Value) -> Line {
    let ms = |key: &str| turn[key].as_u64().unwrap_or(0);
    let age = |key: &str| imessage_health::age_text(ms(key));
    let agent = shell_word(&text(&turn["agent"]));
    let session = text(&turn["session"]);
    let tool = turn["last_tool"]
        .as_str()
        .map_or_else(String::new, |t| format!(", last calling `{t}`"));
    // An older daemon tells no `state`.
    let waits = match turn["state"].as_str() {
        Some(state) => state != "running",
        None => ms("model_steps") == 0,
    };
    let waited = if turn["waiting_ms"].is_null() {
        "running_ms"
    } else {
        "waiting_ms"
    };
    let runs = if turn["state"] == "queued" {
        format!(
            "a turn has been queued {} behind the one running in `{}`, with nobody waiting for its reply",
            age(waited),
            text(&turn["waits_for_session"])
        )
    } else if waits {
        format!(
            "a turn for `{session}` has waited {} to start, with nobody waiting for its reply",
            age(waited)
        )
    } else {
        let progress = match turn["since_progress_ms"].as_u64() {
            Some(ms) => format!("last progress {} ago", imessage_health::age_text(ms)),
            None => "no model step yet".into(),
        };
        format!(
            "`{session}` has run {} with nobody waiting for its reply; {progress}{tool}",
            age("running_ms")
        )
    };
    let stuck = !waits && ms("stopping_ms") >= SLOW_STOP_MS;
    let (says, fix) = if stuck {
        (
            format!(
                "{runs}; it was told to stop {} ago and has not",
                age("stopping_ms")
            ),
            Some(format!(
                "run `ouro-v2 restart --agent {agent}`: its current step does not answer a stop"
            )),
        )
    } else {
        (
            format!(
                "{runs}. Stop it with `ouro-v2 cancel --agent {agent} --session {}`",
                shell_word(&session)
            ),
            None,
        )
    };
    Line {
        area: "turns".into(),
        ok: !stuck,
        says,
        actor: fix.is_some().then(|| "agent-runnable".into()),
        fix,
        ..Line::default()
    }
}

/// The `peers` line's problem when a peer is dark or the link to it is broken, however many and
/// whichever they are: the peer watch wakes the agent for each.
pub(crate) const PEER_DARK: &str = "peer_dark";

/// The `peers` line: the A2A peers this agent watches on other machines. Red when one is dark or
/// the link to it is broken, or when none is known to be on another machine, since then nobody elsewhere may notice this
/// one go dark. A peer's card says which machine it is on; its URL can be a local proxy.
fn peers_line(peers: &Value) -> Line {
    let empty = Vec::new();
    let list = peers["peers"].as_array().unwrap_or(&empty);
    let local_url = |p: &Value| {
        let host = p["host"].as_str();
        matches!(host, Some("127.0.0.1" | "localhost" | "[::1]"))
    };
    // A card with no machine id (an older build) leaves only the URL, and only a URL that names
    // another host says anything.
    let elsewhere = |p: &Value| {
        let by_url = (p["error"].is_null() && !local_url(p)).then_some(true);
        p["elsewhere"].as_bool().or(by_url)
    };
    let named = |p: &Value| match local_url(p) {
        true => text(&p["name"]),
        false => format!("{} on {}", text(&p["name"]), text(&p["host"])),
    };
    let watched = |p: &Value| {
        let read = p["doctor_read_ago_ms"].as_u64();
        let read = read.map(|ms| format!("its doctor read {} ago", ouro_mind::now::ago(ms)));
        let failed = p["doctor_error"].as_str();
        let failed = failed.map(|why| format!("its doctor not read: {why}"));
        let notes: Vec<String> = read.into_iter().chain(failed).collect();
        match notes.is_empty() {
            true => named(p),
            false => format!("{} ({})", named(p), notes.join("; ")),
        }
    };
    let join = |l: Vec<String>| l.join(", ");
    let red = |says: String, fix: String| Line {
        area: "peers".into(),
        ok: false,
        says,
        fix: Some(fix),
        actor: Some("agent-runnable".into()),
        ..Line::default()
    };
    let told =
        |key: &str| -> Vec<&Value> { list.iter().filter(|p| p[key] == json!(true)).collect() };
    let (dark, cut_off) = (told("dark"), told("link_broken"));
    if let Some(first) = dark.first().or(cut_off.first()) {
        let names = |l: &[&Value]| join(l.iter().map(|p| named(p)).collect());
        let mut says = Vec::new();
        if !dark.is_empty() {
            says.push(format!(
                "dark: {}; its agent card hasn't answered here for 3 minutes or more",
                names(&dark)
            ));
        }
        if !cut_off.is_empty() {
            says.push(format!(
                "link broken: {}; its daemon runs, but its agent card gives no good answer here",
                names(&cut_off)
            ));
        }
        let mut line = red(says.join("; "), text(&first["fix"]));
        line.problem = Some(PEER_DARK.into());
        return line;
    }
    if list.is_empty() {
        let says = match peers["relay_only"].as_u64().unwrap_or(0) {
            0 => "no A2A peers yet, so none to watch".into(),
            n => format!(
                "none watched: {n} reached only through the relay, which doesn't say if they are up"
            ),
        };
        return Line::green("peers", says);
    }
    let (silent, answered): (Vec<&Value>, Vec<&Value>) =
        list.iter().partition(|p| p["error"].is_string());
    let mut unsure: Vec<String> = silent
        .iter()
        .map(|p| format!("{} didn't answer ({})", named(p), text(&p["error"])))
        .collect();
    if answered.iter().any(|p| elsewhere(p) == Some(true)) {
        let watching = join(answered.iter().map(|p| watched(p)).collect());
        unsure.insert(0, format!("watching {watching}"));
        return Line::green("peers", unsure.join("; "));
    }
    let unplaced = answered.iter().filter(|p| elsewhere(p).is_none());
    unsure
        .extend(unplaced.map(|p| format!("{} answered without a machine id to compare", named(p))));
    if !unsure.is_empty() {
        return red(
            format!("can't tell if any A2A peer is on another machine: {}", unsure.join("; ")),
            "for a peer that didn't answer, check it is up and its `url` in `state/senses/a2a/peers.json` reaches it; for one without a machine id, run `ouro-v2 update` on its machine and check `~/.ouro-cli/machine.json` exists on both".into(),
        );
    }
    red(
        "no A2A peer on another machine, so no agent on another machine notices if this one goes dark".into(),
        "add an agent on another machine from its card with `ouro a2a onboard`, and have it add this agent too".into(),
    )
}

/// The `sync` line, for an agent whose bundle is pushed to a git remote.
fn sync_line(sync: &Value) -> Line {
    let (ok, says, fix) = crate::sync::says(sync);
    Line {
        area: "sync".into(),
        ok,
        says,
        actor: fix.is_some().then(|| "agent-runnable".into()),
        fix,
        ..Line::default()
    }
}

/// The area of [`answering_line`].
pub(crate) const ANSWERING: &str = "answering";
/// How to give every copy the key the others' notes are written with.
pub(crate) const COPIES_KEY_FIX: &str = "the copies key is missing here or differs between machines. On each machine, unlock the vault with `ouro vault unlock --agent <name>`: the copy takes the vault's key by itself within 15 minutes, or at its next start. For an agent without a vault, copy `state/copies.key` in the bundle from one machine to the others";

/// How to have the others' notes come in.
pub(crate) const NOTES_FETCH_FIX: &str = "check that `git fetch` in the bundle works from this machine and that its remote's URL is not a relative path";

/// The `waiting` line: due work that belongs to another machine, left undone because this copy
/// can't hear whether that machine is up. `None` when none waits.
fn waiting_line(waiting: &Value) -> Option<Line> {
    use ouro_daemon::heart::copies::{COPY_UNREADABLE, NOTES_OUT_OF_REACH};
    let waiting = waiting.as_array()?;
    let why = text(&waiting.first()?["why"]);
    let work: Vec<String> = waiting
        .iter()
        .map(|w| {
            format!(
                "{} `{}` of {}",
                text(&w["what"]),
                text(&w["title"]),
                text(&w["home"])
            )
        })
        .collect();
    let unread = why == COPY_UNREADABLE;
    let (cause, fix, problem) = if unread {
        (
            "read the notes of the agent's other copies",
            COPIES_KEY_FIX,
            COPY_UNREADABLE,
        )
    } else {
        (
            "reach the bundle's git remote for the notes of the agent's other copies",
            NOTES_FETCH_FIX,
            NOTES_OUT_OF_REACH,
        )
    };
    Some(Line {
        area: "waiting".into(),
        says: format!(
            "{} waiting: this copy can't {cause}, so it can't tell whether the machine the work belongs to is doing it. It runs here once this copy can, if that machine is quiet",
            and_list(&work)
        ),
        fix: Some(fix.into()),
        actor: Some("agent-runnable".into()),
        problem: Some(problem.into()),
        ..Line::default()
    })
}

/// The `copies` line of a report that couldn't read the notes. It proves nothing of the copies, so
/// it is red only when the running daemon hasn't read them lately either. That is the daemon's own
/// word, so it holds without git here, where the `PATH` may be another than the daemon's.
fn copies_unread(why: &str, no_git: bool, daemon_reads: &Value) -> Line {
    let ok = *daemon_reads != false;
    let fix = match (no_git, ok) {
        (true, true) => {
            "run doctor again in a shell whose PATH has the folder git is in; if this machine has no git, install it"
        }
        (true, false) => {
            "run doctor again in a shell whose PATH has the folder git is in: it then says what keeps the daemon from the notes. If this machine has no git, install it, then run `ouro-v2 restart`"
        }
        (false, _) => {
            "run `git for-each-ref` in the bundle's `state/copies.git`. If git itself fails, mend it (on a Mac, `xcode-select --install`). If a ref there is named above as no note, delete it on the bundle's git remote with `git push <remote> --delete <ref>`. If the folder is damaged, move it away and run `ouro-v2 restart`: the daemon fetches the notes again"
        }
    };
    let says = format!(
        "the notes the agent's copies leave each other can't be read from here ({why}), so whether the copies are alive isn't known{}",
        match daemon_reads.as_bool() {
            Some(true) => ". The daemon can read them: it did so lately",
            Some(false) => ". The daemon hasn't read them lately either",
            None => "",
        }
    );
    Line {
        ok,
        fix: Some(fix.into()),
        actor: Some("agent-runnable".into()),
        problem: (!ok).then(|| ouro_daemon::heart::copies::NOTES_UNREAD.into()),
        // What only the notes can say stays open, whatever colour this line has.
        unread: true,
        ..Line::green("copies", says)
    }
}

/// A pause or disconnect here can be newer than the last published note.
/// Live status can rule out a copy, not vouch for what it hasn't told its peers.
fn check_here(copies: &mut Value, status: &Value) {
    let here = copies.as_array_mut().into_iter().flatten();
    for c in here.filter(|c| c["here"] == true) {
        let all_paused = status["paused"] == true || status["senses"]["paused"] == true;
        if all_paused {
            c["paused"] = json!(true);
        }
        if let Some(senses) = status["senses"]["senses"].as_array()
            && let Some(ready) = c["people_senses"].as_array_mut()
        {
            ready.retain(|id| {
                senses.iter().any(|s| {
                    s["id"] == *id
                        && s["enabled"] == true
                        && s["connected"] == true
                        // Each sense also reads as paused while the whole agent is.
                        && (all_paused || s["paused"] == false)
                        && !matches!(
                            s["health"]["status"].as_str(),
                            Some("error" | "needs_config")
                        )
                })
            });
        }
    }
}

/// The `copies` line: when each copy of the agent was last heard from and last started a turn,
/// and whether the agent outlives the loss of a machine ([`ouro_daemon::heart::copies::health`]).
/// A silent copy is no fault while two others are alive on two machines, since they do its work.
/// It is red when fewer than two copies are alive (sync off counts as one), when nothing shows
/// the live ones run on two machines, or when this one can't tell the others what it does.
fn copies_line(copies: &Value) -> Line {
    copies_line_in(&json!({"copies": copies}))
}

/// [`copies_line`] with what this machine's own records add. A note of this copy's that fails
/// comes first, with git's reason: it says why the rest may be wrong.
fn copies_line_in(data: &Value) -> Line {
    let copies = &data["copies"];
    use ouro_daemon::heart::copies as of;
    if let Some(why) = copies["unread"].as_str() {
        return copies_unread(why, copies["no_git"] == true, &copies["daemon_reads"]);
    }
    let empty = Vec::new();
    let ago = |s: &Value| {
        let s = s.as_u64().unwrap_or(0);
        match s {
            0..60 => format!("{s} s ago"),
            60..3_600 => format!("{} min ago", s / 60),
            3_600..172_800 => format!("{} h ago", s / 3_600),
            _ => format!("{} days ago", s / 86_400),
        }
    };
    let known = copies.as_array().unwrap_or(&empty);
    let mut says: Vec<String> = Vec::new();
    for c in known {
        let (here, seen) = (c["here"] == true, ago(&c["seen_s_ago"]));
        let state = if c["unreadable"] == true {
            format!("wrote {seen}, and this copy can't read it")
        } else if c["alive"] == true {
            let acted = c["acted_s_ago"].is_u64().then(|| ago(&c["acted_s_ago"]));
            acted.map_or("alive, no turn yet today".into(), |a| {
                format!("alive, last turn {a}")
            })
        } else if c["stopped"] == true {
            format!("stopped {seen}")
        } else {
            format!("last heard from {seen}")
        };
        let name = text(&c["name"]);
        let gave_up: String = c["given_up"].as_array().into_iter().flatten().fold(
            String::new(),
            |said, g| {
                let (what, due) = (text(&g["what"]).replacen(':', " ", 1), text(&g["due"]));
                format!(
                    "{said}, gave up {what} due {due} (a restart cut it off, and another copy may \
                     have finished it)"
                )
            },
        );
        says.push(format!(
            "{name}{}: {state}{gave_up}",
            if here { " (here)" } else { "" }
        ));
    }
    let mut says = says.join("; ");
    let running = data["running"] == true;
    if running && data["answers"] == false && copies.is_array() {
        says.push_str(". This copy's daemon runs but didn't answer");
        says = says.trim_start_matches(". ").into();
    }
    let health = of::health(copies);
    let add = "add a copy on another machine: update `ouro` there and run `ouro clone` with that remote (the engine README's \"One agent on several machines\")";
    let unseen = "The copies can't all see what the others do, so work may be done twice";
    let own = crate::copy_inventory::own(data).filter(|_| health.off.is_none());
    if let Some((why, fault)) = own.and_then(crate::copy_inventory::note_fault) {
        return Line {
            area: "copies".into(),
            ok: false,
            says: format!(
                "{}. This copy {fault}. {unseen}",
                if says.is_empty() {
                    "this copy has written no note"
                } else {
                    says.as_str()
                }
            ),
            fix: Some(if running {
                crate::copy_inventory::note_fix(why).into()
            } else {
                "start it with `ouro-v2 up`".into()
            }),
            actor: Some("agent-runnable".into()),
            problem: Some(
                if why.starts_with(of::CANT_FETCH) {
                    of::NOTES_OUT_OF_REACH
                } else {
                    of::COPY_NOT_HEARD
                }
                .into(),
            ),
            ..Line::default()
        };
    }
    let Some(problem) = health.problem else {
        let (live, hosts) = (health.live.len(), health.hosts.len());
        return Line::green(
            "copies",
            format!("{says}; {live} live copies, on {hosts} machines"),
        );
    };
    let (says, fix, actor) = match (problem, health.off.as_deref()) {
        (of::COPY_UNREADABLE, _) => (
            format!("{says}. {unseen}"),
            COPIES_KEY_FIX.to_string(),
            "agent-runnable",
        ),
        (of::COPY_NOT_HEARD, Some(of::NO_REMOTE)) => (
            "`sync` is on, but the bundle's git has no remote by the name `sync` gives, so no other copy can hear of this one".to_string(),
            "add the remote to the bundle's git (`git remote add origin <url>` in the bundle), or name the one it has as `sync.remote` in agent.json".to_string(),
            "agent-runnable",
        ),
        (of::COPY_NOT_HEARD, Some(_)) => (
            "this machine has no id, and none can be written to `~/.ouro-cli/machine.json`, so no other copy can tell this one apart".to_string(),
            "check that HOME is set and `~/.ouro-cli` can be written to, then run `ouro-v2 up`".to_string(),
            "agent-runnable",
        ),
        (of::COPY_NOT_HEARD, None) => (
            format!(
                "{}. {unseen}",
                if says.is_empty() { "this copy has written no note" } else { says.as_str() }
            ),
            if running && data["answers"] == false {
                "run `ouro-v2 doctor` again in a minute, since a busy machine makes a daemon slow to answer; if it still doesn't, `ouro-v2 restart`"
            } else if running {
                "its daemon runs, and there's no record here of why its note is missing. One may be on its way: run `ouro-v2 doctor` again in a minute. If this stays, look for `notes_failing` in `state/daemon.log`"
            } else {
                "start it with `ouro-v2 up`"
            }
            .to_string(),
            "agent-runnable",
        ),
        (of::COPIES_TOO_FEW, Some(_)) => (
            "`sync` is off in agent.json, so this agent runs as one copy, on this machine. One is enough to run it, but if this machine goes down, the agent goes dark".to_string(),
            format!("turn on `sync` with a git remote and {add}"),
            "human-choice",
        ),
        (of::COPIES_TOO_FEW, None) => {
            let alive = health.live.join(", ");
            use crate::copy_inventory::{Last, last_word, only_late};
            let others: Vec<(&Value, Last)> = known
                .iter()
                .filter(|c| c["here"] != true && c["unreadable"] != true)
                .map(|c| (c, last_word(data, c)))
                .collect();
            let names = |wanted: &dyn Fn(&Value, &Last) -> bool| -> Vec<String> {
                let found = others.iter().filter(|(c, last)| wanted(c, last));
                found.map(|(c, _)| text(&c["name"])).collect()
            };
            let stopped = names(&|_, last| *last == Last::Stopped);
            // A daemon on a busy machine or behind a slow remote is unheard too.
            let late = names(&|c, last| *last == Last::Unheard && only_late(c));
            let quiet = names(&|c, last| {
                *last == Last::Unheard && !only_late(c) && c["stopped"] != true
            });
            let back = names(&|c, last| *last == Last::Unheard && c["stopped"] == true);
            let only = if late.is_empty() && quiet.is_empty() && back.is_empty() {
                format!("Only {alive} is alive, so if it goes down, the agent goes dark")
            } else {
                format!("Only {alive} is known to be alive. If no other copy is, the agent goes dark when it goes down")
            };
            let mut steps = Vec::new();
            if !stopped.is_empty() {
                let copies = if stopped.len() == 1 { "copy" } else { "copies" };
                steps.push(format!(
                    "start the {copies} on {} with `ouro-v2 up` there",
                    and_list(&stopped)
                ));
            }
            let ask = "run `ouro-v2 doctor` there: it says whether the daemon runs and what to do";
            if !late.is_empty() {
                steps.push(format!(
                    "{} may be running with a late note: run `ouro-v2 doctor` again in a few minutes. If that still shows it, {ask}",
                    and_list(&late)
                ));
            }
            if !back.is_empty() {
                steps.push(format!(
                    "a copy on {} may be running, by a start record that is still open: run `ouro-v2 doctor` again in a few minutes. If that still shows it, {ask}",
                    and_list(&back)
                ));
            }
            if !quiet.is_empty() {
                steps.push(format!(
                    "{} went quiet without saying it stopped: {ask}",
                    and_list(&quiet)
                ));
            }
            if others.is_empty() {
                (
                    format!("{says}. Only this copy has ever been heard from, so if {alive} goes down, the agent goes dark"),
                    add.to_string(),
                    "human-choice",
                )
            } else if steps.is_empty() {
                (format!("{says}. {only}"), add.to_string(), "human-choice")
            } else {
                (
                    format!("{says}. {only}"),
                    format!("{}. If a machine is gone, {add}", steps.join(". ")),
                    "agent-runnable",
                )
            }
        }
        _ if !health.unplaced.is_empty() => (
            format!(
                "{says}. {} can't tell which machine {} on, so nothing shows that the copies run on two",
                and_list(&health.unplaced),
                if health.unplaced.len() == 1 { "it runs" } else { "they run" }
            ),
            format!(
                "run `ouro-v2 update` on {}; a copy in a container needs the host's `/etc/machine-id` mounted read-only to tell its machine",
                and_list(&health.unplaced)
            ),
            "agent-runnable",
        ),
        _ => (
            format!(
                "{says}. {} run on one machine, so if it goes down, the agent goes dark",
                and_list(&health.live)
            ),
            add.to_string(),
            "human-choice",
        ),
    };
    Line {
        area: "copies".into(),
        ok: false,
        says,
        fix: Some(fix),
        actor: Some(actor.into()),
        problem: Some(problem.into()),
        ..Line::default()
    }
}

/// The `answering` line: whether two machines could each take over, which takes a working sense for
/// people and no pause. `None` while the `copies` line is red, since that comes first. It is a line
/// of its own because a machine can do the agent's other work and answer nobody, and because how
/// another machine does says nothing about a build just installed here ([`crate::auto_update`]).
fn answering_line(copies: &Value) -> Option<Line> {
    use ouro_daemon::heart::copies::{self as of, Readiness};
    let health = of::health(copies);
    if health.problem.is_some() {
        return None;
    }
    let (mut says, mut repairs, mut choices) = (Vec::new(), Vec::new(), Vec::new());
    for c in copies.as_array()?.iter().filter(|c| c["alive"] == true) {
        let name = text(&c["name"]);
        let state = match of::readiness(c) {
            Readiness::Ready => "working sense for people",
            Readiness::Paused => {
                choices.push(format!(
                    "on {name}, run `ouro-v2 senses --resume` when the pause should end"
                ));
                if c["people_senses"].as_array().is_some_and(Vec::is_empty) {
                    "paused, with no connected, working and unpaused sense for people"
                } else {
                    "paused: it still answers whoever writes, but what the agent starts itself, such as check-ins and reminders, waits"
                }
            }
            Readiness::NoSense => {
                choices.push(format!(
                    "on {name}, run `ouro-v2 senses` and check which sense should take people's messages there"
                ));
                "no connected, working and unpaused sense for people"
            }
            Readiness::Standby => {
                choices.push(format!(
                    "on {name}, turn on another sense for people, or be ready to point the Teams bot at it by hand"
                ));
                "its only sense for people is Teams, and the bot points at another machine"
            }
            Readiness::TeamsUnclear => {
                choices.push(format!(
                    "on {name}, set up the watch on where the Teams bot points (engine README, \"Teams on several copies\")"
                ));
                "can't tell whether it can answer (its only sense for people is Teams, and it can't say where the bot points)"
            }
            Readiness::TeamsUnproved => {
                choices.push("see the `teams bot` line".into());
                "its only sense for people is Teams, which isn't shown to work there"
            }
            Readiness::Unknown => {
                repairs.push(format!(
                    "on {name}, run `ouro-v2 update`, or restart it if that build is already installed"
                ));
                "can't tell whether it can answer (its note doesn't say)"
            }
            Readiness::Stale if c["clock_ahead"] == true => {
                repairs.push(format!(
                    "check both clocks and run `ouro-v2 doctor` on {name}"
                ));
                "can't tell whether it can answer (its note is dated in the future)"
            }
            Readiness::Stale => {
                repairs.push(format!(
                    "check `ouro-v2 doctor` on {name}, that it can publish its notes, and both clocks"
                ));
                "can't tell whether it can still answer (its note is dated over 3 minutes ago)"
            }
        };
        let here = if c["here"] == true { " (here)" } else { "" };
        says.push(format!("{name}{here}: {state}"));
    }
    let says = says.join("; ");
    if health.ready_hosts >= 2 {
        return Some(Line::green(ANSWERING, says));
    }
    // What an agent can do goes first, and one choice doesn't hide it.
    let actor = if repairs.is_empty() {
        "human-choice"
    } else {
        "agent-runnable"
    };
    repairs.append(&mut choices);
    Some(Line {
        area: ANSWERING.into(),
        ok: false,
        says: format!(
            "{says}. Fewer than two machines can be counted on both to hear people and to start the agent's own work"
        ),
        fix: Some(repairs.join("; ")),
        actor: Some(actor.into()),
        problem: Some(of::COPIES_NOT_READY.into()),
        ..Line::default()
    })
}

/// `a`, `a and b`, `a, b and c`.
fn and_list(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// The `teams bot` line, for an agent with Teams whose copies know of each other: which copy the
/// bot's one address points at, whether it works, and which others are ready for a handoff by
/// hand, since the copies don't move the bot themselves. Green only when a live copy proving its
/// own address holds it, the copies agree on that, and another live one is ready for the same
/// bot or no other is set up for it. A copy whose note can't be read may be the one the bot points
/// at, so it is never green with one. It names no address and no Azure detail. `None` when no copy
/// says anything about Teams, and for a lone copy that has no setup file and no tunnel job loaded.
fn teams_bot_line(copies: &Value) -> Option<Line> {
    fn teams(c: &Value) -> &Value {
        &c["teams"]
    }
    fn name(c: &Value) -> String {
        let here = if c["here"] == true { " (here)" } else { "" };
        format!("{}{here}", text(&c["name"]))
    }
    fn ready(c: &Value) -> bool {
        teams(c)["offers"].is_string() && teams(c)["why"].is_null()
    }
    /// Why `c` isn't ready to take Teams for `bot`, or `None` when it is.
    fn cannot(c: &Value, bot: &Value) -> Option<&'static str> {
        let w = teams(c);
        let why = match w["why"].as_str() {
            _ if c["alive"] != true => "not heard from",
            _ if w["bot"].is_string() && w["bot"] != *bot => match tunnel_job(c) {
                Some(_) => {
                    "set up for another bot, which the tunnel job loaded there is taken to move"
                }
                None => "set up for another bot",
            },
            Some("not_set_up") => "not set up for Teams",
            Some("setup_refused") => "its Teams setup is refused",
            Some("other_controller") => "another job there moves the bot",
            Some("controller_unknown") => "launchd there can't be asked about other jobs",
            Some("address_unproved") => "its address doesn't reach its sense-teams",
            Some("other_bot") => "its sense-teams serves another bot",
            Some("sense_unhealthy") if w["model_login_rejected"] == true && w["proved"] == true => {
                "the model provider refuses its sign-in, so messages there go unanswered"
            }
            Some("sense_unhealthy") => "its sense-teams isn't linked or can't send",
            Some(_) => "its sense-teams' health can't be read",
            None if w["unread"] == true || !w["points_at"].is_string() => "can't read the bot",
            None if w["bot"] != *bot => "doesn't say which bot it is set up for",
            None => return None,
        };
        Some(why)
    }
    let red = |says: String, fix: String, actor: &str| Line {
        area: "teams bot".into(),
        ok: false,
        says,
        problem: Some(fix.clone()),
        fix: Some(fix),
        actor: Some(actor.into()),
        ..Line::default()
    };
    let (agent, human) = ("agent-runnable", "human-choice");
    let words: Vec<&Value> = copies
        .as_array()?
        .iter()
        .filter(|c| teams(c).is_object())
        .collect();
    if words.is_empty() {
        return None;
    }
    let unread = copies.as_array()?.iter().any(|c| c["unreadable"] == true);
    let setup = "its operator writes `~/.ouro-cli/teams-endpoint/<agent>.json` (engine README, \"Teams on several copies\")";
    if !words.iter().any(|c| teams(c)["offers"].is_string()) {
        // A lone copy has nobody to hand Teams to, and its sense's own line says whether it works,
        // unless its setup file is refused, or launchd there has a tunnel job that points the bot,
        // which needs an order to move off.
        let speaks = |c: &&Value| {
            c["alive"] == true
                && (teams(c)["why"] == "setup_refused"
                    || matches!(teams(c)["controller"].as_str(), Some("v1" | "other")))
        };
        if words.len() == 1 && !words.iter().any(speaks) {
            return None;
        }
        return Some(not_set_up(&words, setup, unread));
    }
    // What a live copy made of the bot: the copy here, else the one heard from last.
    let judged = |c: &&Value| {
        c["alive"] == true
            && teams(c)["verdict"]["kind"]
                .as_str()
                .is_some_and(|k| k != "off")
    };
    let here = words
        .iter()
        .copied()
        .filter(judged)
        .find(|c| c["here"] == true);
    let latest = words
        .iter()
        .copied()
        .filter(judged)
        .min_by_key(|c| c["seen_s_ago"].as_u64().unwrap_or(u64::MAX));
    let Some(view) = here.or(latest) else {
        let loaded: String = (words.iter().filter(|c| c["alive"] == true))
            .filter_map(|c| Some(format!("; launchd on {} has {} loaded, so leave that job and the bot as they are until then", name(c), tunnel_job(c)?)))
            .collect();
        return Some(red(
            "no live copy set up for Teams has looked at the bot lately".into(),
            format!(
                "start a copy set up for Teams (`ouro-v2 up` there) and check again in a minute{loaded}"
            ),
            agent,
        ));
    };
    // How another machine gets ready for `bot`. One that is set up and only has its model's sign-in
    // refused needs no setup file. A holder found lost is no way out of its own loss.
    let another_ready = |bot: &Value| {
        let refused = words.iter().find(|c| {
            let w = teams(c);
            c["alive"] == true
                && c["machine"] != teams(view)["verdict"]["holder_machine"]
                && w["bot"] == *bot
                && w["why"] == "sense_unhealthy"
                && w["model_login_rejected"] == true
                && w["proved"] == true
        });
        match refused {
            Some(c) => format!(
                "renew the model sign-in on {} (the `teams` line of `ouro-v2 doctor` there gives the command)",
                name(c)
            ),
            None => format!("to have another machine ready, {setup}"),
        }
    };
    let verdict = &teams(view)["verdict"];
    let (looker, holder) = (name(view), text(&verdict["holder"]));
    let looks = verdict["looks"].as_u64().unwrap_or(0);
    let ambiguous = || {
        red(
            "the bot points at an address more than one copy offers".into(),
            format!("give each machine its own `url`: {setup}"),
            human,
        )
    };
    // Live copies whose launchd may move the view's bot. A job on a copy set up for another bot is
    // that bot's, and nothing here may tell anyone to retire it.
    let movers: Vec<&Value> = (words.iter().copied())
        .filter(|c| c["alive"] == true)
        .filter(|c| !teams(c)["bot"].is_string() || teams(c)["bot"] == teams(view)["bot"])
        .collect();
    let jobs: Vec<&Value> = (movers.iter().copied())
        .filter(|c| tunnel_job(c).is_some())
        .collect();
    let disagree = || {
        red(
            "the copies don't agree on which copy the bot points at; a registration or a setup changed".into(),
            "check again in a minute, once every copy has looked again".into(),
            agent,
        )
    };
    if unread && verdict["kind"] == "unclaimed" {
        return Some(red(
            "the bot points at an address no copy of this bot is known to offer, but another copy's note can't be read, so it may be that copy's".into(),
            format!("leave the bot where it points; {COPIES_KEY_FIX}"),
            agent,
        ));
    }
    // A machine moving off a tunnel job can't be ready yet, so where its move stands comes first
    // while the view's own read has the bot on it or on no copy of the view's bot. Any other
    // verdict is shown as it is, and another copy's word about where the bot points never counts.
    let (bot, points_at) = (&teams(view)["bot"], &teams(view)["points_at"]);
    let moving = |c: &&Value| {
        c["alive"] == true
            && bot.is_string()
            && teams(c)["bot"] == *bot
            && teams(c)["offers"].is_string()
            && teams(c)["why"] == "other_controller"
            && matches!(teams(c)["controller"].as_str(), Some("v1" | "other"))
    };
    let tunnel = match verdict["kind"].as_str() {
        Some("unclaimed") if points_at.is_string() => {
            let tunnels = words.iter().copied().filter(moving);
            if tunnels.clone().any(|c| teams(c)["offers"] == *points_at) {
                return Some(disagree());
            }
            tunnels
                .max_by_key(|c| c["here"] == true)
                .map(|c| (c, false))
        }
        Some("here") if teams(view)["offers"] == *points_at => {
            Some(view).filter(moving).map(|c| (c, true))
        }
        Some("held") if verdict["holder_machine"].is_string() => words
            .iter()
            .copied()
            .find(|c| c["machine"] == verdict["holder_machine"])
            .filter(moving)
            .filter(|c| teams(c)["offers"] == *points_at)
            .map(|c| (c, true)),
        _ => None,
    };
    if let Some((copy, bot_on_it)) = tunnel {
        if unread {
            return Some(red(
                format!(
                    "the bot points at {}'s address, but another copy's note can't be read, so nobody can tell whether that copy offers the same address",
                    name(copy)
                ),
                format!("retire no tunnel job yet; {COPIES_KEY_FIX}"),
                agent,
            ));
        }
        return Some(moving_off_a_tunnel_job(copy, bot_on_it));
    }
    let holder_copy = match verdict["kind"].as_str() {
        Some("here")
            if teams(view)["offers"].is_string()
                && teams(view)["offers"] == teams(view)["points_at"] =>
        {
            view
        }
        Some("held") => {
            // The copy itself, by its machine id, and only while its setup is what was read.
            let id = &verdict["holder_machine"];
            let found = words.iter().copied().find(|c| c["machine"] == *id);
            let agrees = |c: &&Value| {
                teams(view)["points_at"].is_string()
                    && teams(c)["bot"] == teams(view)["bot"]
                    && teams(c)["offers"] == teams(view)["points_at"]
            };
            match found.filter(agrees) {
                Some(copy) if id.is_string() => copy,
                _ => return Some(disagree()),
            }
        }
        Some("here") => return Some(disagree()),
        Some("unreadable") => {
            return Some(red(
                format!("{looker} can't read where the bot points"),
                format!(
                    "check that `az bot show` works on {looker} for the bot its Teams setup names; signing it in is its operator's"
                ),
                human,
            ));
        }
        Some("invalid") => {
            return Some(red(
                "the bot points at something that isn't a Teams address (https, a host name, no credentials, query or fragment, ending in /api/messages)".into(),
                "decide where the bot should point; the copies only judge a Teams address".into(),
                human,
            ));
        }
        Some("unclaimed") if !jobs.is_empty() => {
            let (on, job) = (name(jobs[0]), tunnel_job(jobs[0]).unwrap_or_default());
            let able = words.iter().find(|c| cannot(c, bot).is_none());
            return Some(red(
                format!(
                    "the bot points at an address no copy of this bot offers, and launchd on {on} has {job} loaded, which may have pointed it there"
                ),
                match able {
                    Some(to) => format!(
                        "{}cut over in one sitting: point the bot at {to}'s address, check a message arrives through it, then retire {job} on {on}. {CUTOVER_GAP}",
                        find_out_first(jobs[0]),
                        to = name(to)
                    ),
                    None => format!(
                        "leave {job} on {on} and the bot as they are until a copy set up for this bot can take Teams ({})",
                        (words.iter())
                            .filter_map(|c| Some(format!("{}: {}", name(c), cannot(c, bot)?)))
                            .collect::<Vec<_>>()
                            .join("; ")
                    ),
                },
                human,
            ));
        }
        Some("unclaimed") => {
            return Some(red(
                "the bot points at an address no copy of this bot offers".into(),
                "decide whether the copies should watch Teams; if so, point the bot at one copy's address".into(),
                human,
            ));
        }
        Some("ambiguous") => return Some(ambiguous()),
        Some("doubted") => {
            let (says, fix) = match verdict["because"].as_str() {
                Some("few") => (
                    format!("{looks} look(s) in a row; it counts as stopped after 3"),
                    "nothing yet: if it lasts, the next looks say whether it stopped".to_string(),
                ),
                Some("holder_proves") => (
                    format!("but {holder} proves it answers from its side"),
                    format!("check {looker}'s route to the bot's address (its name and network)"),
                ),
                Some("reached") => (
                    format!("but {} reaches it", text(&verdict["by"])),
                    format!("check {looker}'s route to the bot's address (its name and network)"),
                ),
                _ => (
                    format!(
                        "but {looker} can't judge: it isn't hearing the other copies or isn't ready for Teams itself"
                    ),
                    format!("check the copies line and {looker}'s own Teams setup"),
                ),
            };
            return Some(red(
                format!("{holder}'s address fails from {looker}, {says}"),
                fix,
                agent,
            ));
        }
        Some("lost") => {
            let bot = &teams(view)["bot"];
            // Its own note may be newer than the look that put it first.
            let refused = (words.iter())
                .filter(|c| c["machine"] == verdict["first_machine"])
                .filter(|c| teams(c)["model_login_rejected"] == true)
                .find_map(|c| cannot(c, bot));
            let (says, fix) = match verdict["first"].as_str() {
                Some(first) if refused.is_some() => (
                    format!(
                        "{first} was first in line for a handoff, but {}",
                        refused.unwrap_or_default()
                    ),
                    another_ready(bot),
                ),
                Some(first) => (
                    format!("{first} is first in line for a handoff"),
                    format!(
                        "the copies can't move the bot themselves yet (ourostack/ouroboros#2996); decide whether to point it at {first}'s address"
                    ),
                ),
                None => (
                    "no other copy is ready for a handoff".to_string(),
                    another_ready(bot),
                ),
            };
            return Some(red(
                format!(
                    "Teams is down: {holder}'s address stopped answering ({looks} looks from {looker}); {says}"
                ),
                fix,
                human,
            ));
        }
        _ => {
            return Some(red(
                format!("{looker} says something about the bot this doctor doesn't know"),
                "update `ouro-v2` here (`ouro-v2 update`)".into(),
                agent,
            ));
        }
    };
    let bot = &teams(holder_copy)["bot"];
    let held_by = name(holder_copy);
    if holder_copy["alive"] != true || !ready(holder_copy) {
        let why = cannot(holder_copy, bot).unwrap_or("isn't ready for Teams");
        let answers = if verdict["answers"] == true {
            "; its address still answers"
        } else {
            ""
        };
        return Some(red(
            format!("{held_by} holds it, but {why}{answers}"),
            format!("start or fix the copy on {held_by} (`ouro-v2 doctor` there)"),
            agent,
        ));
    }
    let rest = || (words.iter().copied()).filter(|c| !std::ptr::eq(*c, holder_copy));
    // A setup can change after the holder looked.
    if rest().any(|c| teams(c)["bot"] == *bot && teams(c)["offers"] == teams(holder_copy)["offers"])
    {
        return Some(ambiguous());
    }
    if unread {
        return Some(red(
            format!(
                "{held_by} holds it and its address reaches its sense-teams, but another copy's note can't be read, so nobody can tell whether that copy offers the same address"
            ),
            COPIES_KEY_FIX.into(),
            agent,
        ));
    }
    // While such a job is loaded anywhere, the bot may not stay where it is.
    if let Some(on) = jobs.first() {
        let job = tunnel_job(on).unwrap_or_default();
        let on_name = name(on);
        return Some(red(
            format!(
                "{held_by} holds it and its address reaches its sense-teams, but launchd on {on_name} has {job} loaded, which may point the bot back at its own tunnel when it restarts"
            ),
            format!(
                "{}check a message arrives through {held_by}'s address, then retire {job} on {on_name}",
                find_out_first(on)
            ),
            human,
        ));
    }
    // Each copy reads the bot for itself, minutes apart, so either may be the one that is behind.
    let differs = |c: &&Value| {
        let (own, w) = (teams(view), teams(c));
        c["alive"] == true
            && w["bot"] == *bot
            && w["unread"] != true
            && (w["verdict"]["kind"] == "invalid"
                || w["points_at"].is_string() && w["points_at"] != own["points_at"])
    };
    if let Some(other) = words.iter().copied().find(differs) {
        let other = name(other);
        return Some(red(
            format!(
                "{looker} and {other} read different addresses for the bot, so nobody can tell which copy holds it"
            ),
            format!(
                "check again in six minutes, once both have read it again; if they still differ, compare what `az bot show` says on {looker} and on {other} for the bot their Teams setups name"
            ),
            agent,
        ));
    }
    if let Some(on) = (movers.iter()).find(|c| teams(c)["controller"] == "unknown") {
        let on = name(on);
        return Some(red(
            format!(
                "{held_by} holds it and its address reaches its sense-teams, but launchd on {on} can't be asked whether a job there may move the bot"
            ),
            format!("check that `launchctl list` works on {on}, then check again in a minute"),
            agent,
        ));
    }
    let (able, unable): (Vec<&Value>, Vec<&Value>) = rest().partition(|c| cannot(c, bot).is_none());
    let standby: Vec<String> = able.into_iter().map(name).collect();
    let others: Vec<String> = unable
        .into_iter()
        .filter_map(|c| cannot(c, bot).map(|why| format!("{}: {why}", name(c))))
        .collect();
    // One stable address with one copy behind it is a setup of its own: nobody else was meant to
    // take over unless another copy is set up for this bot, or has a setup that can't be read.
    let alone = !rest().any(|c| {
        let w = teams(c);
        w["why"] == "setup_refused" || w["offers"].is_string() && w["bot"] == *bot
    });
    if standby.is_empty() && alone {
        let mut says = format!(
            "{held_by} holds it and its address reaches its sense-teams; no other copy is set up for this bot, so none can take Teams over if it goes down"
        );
        if !others.is_empty() {
            says.push_str(&format!("; {}", others.join("; ")));
        }
        return Some(Line::green("teams bot", says));
    }
    if standby.is_empty() {
        return Some(red(
            format!(
                "{held_by} holds it; no other copy is ready for a handoff ({}), so Teams goes dark with it",
                others.join("; ")
            ),
            another_ready(bot),
            human,
        ));
    }
    let mut says = format!(
        "{held_by} holds it; if it goes down, {} could take Teams by hand (the copies don't move the bot themselves yet)",
        standby.join(", ")
    );
    if !others.is_empty() {
        says.push_str(&format!("; {}", others.join("; ")));
    }
    Some(Line::green("teams bot", says))
}

/// What a cutover off v1's tunnel job can't avoid.
const CUTOVER_GAP: &str = "Messages sent while the bot is switched can be missed; stopping the \
     job first takes Teams down while the bot still points at its tunnel; and until the job is \
     retired, it may point the bot back at its own tunnel when it restarts. This line can take \
     about six minutes to see where the bot points now";

/// The job launchd on `copy`'s machine has loaded that may move the bot, if any.
fn tunnel_job(copy: &Value) -> Option<&'static str> {
    match copy["teams"]["controller"].as_str()? {
        "v1" => Some("v1's Teams tunnel job (`bot.ouro.teams-tunnel`)"),
        "other" => Some("a job with `teams-tunnel` in its label"),
        _ => None,
    }
}

/// What comes before retiring the job on `copy`'s machine. One known only by its label may carry
/// the stable address, and one on a copy that isn't set up may move another bot.
fn find_out_first(copy: &Value) -> &'static str {
    let w = &copy["teams"];
    match (w["controller"] == "v1", w["bot"].is_string()) {
        (true, true) => "",
        (true, false) => {
            "find out which bot that job moves first (leave it alone if it isn't this one); "
        }
        (false, true) => {
            "find out what that job does first (if it carries the stable address itself, keep it, under a label without `teams-tunnel`, rather than retire it); "
        }
        (false, false) => {
            "find out what that job does first (leave it alone if it moves another bot; if it carries the stable address itself, keep it, under a label without `teams-tunnel`, rather than retire it); "
        }
    }
}

/// The `teams bot` line for a copy set up for Teams whose machine still has a tunnel job that
/// moves the bot, while the bot points at it (`bot_on_it`) or at no copy of its bot: where the
/// move off that job stands. The copy can't report ready until the job is retired, so the line
/// follows its own proof of the address and where the bot points instead.
fn moving_off_a_tunnel_job(copy: &Value, bot_on_it: bool) -> Line {
    let w = &copy["teams"];
    let here = if copy["here"] == true { " (here)" } else { "" };
    let n = format!("{}{here}", text(&copy["name"]));
    let (job, first) = (tunnel_job(copy).unwrap_or_default(), find_out_first(copy));
    let line = |says: String, fix: String| Line {
        area: "teams bot".into(),
        ok: false,
        says,
        problem: Some(fix.clone()),
        fix: Some(fix),
        actor: Some("human-choice".into()),
        ..Line::default()
    };
    if w["proved"] != true {
        let why = match w["unproved"].as_str() {
            Some("other_bot") => "its sense-teams serves another bot",
            Some("sense_unhealthy") => "its sense-teams isn't linked or can't send",
            Some("health_unreadable") => "its sense-teams' health can't be read",
            _ => "it doesn't reach its sense-teams",
        };
        let (on_it, leave) = match bot_on_it {
            true => ("; the bot points at that address", ""),
            false => ("", " and the bot where it points"),
        };
        return line(
            format!(
                "{n} is set up for Teams while launchd there still has {job} loaded, and its stable address isn't proved yet: {why}{on_it}"
            ),
            format!(
                "make {n}'s stable address reach its sense-teams first; leave {job} as it is{leave} until this line says the address works"
            ),
        );
    }
    if w["model_login_rejected"] == true {
        let leave = if bot_on_it {
            "leave the bot and that job as they are until then"
        } else {
            "leave that job and the bot where it points until then"
        };
        return line(
            format!(
                "{n}'s stable address reaches its sense-teams, but the model provider refuses its sign-in, so messages there go unanswered; launchd there still has {job} loaded"
            ),
            format!(
                "renew the sign-in on {n} (the `teams` line of `ouro-v2 doctor` there gives the command) before you go on with the move; {leave}"
            ),
        );
    }
    if bot_on_it {
        return line(
            format!(
                "the bot points at {n}'s stable address, which reaches its sense-teams, but launchd there still has {job} loaded, so {n} can't report ready until it is retired"
            ),
            format!(
                "{first}check a message arrives through the stable address, then retire {job}; {n} reports ready after that. Until it is retired, it may point the bot back at its own tunnel when it restarts"
            ),
        );
    }
    line(
        format!(
            "{n}'s stable address reaches its sense-teams, but launchd there still has {job} loaded, so {n} can't report ready until it is retired; the bot points at an address no copy offers"
        ),
        format!(
            "{first}cut over in one sitting: point the bot at {n}'s stable address, check a message arrives through it, then retire {job}, after which {n} reports ready. {CUTOVER_GAP}"
        ),
    )
}

/// The `teams bot` line when no copy is set up to take Teams. It says when launchd on a live copy
/// has v1's Teams tunnel job, or another like it, loaded, and the order for moving to the copies.
/// A loaded job shows a controller is there, not where the bot points now or that Teams works. A
/// setup file that is there but refused comes first: writing one is no advice for that copy.
/// `unread` is whether another copy's note can't be read, which may hide one that is set up.
fn not_set_up(words: &[&Value], setup: &str, unread: bool) -> Line {
    use ouro_daemon::senses::teams_endpoint::V1_TUNNEL;
    let live = |key: &str, code: &str| -> Vec<String> {
        let copies = words.iter().copied();
        let has = copies.filter(|c| c["alive"] == true && c["teams"][key] == code);
        let named = has.map(|c| {
            let here = if c["here"] == true { " (here)" } else { "" };
            format!("{}{here}", text(&c["name"]))
        });
        named.collect()
    };
    let on = |kind: &str| live("controller", kind);
    let (v1, other, unknown) = (on("v1"), on("other"), on("unknown"));
    let refused = live("why", "setup_refused");
    let not_set = if unread {
        "no copy whose note can be read is set up to take Teams (another copy's can't be read)"
    } else {
        "no copy is set up to take Teams"
    };
    let order = |job: &str, on: &str| {
        format!(
            "leave {job} as it is while you prepare, in this order: 1) give the machine ({on}) a \
             stable public address that reaches its sense-teams (a quick tunnel gets a new address \
             each time it starts); 2) its operator writes `~/.ouro-cli/teams-endpoint/<agent>.json` \
             with that address, and this line then says whether the address reaches sense-teams \
             (the copy can't report ready while {job} is loaded); 3) cut over in one sitting: \
             point the bot at the stable address, check a message arrives through it, then retire \
             {job}, once you know it moves this bot and not another agent's, after which the copy reports ready. {CUTOVER_GAP}"
        )
    };
    let unknown_too = match (v1.is_empty() && other.is_empty(), unknown.is_empty()) {
        (false, false) => format!(
            "; launchd on {} can't be asked about such jobs",
            unknown.join(", ")
        ),
        _ => String::new(),
    };
    let (says, fix) = if !refused.is_empty() {
        let on = refused.join(", ");
        let jobs = !(v1.is_empty() && other.is_empty() && unknown.is_empty());
        let (loaded, leave) = match jobs {
            true => (
                "; a Teams tunnel job is loaded on one of the copies' machines, or launchd there can't be asked",
                "; leave any such job, and the bot, as they are until this line says what comes next",
            ),
            false => ("", ""),
        };
        (
            format!("{not_set}: the setup file on {on} is there but refused{loaded}"),
            format!(
                "on {on}, make `~/.ouro-cli/teams-endpoint/<agent>.json` a plain file outside the bundle, in a folder, both owned by its operator and writable by nobody else, with the contents the engine README shows (\"Teams on several copies\"); on Windows no setup is trusted yet{leave}"
            ),
        )
    } else if !v1.is_empty() {
        let on = v1.join(", ");
        (
            format!(
                "{not_set}; launchd on {on} has v1's Teams tunnel job (`{V1_TUNNEL}`) loaded. That \
                 shows v1 can point the bot from there, not that the bot points there now or that \
                 Teams works (the `teams` line checks sense-teams){unknown_too}"
            ),
            order(&format!("v1's job (`{V1_TUNNEL}`)"), &on),
        )
    } else if !other.is_empty() {
        let on = other.join(", ");
        (
            format!(
                "{not_set}; launchd on {on} has a job with `teams-tunnel` in its label loaded, which \
                 may point the bot. That doesn't show where the bot points now or that Teams works \
                 (the `teams` line checks sense-teams){unknown_too}"
            ),
            format!(
                "find out what that job does before changing anything (one that carries a stable address only needs a label without `teams-tunnel`); if it points the bot, {}",
                order("that job", &on)
            ),
        )
    } else if !unknown.is_empty() {
        let on = unknown.join(", ");
        (
            format!(
                "{not_set}, and launchd on {on} can't be asked whether v1's Teams tunnel job runs \
                 there, so this can't tell what points the bot"
            ),
            format!(
                "check `launchctl list` on {on} for `{V1_TUNNEL}` before changing anything; if it \
                 runs, {}",
                order("that job", &on)
            ),
        )
    } else {
        (
            format!("{not_set}, so nobody can tell whether the bot's address works"),
            format!("to watch Teams from a machine that runs sense-teams, {setup}"),
        )
    };
    Line {
        area: "teams bot".into(),
        ok: false,
        says,
        problem: Some(fix.clone()),
        fix: Some(fix),
        actor: Some("human-choice".into()),
        ..Line::default()
    }
}

/// The `desk` line: whether the agent has Desk's skills, and whether its running daemon serves its
/// desks. Red only when a daemon runs without them; one that isn't up fetches Desk as it starts.
fn macos_line(macos: &Value) -> Option<Line> {
    let red = |says: &str, actor: &str, fix: &str| Line {
        area: "macos".into(),
        ok: false,
        says: says.into(),
        fix: Some(fix.into()),
        actor: Some(actor.into()),
        ..Line::default()
    };
    match macos["full_disk_access"].as_str()? {
        "granted" => Some(Line::green(
            "macos",
            "ouro-v2 can read what Full Disk Access guards",
        )),
        // macOS ties the grant to the release signature, which a build made on this Mac lacks.
        _ if !text(&macos["version"]).starts_with("v2-") => Some(red(
            "ouro-v2 lost Full Disk Access: this build was made on a Mac, so it lacks the signature macOS gave the access to",
            "agent-runnable",
            "install the newest release with `ouro-v2 update --version <v2-tag>`; if this line stays red after that, it says how to give the access again",
        )),
        _ => {
            let kvm = macos["kvm"].as_str();
            let give = ouro_daemon::installation::give_access(
                "Full Disk Access",
                "remove ouro-v2 with - and add it again with + (Cmd-Shift-G takes the path, usually ~/.local/bin/ouro-v2)",
                kvm,
            );
            Some(red(
                "ouro-v2 lost Full Disk Access, so it can't read Messages, Mail or Safari data on this Mac",
                if kvm.is_some() {
                    "agent-runnable"
                } else {
                    "human-required"
                },
                &format!(
                    "if it was turned off on purpose, leave it off and delete state/full-disk-access in the bundle. Otherwise: {give} Then run `ouro-v2 restart`"
                ),
            ))
        }
    }
}

fn desk_line(desk: &Value) -> Option<Line> {
    desk.as_object()?;
    if desk["off"] == json!(true) {
        return Some(Line::green("desk", "off: agent.json has `\"desk\": false`"));
    }
    let red = |says: String, fix: &str| Line {
        area: "desk".into(),
        ok: false,
        says,
        fix: Some(fix.into()),
        actor: Some("agent-runnable".into()),
        ..Line::default()
    };
    let has = format!("Desk {}, {} skills", text(&desk["version"]), desk["skills"]);
    let error = desk["error"].as_str();
    let has = error.map_or(has, |why| {
        format!("{why}; the daemon fetches it when a turn next needs it")
    });
    let Some(servers) = desk["servers"].as_array() else {
        return Some(Line::green("desk", has));
    };
    let name = |s: &Value| text(&s["name"]);
    let desks: Vec<&Value> = servers
        .iter()
        .filter(|s| name(s) == "desk" || name(s).starts_with("desk-"))
        .collect();
    // Desk's browser is served whether or not the agent has a desk.
    if desks.iter().all(|s| name(s) == BROWSER) {
        let says = format!("{has}, but the running daemon started without it");
        return Some(red(says, "run `ouro-v2 restart`"));
    }
    // A server starts with the first turn that offers its tools, so one not started yet is fine.
    if let Some(broken) = desks
        .iter()
        .find(|s| s["connected"] != json!(true) && s["last_error"].is_string())
    {
        let says = format!(
            "`{}` isn't working: {}",
            name(broken),
            text(&broken["last_error"])
        );
        return Some(red(
            says,
            "`ouro-v2 status --json` shows what the server printed",
        ));
    }
    let names: Vec<String> = desks.iter().map(|s| name(s)).collect();
    Some(Line::green(
        "desk",
        format!("{has}, served as {}", names.join(", ")),
    ))
}

/// The last few lines a server's failed start printed, from the redacted file the daemon keeps
/// in `kept` (`<bundle>/state/mcp`), on one line of at most 300 characters. Nothing for a file
/// outside `kept` or one that can't be read.
fn stderr_tail(kept: &std::path::Path, file: &std::path::Path) -> Option<String> {
    let file = file.canonicalize().ok()?;
    if file.parent()? != kept.canonicalize().ok()? {
        return None;
    }
    let text = std::fs::read_to_string(file).ok()?;
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let tail = lines[lines.len().saturating_sub(3)..].join(" | ");
    if tail.is_empty() {
        return None;
    }
    const MAX: usize = 300; // Copilot 2026-12-22: one doctor row stays readable; guess, not measured
    if tail.len() <= MAX {
        return Some(tail);
    }
    let mut cut = tail.len() - MAX;
    while !tail.is_char_boundary(cut) {
        cut += 1;
    }
    Some(format!("…{}", &tail[cut..]))
}

pub(crate) mod moved;

pub(crate) fn is_desk_server(name: &str) -> bool {
    name == "desk" || name.starts_with("desk-")
}

/// Connection health and update health are separate: retaining a good connection doesn't
/// mean the published fix is running, or that the daemon binary needs rolling back.
fn package_line(server: &Value) -> Option<Line> {
    let package = server.get("package")?;
    let name = text(&server["name"]);
    let running = match (server["status"].as_str(), package["running"].as_str()) {
        (Some("connected"), Some(version)) => format!("running {version}"),
        (Some("connected"), None) => "running version unknown".into(),
        _ => "not connected".into(),
    };
    let published = package["published"].as_str().unwrap_or("unknown");
    let mut line = Line::green("mcp", format!("`{name}`: {running}, published {published}"));
    line.unread = package["published"].is_null() || package["running"].is_null();
    let behind = package["behind"] == true;
    match package["mode"].as_str() {
        Some("pinned") => line.says.push_str("; pinned"),
        Some("paused") => line
            .says
            .push_str("; automatic updates paused in agent.json"),
        Some("auto")
            if behind && package["rollback"].is_null() && package["check_error"].is_null() =>
        {
            line.unread = true;
            line.says.push_str(if server["status"] == "configured" {
                "; automatic update waits for its first use"
            } else {
                "; automatic update is next"
            });
        }
        Some("auto") => {}
        _ => {
            line.unread = true;
            line.says
                .push_str("; invalid autoUpdate setting, updates held");
        }
    }
    if let Some(why) = package["rollback"]["why"].as_str() {
        let version = text(&package["rollback"]["version"]);
        line.unread = true;
        line.says.push_str(&format!(
            "; kept the previous version after {version} failed: {why}; retries hourly"
        ));
    }
    if let Some(why) = package["too_new"].as_str() {
        line.unread = true;
        line.says.push_str(&format!("; {why}"));
    }
    if let Some(why) = package["check_error"].as_str() {
        line.unread = true;
        line.says.push_str(&format!("; {why}"));
    }
    Some(line)
}

/// The names of the tool servers this agent has, when `status` doesn't list how they are: no
/// daemon answered, as while one starts, or it couldn't read its own status. What they were red
/// for has not cleared. `configured` leaves out an entry it can't read, which `named` still has.
fn unlisted_servers(status: Option<&Value>, configured: &Value, named: &[String]) -> Option<Value> {
    if status.is_some_and(|s| s["mcp_servers"]["servers"].is_array()) {
        return None;
    }
    let servers = configured["servers"].as_array()?;
    let unread = named
        .iter()
        .filter(|name| servers.iter().all(|s| s["name"] != name.as_str()))
        .map(|name| json!({"name": name}));
    let names: Vec<Value> = servers
        .iter()
        .cloned()
        .chain(unread)
        .filter(|s| s.get("package").is_some() || !is_desk_server(&text(&s["name"])))
        .map(|s| s["name"].clone())
        .collect();
    (!names.is_empty()).then(|| json!({"unlisted": names}))
}

/// The tool servers as the daemon lists them now, and what they say of their sign-ins. The daemon
/// may have restarted since this doctor began, and a server that isn't connected may not be asked,
/// so this also says whether the connected ones changed or restarted meanwhile: then no answer is
/// no good news.
fn ask_sign_ins(
    list: impl Fn() -> Option<Value>,
    ask: impl FnOnce() -> Option<Value>,
) -> Option<(Value, Value, bool)> {
    let connected = |servers: &Value| -> Option<Vec<(String, Value)>> {
        let up = servers.as_array()?.iter();
        Some(
            up.filter(|s| s["status"] == "connected")
                .map(|s| (text(&s["name"]), s["restarts"].clone()))
                .collect(),
        )
    };
    let servers = list()?;
    let before = connected(&servers)?;
    let said = ask()?;
    let changed = list().and_then(|after| connected(&after)) != Some(before);
    Some((servers, said, changed))
}

/// The `mcp` lines for the running daemon's MCP servers other than Desk's, which `desk` covers:
/// one red line per server that isn't running and won't come back on a call, saying when Ouro
/// tries again, and per server that says it is signed out, or one green line. One unread line when
/// the daemon didn't list the agent's servers. None without servers.
fn mcp_lines(mcp: &Value) -> Vec<Line> {
    if let Some(names) = mcp["unlisted"].as_array() {
        let names: Vec<String> = names.iter().map(|n| format!("`{}`", text(n))).collect();
        return vec![Line {
            unread: true,
            ..Line::green(
                "mcp",
                format!(
                    "couldn't check {}: the daemon isn't running, or hasn't said how its tool servers are",
                    names.join(", ")
                ),
            )
        }];
    }
    let Some(servers) = mcp["servers"].as_array() else {
        return Vec::new();
    };
    let servers: Vec<&Value> = servers
        .iter()
        .filter(|s| s.get("package").is_some() || !is_desk_server(&text(&s["name"])))
        .collect();
    if servers.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<Line> = servers
        .iter()
        .filter(|s| s["status"] == "failed")
        .map(|s| {
            let name = text(&s["name"]);
            let mut says = format!("`{name}` isn't running: {}", text(&s["error"]));
            if let Some(after) = s["retry_after_secs"].as_u64() {
                says.push_str(&format!("; Ouro tries it again on the first turn after {after}s"));
            } else if let Some(after) = s["restart_after_secs"].as_u64() {
                says.push_str(&format!("; a call restarts it after {after}s"));
            }
            if let Some(tail) = s["stderr_tail"].as_str() {
                says.push_str(&format!("; it printed: {tail}"));
            }
            let fix = match s["stderr_file"].as_str() {
                Some(file) => format!(
                    "read all it printed in {file}, fix the cause or `mcpServers.{name}` in agent.json, then run `ouro-v2 restart` to try it at once"
                ),
                None => format!(
                    "run the `mcpServers.{name}` command from agent.json by hand to see why it fails, fix it, then run `ouro-v2 restart`"
                ),
            };
            Line {
                area: "mcp".into(),
                ok: false,
                says,
                fix: Some(fix),
                actor: Some("agent-runnable".into()),
                problem: Some(format!("mcp_server_failed:{name}")),
                ..Line::default()
            }
        })
        .collect();
    let connected = servers
        .iter()
        .filter(|s| s["status"] == "connected")
        .count();
    // One that isn't running wasn't asked, so what it was red for has not cleared.
    let asked = mcp.get("sign_ins");
    let unread = asked.is_some_and(|said| {
        said.is_null() || connected < servers.len() || mcp["changed"] == json!(true)
    });
    let mut unsaid = Vec::new();
    for (name, said) in asked.and_then(Value::as_object).into_iter().flatten() {
        let problem = Some(format!("mcp_signed_out:{name}"));
        if said["authenticated"] == false {
            out.push(Line {
                area: "mcp".into(),
                says: format!(
                    "`{name}` is running but signed out, so its tools can't reach the account"
                ),
                fix: Some(format!(
                    "sign it in again with the token or login `mcpServers.{name}` in agent.json uses, from the agent's vault or the Mac it moved from, then run `ouro-v2 restart`"
                )),
                actor: Some("agent-runnable".into()),
                problem,
                ..Line::default()
            });
        } else if let Some(why) = said["error"].as_str() {
            let why = why.lines().next().unwrap_or_default();
            unsaid.push(Line {
                problem,
                unread: true,
                ..Line::green(
                    "mcp",
                    format!("couldn't check whether `{name}` is signed in: {why}"),
                )
            });
        }
    }
    if out.is_empty() {
        let mut says = format!("{connected} of {} servers connected", servers.len());
        let waiting = servers.len() - connected;
        if waiting > 0 {
            says.push_str(&format!(
                "; {waiting} start or restart on the next turn or call that needs them"
            ));
        }
        out.push(Line::green("mcp", says));
    }
    out[0].unread = unread;
    // A server starts with the first turn or call that needs it, so after a restart one that
    // failed is only waiting.
    out[0].untried = servers
        .iter()
        .filter(|s| s["status"] != "connected" && s["status"] != "failed")
        .map(|s| format!("mcp_server_failed:{}", text(&s["name"])))
        .collect();
    out.extend(servers.iter().filter_map(|s| package_line(s)));
    out.extend(unsaid);
    out
}

fn text(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

/// How long a failed turn keeps the `work` line red. After that it is history, which the line
/// still mentions. Slugger and Ouroboros asked for "the last few hours" on 2026-12-22, when a
/// failure 13 hours old still read as a fault; 3 is this lane's reading of that, not measured.
const FAILED_TURN_RED_MS: u64 = 3 * 60 * 60 * 1_000;

/// The area of the heartbeat, and of each habit that can't run, which the agent is told of once.
pub(crate) const HABITS: &str = "habits";

const RUNTIME_CODES: [&str; 7] = [
    "waiting_for_machine",
    "machine_work_unchecked",
    imessage_health::codes::TURN_STUCK,
    imessage_health::codes::TURN_FAILED_RECENTLY,
    imessage_health::codes::OUTBOUND_SEND_UNRESOLVED,
    imessage_health::codes::HABIT_FAILING_REPEATEDLY,
    imessage_health::codes::RUNTIME_STATE_UNREADABLE,
];

/// Lane findings that mean turns can't run on the lane as written.
const LANE_RED_CODES: [&str; 5] = [
    "model_not_offered",
    "lane_missing",
    "provider_model_missing",
    "lane_model_unanswered",
    "lane_model_busy",
];

/// Says so in the finding that no model could be reached when memory pressure is critical too. A
/// Mac that swaps hard can fail to connect, but this run doesn't prove that it did.
fn note_memory(data: &mut Value, memory: &Value) {
    if memory["pressure"] != "critical" {
        return;
    }
    let found = data["diagnostics"].as_array_mut().into_iter().flatten();
    for d in found.filter(|d| d["code"] == NONE_REACHED) {
        d["message"] = json!(format!(
            "{}. Memory pressure here is critical too: look at that as well, though it may not be the cause",
            text(&d["message"])
        ));
    }
}

/// The model a lane finding is about, which stays its problem whichever way it fails. The words
/// alone can't tell two models apart: a line is compared without its numbers.
fn silent_model(d: &Value) -> Option<String> {
    if d["code"] == NONE_REACHED {
        return Some("no model can be reached".into());
    }
    let message = text(&d["message"]);
    let mut quoted = message.split('`').skip(1).step_by(2);
    let model = match d["code"].as_str() {
        Some("lane_model_unanswered" | "lane_model_busy") => {
            quoted.find(|name| name.contains('/')).map(str::to_string)
        }
        // "the `lane` lane's model `model` is not offered by `provider`".
        Some("model_not_offered") => quoted
            .nth(1)
            .zip(quoted.next())
            .map(|(model, provider)| format!("{provider}/{model}")),
        _ => None,
    };
    model.map(|model| format!("{model} can't answer"))
}

pub(crate) fn imessage_week(data: &Value) -> Option<String> {
    let week = &data["self_healing"]["imessage_week"];
    let total = week["of"].as_u64()?;
    let late = week["count"].as_u64()?;
    let handed = week["handed_over"].as_u64()?;
    let after = imessage_health::age_text(week["late_after_ms"].as_u64()?);
    let mut line = if total == 0 {
        if handed == 0 && data["self_healing"]["imessage_probe"].is_null() {
            return None;
        }
        "No local iMessages recorded in the last 7 days".to_string()
    } else {
        format!("Last 7 days: {late} of {total} local iMessages arrived over {after} late")
    };
    if handed > 0 {
        line += &format!("; another Mac handed over {handed} more");
    }
    Some(line)
}

/// `lines` as the JSON report lists them. An update puts the old build back when a line that was
/// green before it is no longer there (`auto_update::restart_one`), so `refusals` and `turns` are
/// here with nothing to say as well. What wasn't read stays out.
pub(crate) fn listed(data: &Value, lines: &[Line]) -> Value {
    let lost = |d: &Value| d["code"] == DATABASE_LOCK_LOST;
    let read = data["diagnostics"]
        .as_array()
        .is_some_and(|found| !found.iter().any(lost));
    let quiet = [
        (read, "refusals", "the model refused no turn lately"),
        (
            read && data["detached_turns"].is_array(),
            "turns",
            "none runs on with nobody waiting for its reply",
        ),
    ];
    let mut listed: Vec<Value> = lines.iter().map(Line::to_json).collect();
    for (read, area, says) in quiet {
        if read && !lines.iter().any(|l| l.area == area) {
            listed.push(Line::green(area, says).to_json());
        }
    }
    Value::Array(listed)
}

/// The area of slow answers on sense `area`.
pub(crate) fn answers_area(area: &str) -> String {
    format!("{area} answers")
}

fn plugin_lines(data: &Value, failed: bool) -> Vec<Line> {
    plugin_health::findings(data, failed, [])
        .into_iter()
        .map(|f| Line {
            area: "bundle".into(),
            ok: f.ok,
            problem: Some(f.problem),
            says: f.says,
            actor: f.fix.map(|_| "agent-runnable".into()),
            fix: f.fix.map(Into::into),
            unread: f.unread,
            ..Line::default()
        })
        .collect()
}

/// The report's lines, read from its JSON alone.
pub(crate) fn lines(data: &Value) -> Vec<Line> {
    let empty = Vec::new();
    let diagnostics = data["diagnostics"].as_array().unwrap_or(&empty);
    let finding = |d: &&Value| matches!(d["severity"].as_str(), Some("warning" | "error"));
    let sense_codes: Vec<&str> = data["senses"]
        .as_array()
        .unwrap_or(&empty)
        .iter()
        .filter_map(|s| s["code"].as_str())
        .collect();
    let mut out = Vec::new();

    // Nothing else was checked but the copies.
    if let Some(lost) = diagnostics.iter().find(|d| d["code"] == DATABASE_LOCK_LOST) {
        out.push(Line::red("database", lost));
        out.extend(crate::copy_inventory::lines(data));
        return out;
    }
    if data["database"]["locked"] == true {
        out.push(Line::green(
            "database",
            format!(
                "the daemon (pid {}) holds its lock",
                data["database"]["pid"]
            ),
        ));
    }

    // A copy with neither piece has not opted in. Plain doctor prints its setup note
    // separately, so an intentional uninstall never becomes a recurring fleet alert.
    if let Some(status) = data["sandbox"].get("windows")
        && (status["profile"] != false || status["entry"] != false)
    {
        let native = &data["sandbox"]["native"];
        let present = |key: &str| {
            if status[key] == true {
                "present"
            } else {
                "missing"
            }
        };
        let ready = status["profile"] == true
            && status["entry"] == true
            && native["guarantees"]
                .as_array()
                .is_some_and(|a| a.iter().any(|g| g == "network denial"));
        let mut says = match status["error"].as_str() {
            Some(e) => {
                format!("could not check the AppContainer profile and bundle access entry: {e}")
            }
            None => format!(
                "AppContainer profile {}, bundle access entry {}",
                present("profile"),
                present("entry")
            ),
        };
        let unread = status["error"].is_string();
        if !ready
            && status["profile"] == true
            && status["entry"] == true
            && let Some(why) = native["missing"][0].as_str()
        {
            says.push_str(&format!("; {why}"));
        }
        let fix = if unread || (status["profile"] == true && status["entry"] == true) {
            "check this account's bundle access and Windows network isolation, then run `ouro-v2 doctor --bundle <path>` again"
        } else {
            "run `ouro-v2 doctor --bundle <path> --windows-shell install` in the account that runs this copy"
        };
        out.push(Line {
            area: "shell".into(),
            says,
            ok: ready,
            unread,
            fix: (!ready).then(|| fix.into()),
            actor: (!ready).then(|| "agent-runnable".into()),
            ..Line::default()
        });
    } else if data["sandbox"].get("windows").is_none()
        && let Some(why) = data["sandbox"]["no_own_shell"].as_str()
    {
        // Not red: nothing the agent or its owner runs here puts it right, and Family turns work.
        out.push(Line::green(
            "shell",
            format!(
                "only in Family turns: this machine can't confine a command ({why}), so every other turn is refused one. Such a turn leaves a step that needs a command with `family_request`. Only a system that can confine commands changes this, for Linux a kernel with Landlock turned on"
            ),
        ));
    }
    for s in data["senses"].as_array().unwrap_or(&empty) {
        let area = text(&s["sense"]);
        // Its own line, there only while it is red: an update that turns a green line red is put
        // back, and how long people waited yesterday says nothing about the new build.
        if s["code"] == SENSE_ANSWERS_SLOW {
            out.push(Line::green(&area, "connected"));
            out.push(Line {
                problem: Some(SENSE_ANSWERS_SLOW.into()),
                ..Line::red(
                    &answers_area(&area),
                    &json!({"message": s["says"],
                    "repair": s["fix"], "actor": s["actor"]}),
                )
            });
            continue;
        }
        out.push(if s["ok"] == json!(true) {
            Line {
                incoming_unproven: matches!(s["incoming"].as_str(), Some("quiet" | "unproven")),
                ..Line::green(&area, text(&s["says"]))
            }
        } else {
            Line {
                area,
                ok: false,
                says: text(&s["says"]),
                fix: s["fix"].as_str().map(str::to_string),
                actor: s["actor"].as_str().map(str::to_string),
                unread: s["unread"] == true,
                about_messages: about_messages(&s["code"], &text(&s["says"])),
                ..Line::default()
            }
        });
    }
    // The sense is on but its `/health` gave no answer, as while it restarts.
    if data["self_healing"]["imessage_probe"]["reachable"] == false {
        for l in out.iter_mut().filter(|l| l.area == "imessage") {
            l.unread = true;
            if l.ok {
                l.says += "; not proven: its `/health` gave no answer, as while it restarts";
            }
        }
    }
    // Quiet proves nothing, so it isn't green; it isn't a fault either, so it isn't red.
    if let Some(quiet) = data["self_healing"]["imessage_probe"]["unproven_for_ms"].as_u64() {
        let unanswered = data["self_healing"]["imessage_probe"]["unanswered_sends"]
            .as_u64()
            .is_some_and(|n| n > 0);
        let ago = imessage_health::age_text(quiet);
        for l in out.iter_mut().filter(|l| l.area == "imessage") {
            l.unread = true;
            if l.ok && unanswered {
                l.says = format!(
                    "{}; not proven yet: a text got no answer in time, and nothing in the last {ago} shows whether it arrived. Look in the chat before sending it again",
                    l.says
                );
            } else if l.ok {
                l.says = format!(
                    "{}; not proven yet: since it last failed or started, {ago} ago, no text has come in and none has a delivery receipt",
                    l.says
                );
            }
        }
    }
    // They came, so nothing is broken now, but one still stuck can't be seen: not green, not red.
    // Its own area, so it hides no change in the sense's own line.
    for d in diagnostics
        .iter()
        .filter(|d| d["code"] == imessage_health::codes::IMESSAGE_ARRIVED_LATE)
    {
        out.push(Line {
            area: "imessage arrivals".into(),
            ok: true,
            says: format!("{}. {}", text(&d["message"]), text(&d["repair"])),
            unread: true,
            ..Line::default()
        });
    }
    for d in diagnostics.iter().filter(finding) {
        if text(&d["code"]).starts_with("imessage_") {
            if d["code"] == imessage_health::codes::IMESSAGE_PUSH_RETRYING {
                out.retain(|l| !l.ok || !matches!(l.area.as_str(), "imessage" | "bluebubbles"));
            }
            // Its count and last error change while it stays the same problem.
            out.push(Line {
                problem: d["code"].as_str().map(str::to_string),
                ..Line::red("imessage", d)
            });
        }
    }
    let mut week = imessage_week(data);
    let push = data["self_healing"]["imessage_probe"]["apple_push"].as_str();
    let unproven = match push {
        Some("quiet") => Some("Apple push is quiet; delivery is unproven"),
        Some("connecting") => Some("Apple push is still connecting"),
        Some("unavailable") => Some("this Mac's Apple push counters are unavailable"),
        _ => None,
    };
    let problem = imessage_health::codes::IMESSAGE_PUSH_RETRYING;
    if let Some(line) = out.iter_mut().find(|l| l.ok && l.area == "imessage") {
        if let Some(reason) = unproven {
            if !line.unread {
                line.problem = Some(problem.into());
            }
            line.unread = true;
            line.says += &format!("; {reason}");
        }
        if let Some(week) = week.take() {
            line.says += &format!(". {week}");
        }
    } else if let Some(reason) = unproven {
        // Another red finding must neither hide this check nor clear a prior push warning.
        out.push(Line {
            unread: true,
            problem: Some(problem.into()),
            ..Line::green("imessage", reason)
        });
    }
    // Keep a red line's words identical to its finding so doctor --fix matches it.
    if let Some(week) = week {
        if let Some(line) = out.iter_mut().find(|l| l.area == "imessage arrivals") {
            line.says += &format!(". {week}");
        } else {
            out.push(Line::green("imessage arrivals", week));
        }
    }

    let lane = |name: &str| {
        let l = &data["lanes"][name];
        format!("{name} {}/{}", text(&l["provider"]), text(&l["model"]))
    };
    // Red only when turns can't run on the lane as written; a lane option that falls back to its
    // default (`lane_option_invalid`) or an old key name is a note to tidy.
    let lane_red: Vec<&Value> = diagnostics
        .iter()
        .filter(finding)
        .filter(|d| {
            let code = text(&d["code"]);
            LANE_RED_CODES.contains(&code.as_str())
                || (d["severity"] == "error"
                    && (code.starts_with("lane_") || code.starts_with("provider_")))
        })
        .collect();
    let says_incomplete = lane_red.iter().any(|d| {
        matches!(
            d["code"].as_str(),
            Some("lane_missing" | "provider_model_missing")
        )
    });
    let incomplete = ["outward", "inner"]
        .into_iter()
        .filter(|l| data["lanes"][l]["complete"] == json!(false))
        .collect::<Vec<_>>();
    // Something to know, not a fault, and most worth knowing while a lane is red.
    out.extend(["outward", "inner"].into_iter().filter_map(|l| {
        let says = data["lanes"][l]["backups_share_sign_in"].as_str()?;
        Some(Line::green("lanes", says))
    }));
    if lane_red.is_empty() && incomplete.is_empty() && data["lanes"].is_object() {
        let probed = data["probe"]["lanes"].as_array().map_or(0, |p| {
            p.iter()
                .map(|l| (text(&l["provider"]), text(&l["model"])))
                .collect::<std::collections::BTreeSet<_>>()
                .len()
        });
        let live = match probed {
            0 => String::new(),
            1 => "; its model answered a live request".to_string(),
            n => format!("; all {n} models in the lanes' chains answered a live request"),
        };
        out.push(Line::green(
            "lanes",
            format!("{}, {}{live}", lane("outward"), lane("inner")),
        ));
    } else {
        out.extend(lane_red.iter().map(|d| Line {
            problem: silent_model(d),
            // It says nothing of each model, so one told earlier hasn't cleared.
            unread: d["code"] == NONE_REACHED,
            ..Line::red("lanes", d)
        }));
        for l in incomplete.into_iter().filter(|_| !says_incomplete) {
            out.push(Line {
                area: "lanes".into(),
                ok: false,
                says: format!("the {l} lane names no provider and model, so turns can't run"),
                fix: Some(format!(
                    "run `ouro-v2 models --use <model> --lane {l} --provider <provider>`"
                )),
                actor: Some("agent-runnable".into()),
                ..Line::default()
            });
        }
    }

    out.extend(desk_line(&data["desk"]));
    out.extend(macos_line(&data["macos"]));
    let kills = data["macos_kills"].as_str();
    out.extend(kills.map(|says| Line::green(crate::launchd_check::MACOS_KILLS, says)));
    out.extend(mcp_lines(&data["mcp"]));
    let custody = |d: &Value| text(&d["code"]).starts_with("custody_");
    out.extend(
        diagnostics
            .iter()
            .filter(finding)
            .filter(|d| custody(d))
            .map(|d| match d["code"].as_str() {
                // An older peer's file dates don't establish either outcome.
                Some("custody_login_password_unverified") => login_line(false),
                Some(LOGIN_REPLACED) => Line {
                    problem: Some(format!(
                        "{LOGIN_AT_BOOT} {}",
                        data["login_keychain_replaced_at"]
                    )),
                    ..Line::red("custody", d)
                },
                _ => Line {
                    problem: crate::doctor_custody::backup_problem(d),
                    ..Line::red("custody", d)
                },
            }),
    );
    if let Some(result) = data["login_keychain"].as_str() {
        out.push(login_line(result == "retained"));
    }
    if let Some(providers) = data["vault_provider_copies"].as_array() {
        for provider in providers.iter().filter_map(Value::as_str) {
            let copy = &data["vault_provider_health"][provider];
            let drift = if copy["token_differs"] == true {
                "; its token differs from the one here"
            } else {
                ""
            };
            let backup = format!("`{provider}` vault backup");
            match copy["status"].as_str() {
                Some("refused") => continue, // Already red, with its repair, above.
                Some("verified") => out.push(Line::green(
                    "custody",
                    format!("{backup} verified: Copilot listed models with it{drift}"),
                )),
                status => {
                    let check = if status == Some("inconclusive") {
                        "the /models check was inconclusive"
                    } else {
                        "provider not tested"
                    };
                    out.push(Line {
                        unread: true,
                        problem: Some(format!("{backup} refused")),
                        fix: (status == Some("inconclusive"))
                            .then(|| "retry `ouro-v2 doctor --probe`".into()),
                        ..Line::green("custody", format!("{backup} present; {check}{drift}"))
                    });
                }
            }
        }
    }
    if data["second_backup_unread"] == true {
        out.push(Line {
            unread: true,
            problem: Some(format!("`{SECOND_COPILOT}` vault backup")),
            ..Line::green(
                "custody",
                "couldn't tell whether the vault holds a second Copilot sign-in",
            )
        });
    }
    if let Some(places) = data["vault_unlock_kept"].as_str() {
        let says = format!("the vault's unlock is in: {places}");
        out.push(Line::green("custody", says));
    }
    out.extend(sign_ins_line(&data["tool_sign_ins"]));
    if data["peers"].is_object() {
        out.push(peers_line(&data["peers"]));
    }
    if data["copies"].is_array() || data["copies"].is_object() {
        out.push(copies_line_in(data));
        let unread = data["copies"]["unread"].is_string();
        let answering = answering_line(&data["copies"]);
        let several = data["copies"].as_array().is_some_and(|c| c.len() > 1);
        if answering.is_none() && (unread || several) {
            // Without it, an open `answering` red would count as fixed.
            let why = if unread {
                "the copies' notes can't be read from here"
            } else {
                "the `copies` line comes first"
            };
            out.push(Line {
                unread: true,
                ..Line::green(
                    ANSWERING,
                    format!("whether two machines could each take over isn't judged: {why}"),
                )
            });
        }
        out.extend(answering);
        let mut senses = data["senses"].as_array().into_iter().flatten();
        if unread && senses.any(|s| s["sense"] == "teams") {
            // Without it, an open `teams bot` red would count as fixed.
            let says =
                "which copy Teams reaches isn't known: the copies' notes can't be read from here";
            out.push(Line {
                unread: true,
                ..Line::green("teams bot", says)
            });
        }
        out.extend(teams_bot_line(&data["copies"]));
    }
    out.extend(crate::copy_inventory::lines(data));
    let remote = data["copies"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["here"] != true && c["stopped"] != true && c["alive"] != true)
        // The `copies` line has it, and a note this late is no reason to stop its copy.
        .filter(|c| !crate::copy_inventory::only_late(c));
    for copy in remote
        .chain(data["silent_copies"].as_array().into_iter().flatten())
        .filter(|c| !crate::copy_inventory::told_of(data, c))
    {
        let machine = if copy["unreadable"] == true {
            text(&copy["machine"])
        } else {
            text(&copy["name"])
        };
        let build = copy["build"].as_str().unwrap_or("build unknown");
        let seen = copy["last_seen_ms"]
            .as_u64()
            .map(ouro_arc::format_iso8601_utc)
            .map(|at| format!(", last heard from {at}"))
            .unwrap_or_default();
        let gone = crate::copy_inventory::note_id(copy)
            .map(|id| {
                format!(". If that machine is gone for good: `ouro-v2 down --confirm-gone {id}`")
            })
            .unwrap_or_default();
        out.push(Line {
            unread: true,
            ..Line::green("quiet copy", format!(
                "{machine} ({build}){seen}: not confirmed stopped. To stop it, run `ouro-v2 doctor` there, then `ouro-v2 down --bundle <path>` there for the intended copy{gone}"
            ))
        });
    }
    out.extend(waiting_line(&data["waiting"]));

    for d in diagnostics
        .iter()
        .filter(|d| d["code"] == imessage_health::codes::TURN_REFUSED)
    {
        out.push(Line::green(
            "refusals",
            format!("{} {}", text(&d["message"]), text(&d["repair"])),
        ));
    }

    for d in diagnostics.iter().filter(|d| d["code"] == VAULT_INSTEAD) {
        out.push(Line::green(
            "credentials",
            format!("{}. {}", text(&d["message"]), text(&d["repair"])),
        ));
    }

    if data["sync"].is_object() {
        out.push(sync_line(&data["sync"]));
    }
    out.extend(crate::doctor_opening::line(&data["opening"]));
    let detached = data["detached_turns"].as_array().unwrap_or(&empty);
    out.extend(detached.iter().map(detached_line));
    let waits = data["credential_waits"].as_array().unwrap_or(&empty);
    out.extend(waits.iter().map(credential_wait_line));
    out.extend(copilot_lines(&data["copilot_sign_ins"]));
    let ends = data["sign_in_ends"].as_array().unwrap_or(&empty);
    out.extend(ends.iter().map(sign_in_end_line));
    out.extend(undated_line(&data["sign_ins_undated"]));

    // A send with no receipt is already red on its sense's line; one problem, one red line.
    let sends_on_a_sense = sense_codes.contains(&"sense_sends_unconfirmed");
    let work: Vec<&Value> = diagnostics
        .iter()
        .filter(finding)
        .filter(|d| RUNTIME_CODES.contains(&d["code"].as_str().unwrap_or_default()))
        .filter(|d| !(sends_on_a_sense && d["code"] == "outbound_send_unresolved"))
        .collect();
    let latest = &data["self_healing"]["failed_turns"]["latest_started_ms"];
    let checked = data["self_healing"]["checked_at_ms"].as_u64();
    let age = checked
        .zip(latest.as_u64())
        .map(|(now, at)| now.saturating_sub(at));
    let history = |d: &&Value| {
        d["code"] == "turn_failed_recently" && age.is_some_and(|ms| ms > FAILED_TURN_RED_MS)
    };
    let (old, work): (Vec<&Value>, Vec<&Value>) = work.into_iter().partition(history);
    if work.is_empty() {
        let old = old.iter().map(|d| format!("; {}", text(&d["message"])));
        out.push(Line::green(
            "work",
            format!("nothing stuck{}", old.collect::<String>()),
        ));
    }
    out.extend(work.iter().map(|d| {
        // The latest failure is the news; its age, and older ones leaving the window, aren't.
        let problem = (d["code"] == "turn_failed_recently" && latest.is_u64())
            .then(|| format!("{TURN_FAILED_AT}{latest}"))
            // One of its watches expiring isn't news.
            .or_else(|| {
                let waiting = d["code"] == "waiting_for_machine";
                let machine = text(&d["message"]).split(": ").next().map(str::to_string);
                machine.filter(|_| waiting)
            });
        Line {
            problem,
            ..Line::red("work", d)
        }
    }));

    // A pause is somebody's choice, so it is said and is no fault.
    if let Some(says) = data["heartbeat"].as_str() {
        out.push(Line::green(HABITS, says));
    }
    let cannot_run = |d: &&Value| d["code"] == HABIT_CANNOT_RUN || d["code"] == HABIT_LATE;
    let cannot = diagnostics.iter().filter(cannot_run);
    out.extend(cannot.map(|d| {
        // Its habit and setting: another bad value there is the same problem.
        let says = text(&d["message"]);
        if d["severity"] == "info" {
            return Line::green(HABITS, says);
        }
        let mut quoted = says.split('`').skip(1).step_by(2);
        let habit = quoted.next().unwrap_or_default();
        let setting = if d["code"] == HABIT_LATE {
            Some("late")
        } else {
            quoted.next().and_then(|line| line.split(':').next())
        };
        Line {
            problem: Some(format!("{habit} {}", setting.unwrap_or_default())),
            ..Line::red(HABITS, d)
        }
    }));

    let guests = data["guest_tasks"].as_array().unwrap_or(&empty);
    if !guests.is_empty() {
        let ids: Vec<String> = guests.iter().map(|id| format!("`{}`", text(id))).collect();
        out.push(Line::green(
            "saved tasks",
            format!(
                "These run in a guest's turn, which can't open the agent's private folders: {}. If one is the agent's own work, have it schedule the task again and cancel the old one",
                ids.join(", ")
            ),
        ));
    }

    // `state/` comes first when it is open, since it is the way to the rest.
    let mut open = diagnostics
        .iter()
        .filter(|d| d["code"] == STATE_PERMISSIONS_LOOSE);
    if let Some(first) = open.next() {
        let mut line = Line::red("privacy", first);
        if let (Some(fix), more @ 1..) = (&mut line.fix, open.count()) {
            fix.push_str(&format!(
                " {more} more open: `{TOOL_NAME} doctor --json` names each."
            ));
        }
        out.push(line);
    }

    let behind_builds = |d: &Value| d["code"] == crate::launchd_check::BEHIND_BUILDS;
    let apple_line = |d: &Value| d["code"] == crate::push_line_check::UNWATCHED;
    let is_other = |d: &&Value| {
        let code = text(&d["code"]);
        !sense_codes.contains(&code.as_str())
            && !plugin_health::plugin_error(d)
            && !custody(d)
            && !code.starts_with("imessage_")
            && !RUNTIME_CODES.contains(&code.as_str())
            && code != "outbound_send_unresolved"
            && code != STATE_PERMISSIONS_LOOSE
            && code != VAULT_INSTEAD
            && !lane_red.iter().any(|l| l["code"] == d["code"])
            && !behind_builds(d)
            && !apple_line(d)
            && !cannot_run(d)
    };
    let errors: Vec<&Value> = diagnostics
        .iter()
        .filter(|d| d["severity"] == "error")
        .filter(is_other)
        .collect();
    let notes = diagnostics
        .iter()
        .filter(|d| d["severity"] == "warning")
        .filter(is_other)
        .count();
    let mut failing: Vec<String> = data["checks"]
        .as_array()
        .unwrap_or(&empty)
        .iter()
        .filter(|c| c["ok"] == json!(false))
        .filter_map(|c| c["check"].as_str())
        .filter(|c| {
            !matches!(
                *c,
                "senses_answering"
                    | "runtime_self_healing"
                    | "habits_can_run"
                    | "machine_work"
                    | "outward_lane_complete"
                    | "inner_lane_complete"
            ) && !c.starts_with("imessage")
        })
        .map(str::to_string)
        .collect();
    // A lane's own line already says what a lane error blocks.
    let blocked = failing.iter().any(|c| c == "no_blocking_diagnostics");
    if blocked && !lane_red.is_empty() {
        failing.retain(|c| c != "no_blocking_diagnostics");
    }
    let plugins = plugin_lines(data, failing.iter().any(|c| c == PLUGIN_CHECK));
    failing.retain(|c| c != PLUGIN_CHECK);
    if errors.is_empty() && failing.is_empty() && plugins.is_empty() && !blocked {
        out.push(Line::green(
            "bundle",
            match notes {
                0 => "loads cleanly".to_string(),
                n => format!("loads; {n} note(s) to tidy (`ouro-v2 doctor --json` lists them)"),
            },
        ));
    }
    out.extend(plugins);
    out.extend(errors.iter().map(|d| Line::red("bundle", d)));
    if errors.is_empty() && !failing.is_empty() {
        out.push(Line {
            area: "bundle".into(),
            ok: false,
            says: format!("failing check(s): {}", failing.join(", ")),
            fix: Some("run `ouro-v2 doctor --json` and repair what its diagnostics name".into()),
            actor: Some("agent-runnable".into()),
            ..Line::default()
        });
    }
    let behind = diagnostics.iter().filter(|d| behind_builds(d));
    out.extend(behind.map(|d| Line::red("priority", d)));
    let unwatched = diagnostics.iter().filter(|d| apple_line(d));
    let problem = Some(crate::push_line_check::UNWATCHED.to_string());
    out.extend(unwatched.map(|d| Line {
        problem: problem.clone(),
        ..Line::red(crate::push_line_check::AREA, d)
    }));
    if let Some(why) = data["apple_line"]["unread"].as_str() {
        let says = format!("couldn't check the job that finds a dead line to Apple: {why}");
        out.push(Line {
            unread: true,
            problem,
            ..Line::green(crate::push_line_check::AREA, says)
        });
    }
    if data["memory"].is_object() {
        out.push(crate::memory::line(&data["memory"]));
    }
    let build = &data["build"];
    if build.is_object() {
        out.push(Line {
            area: "build".into(),
            ok: build["ok"] != json!(false),
            says: text(&build["says"]),
            fix: build["fix"].as_str().map(str::to_string),
            actor: build["actor"].as_str().map(str::to_string),
            // Main moving on changes the commit counts, not what is wrong.
            problem: build["fix"]
                .as_str()
                .map(ouro_daemon::senses::peers::steady),
            unread: build["unread"] == true,
            ..Line::default()
        });
    }
    for (area, key) in [
        ("tools", "tools"),
        ("whereabouts", "whereabouts"),
        ("read_chat", "read_chat"),
        (crate::doctor_bluebubbles::AREA, "bluebubbles_fixes"),
        ("events", "events"),
        ("update", "auto_update"),
        (crate::ouro_update::AREA, "auto_update_ouro"),
    ] {
        let update = &data[key];
        if update.is_object() {
            let reports = if area == "events" {
                ouro_daemon::senses::events::doctor_lines(update)
            } else {
                vec![update.clone()]
            };
            for update in reports {
                out.push(Line {
                    area: area.into(),
                    ok: update["ok"] != json!(false),
                    says: text(&update["says"]),
                    fix: update["fix"].as_str().map(str::to_string),
                    actor: update["actor"].as_str().map(str::to_string),
                    problem: update["problem"].as_str().map(str::to_string),
                    unread: update["unread"] == true,
                    ..Line::default()
                });
            }
        }
    }
    // One copy is normal for somebody's first agent and stops nothing, so what does comes first.
    let one_copy = Some(ouro_daemon::heart::copies::COPIES_TOO_FEW);
    if let Some(copies) = out
        .iter()
        .position(|l| l.area == "copies" && l.problem.as_deref() == one_copy)
        && let Some(last) = out.iter().rposition(|l| !l.ok)
    {
        out[copies..=last].rotate_left(1);
    }
    for line in out.iter_mut().filter(|l| !l.ok) {
        line.settles = crate::passing_reds::settles(line, data);
    }
    out
}

/// `all green`, `N red` or, when nothing is red, `N unproven`.
pub(crate) fn headline(lines: &[Line]) -> String {
    let red = lines.iter().filter(|l| !l.ok).count();
    let unproven = lines.iter().filter(|l| l.unproven()).count();
    match (red, unproven) {
        (0, 0) => "all green".into(),
        (0, n) => format!("nothing red, {n} unproven"),
        (n, _) => format!("{n} red"),
    }
}

/// `agent: ` and its [`headline`], then one line per [`Line`]:
/// `agent  area  green|red  says[. Fix (actor): fix]`, the columns padded to line up.
pub(crate) fn render(agent: &str, lines: &[Line]) -> Vec<String> {
    let head = format!("{agent}: {}", headline(lines));
    let width = lines.iter().map(|l| l.area.len()).max().unwrap_or(0);
    let mut out = vec![head];
    out.extend(lines.iter().map(|l| format!("  {}", row(l, width))));
    out
}

/// One line's text: `area  green|red|unproven  says[. Fix (actor): fix]`, the area padded to `width`.
pub(crate) fn row(l: &Line, width: usize) -> String {
    let mut row = format!(
        "{:<width$}  {:<5}  {}",
        l.area,
        match (l.ok, l.unproven()) {
            (true, false) => "green",
            (true, true) => "unproven",
            (false, _) => "red",
        },
        l.says.trim_end_matches('.')
    );
    if let Some(fix) = &l.fix {
        let actor = l.actor.as_deref().unwrap_or("agent-runnable");
        row.push_str(&format!(". Fix ({actor}): {fix}"));
    }
    row.push_str(&l.owner_note());
    row
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_machine_that_cannot_confine_a_command_is_named_and_not_red() {
        let why = "landlock: the kernel reports no usable ABI (not supported)";
        let found = lines(&json!({"sandbox": {"os": "linux", "no_own_shell": why}}));
        let shell = found.iter().find(|l| l.area == "shell").unwrap();
        assert!(
            shell.ok && shell.fix.is_none() && !shell.unproven(),
            "{shell:?}"
        );
        assert!(shell.says.starts_with("only in Family turns"), "{shell:?}");
        assert!(shell.says.contains(why) && shell.says.contains("`family_request`"));

        // A machine that can, and a copy on Windows, which has its own words.
        for quiet in [
            json!({"os": "linux", "no_own_shell": null}),
            json!({"os": "windows", "no_own_shell": "x", "windows": {"profile": false, "entry": false}}),
        ] {
            let found = lines(&json!({"sandbox": quiet}));
            assert!(found.iter().all(|l| l.area != "shell"), "{found:?}");
        }
    }

    #[test]
    fn health_only_status_keeps_urgent_recovery_only_for_a_matching_install() {
        use crate::auto_update::{Failure, State, line};
        use crate::launchd_check::UpdateJob;

        let state = State {
            failed: Some(Failure {
                tag: "v2-2.0.3".into(),
                on: "v2-2.0.2".into(),
                from: "v2-2.0.1".into(),
                ..Failure::default()
            }),
            ..State::default()
        };
        let health = json!({"ok": true, "senses": {}});
        let read = |job, status: &Value| {
            let tag = installed_tag(false, job, Some(status), || Some("v2-2.0.2".into()));
            line(false, job, tag.as_deref(), &state, None)
        };
        let red = read(UpdateJob::Loaded, &health);
        assert!(!red.ok);
        let fix = red.fix.unwrap();
        assert!(
            fix.contains("update --version v2-2.0.1") && fix.contains("wait 7 days"),
            "{fix}"
        );
        assert!(read(UpdateJob::Mismatch, &health).unread);
        assert!(read(UpdateJob::Loaded, &json!({"installed_build_unknown":true})).unread);
    }

    #[test]
    fn a_plugin_the_running_daemon_has_is_not_red_while_an_update_waits_to_restart_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ada.ouro");
        std::fs::create_dir(&root).unwrap();
        let config = json!({"name": "ada", "desk": false, "plugins": ["people-skills", "wit"]});
        std::fs::write(root.join("agent.json"), config.to_string()).unwrap();
        // The installed release pins a Desk commit this machine has no plugins from yet.
        let home = dir.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let installed = Daemon::open(&root).unwrap().with_desk(Some(home));
        let update = crate::auto_update::Restarting {
            tag: "v2-2.0.24".into(),
            commit: "new".into(),
            from: "old".into(),
            at_ms: 1,
            pid: 42,
            back: false,
            ..Default::default()
        };
        let status = |engine: &str, plugins: Value| {
            json!({
                "engine": {"commit": engine},
                "installed_engine": {"commit": "new"},
                "plugins": plugins,
            })
        };
        // The plugins doctor calls red, and whether its check of them passed.
        let red = |status: Option<&Value>, update| {
            let data = bundle_report(&installed, status, update);
            let found = data["diagnostics"].as_array().unwrap().iter();
            let found = found.filter(|d| d["code"] == "plugin_not_loaded");
            let said: Vec<_> = found.map(|d| d["message"].to_string()).collect();
            let names = ["people-skills", "wit"].into_iter();
            let names: Vec<_> = names
                .filter(|n| said.iter().any(|s| s.contains(&format!("`{n}`"))))
                .collect();
            let checks = data["checks"].as_array().unwrap();
            let check = checks
                .iter()
                .find(|c| c["check"] == "plugins_and_skills_valid");
            assert_eq!(check.unwrap()["ok"], names.is_empty(), "{data}");
            let listed = data["plugin_diagnostics"].as_array().unwrap();
            assert_eq!(listed.len(), names.len(), "{data}");
            names
        };
        let both = json!(["people-skills", "wit"]);
        let none: [&str; 0] = [];

        assert_eq!(red(Some(&status("old", both.clone())), Some(&update)), none);
        // One the running daemon lacks is missing now.
        let one = status("old", json!(["people-skills"]));
        assert_eq!(red(Some(&one), Some(&update)), ["wit"]);
        // So is every one with no update under way, after its restart, with no daemon running, or
        // when the daemon is too old to say what it has.
        let named = ["people-skills", "wit"];
        assert_eq!(red(Some(&status("old", both.clone())), None), named);
        assert_eq!(
            red(Some(&status("new", both.clone())), Some(&update)),
            named
        );
        assert_eq!(red(None, Some(&update)), named);
        assert_eq!(red(Some(&status("old", Value::Null)), Some(&update)), named);
        // Someone installed another build since the job did.
        let mut other = status("old", both);
        other["installed_engine"]["commit"] = json!("other");
        assert_eq!(red(Some(&other), Some(&update)), named);
    }

    fn slugger_vault() -> ouro_mind::VaultCoordinates {
        ouro_mind::VaultCoordinates {
            server_url: Some("https://vault.ouro.bot/".into()),
            email: Some("slugger@ouro.bot".into()),
            ..Default::default()
        }
    }

    fn vault_unlock_custody(
        agent: &str,
        vault: &ouro_mind::VaultCoordinates,
        home: Option<&std::path::Path>,
        bundle: &std::path::Path,
        keychain_has: &dyn Fn(&str) -> bool,
    ) -> Option<Diagnostic> {
        UnlockKept::find(vault, home, bundle, keychain_has)?.custody(agent, bundle)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_failed_ouro_update_is_red_only_in_the_home_it_failed_in() {
        let home = |ok: bool| {
            let home = tempfile::tempdir().unwrap();
            let root = home.path().join("AgentBundles/me.ouro");
            std::fs::create_dir_all(root.join("psyche")).unwrap();
            std::fs::create_dir_all(home.path().join(".ouro-cli/bin")).unwrap();
            let write = |file: &str, text: String| {
                std::fs::write(home.path().join(file), text).unwrap();
            };
            let lane = json!({"provider": "synthetic", "model": "m"});
            let agent = json!({"name": "me", "outward": lane, "inner": lane});
            write("AgentBundles/me.ouro/agent.json", agent.to_string());
            write("AgentBundles/me.ouro/psyche/SOUL.md", "hi".into());
            let meta = json!({"engine": "rust-v2"});
            write("AgentBundles/me.ouro/bundle-meta.json", meta.to_string());
            write(".ouro-cli/bin/ouro", String::new());
            let kept = crate::ouro_update::Kept {
                at_ms: ouro_core::Clock::now_ms(&ouro_core::SystemClock),
                ok,
                says: "npm said so".into(),
                ..Default::default()
            };
            let kept = serde_json::to_string(&kept).unwrap();
            write(".ouro-cli/auto-update-ouro.json", kept);
            home
        };
        let (failed, fine) = (home(false), home(true));
        let daemon = Daemon::open(failed.path().join("AgentBundles/me.ouro")).unwrap();
        let read = |home: &Path| {
            let mut data = json!({"ok": true});
            let no_job = |_: &str, _: &[&str]| Err("no such job".to_string());
            add_updates(
                &daemon,
                Some(home),
                None,
                crate::launchd_check::UpdateJob::Missing,
                &no_job,
                &mut data,
            );
            assert_eq!(data["auto_update"]["unread"], true);
            assert!(
                data["auto_update"]["says"]
                    .as_str()
                    .unwrap()
                    .contains("no LaunchAgent plist")
            );
            (data["ok"].clone(), data["auto_update_ouro"]["ok"].clone())
        };
        assert_eq!(read(failed.path()), (json!(false), json!(false)));
        assert_eq!(read(fine.path()), (json!(true), json!(true)));
    }

    #[test]
    fn an_update_that_drops_our_bluebubbles_fixes_is_one_red_line_until_they_are_back() {
        let home = tempfile::tempdir().unwrap();
        let app = home.path().join("BlueBubbles.app");
        let helper = app.join("Contents/Resources/appResources/private-api/macos11");
        std::fs::create_dir_all(&helper).unwrap();
        let read = |bytes: &str, sense: &str| {
            std::fs::write(helper.join("BlueBubblesHelper.dylib"), bytes).unwrap();
            let mut data = json!({"ok": true, "senses": [{"sense": sense, "ok": true}]});
            add_bluebubbles_fixes(Some(home.path()), &app, str::to_string, &mut data);
            let mut found = lines(&data);
            found.retain(|l| l.area == "bluebubbles fixes");
            assert!(found.len() < 2);
            (data["ok"] == true, found.pop())
        };
        assert!(matches!(read("stock", "imessage"), (true, None)));

        let folder = home
            .path()
            .join("Library/Application Support/ouro-bluebubbles");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("install.log"), "macOS refused the change\n").unwrap();
        let (ok, line) = read("stock", "imessage");
        let line = line.unwrap();
        assert!(!ok && !line.ok && line.problem.is_some());
        assert!(line.says.ends_with("macOS refused the change"));
        assert!(line.fix.is_some() && line.actor.as_deref() == Some("agent-runnable"));
        let (ok, line) = read("ouro-helper: made up", "imessage");
        assert!(ok && line.unwrap().ok);
        assert!(matches!(read("stock", "mail"), (true, None)));
    }

    #[test]
    fn a_healthy_vault_unlock_and_the_listed_sign_ins_are_shown_too() {
        let home = tempfile::tempdir().unwrap();
        let bundle = home.path().join("slugger.ouro");
        let write = |path: std::path::PathBuf| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "{}").unwrap();
        };
        let places = || {
            let (vault, home) = (slugger_vault(), Some(home.path()));
            let kept = UnlockKept::find(&vault, home, &bundle, &|_| true).unwrap();
            assert!(kept.custody("slugger", &bundle).is_none());
            kept.places()
        };
        write(bundle.join("vault/escrow/ouroboros.json"));
        assert_eq!(
            places(),
            "the login keychain, a buddy's copy. No second copy on this machine, so a replaced keychain locks the vault"
        );
        let sealed = ".ouro-cli/vault-unlock-sealed/926cba6a5e57866ac1a0e25f.sealed";
        write(home.path().join(sealed));
        assert_eq!(
            places(),
            "the login keychain, a file encrypted to this machine, a buddy's copy"
        );

        let mut data = data();
        data["vault_unlock_kept"] = json!(places());
        data["tool_sign_ins"] =
            json!({"kept": ["gh (ada)"], "signed_out": [], "never_found": ["typo"]});
        let said: Vec<_> = lines(&data)
            .into_iter()
            .filter(|line| line.area == "custody")
            .inspect(|line| assert!(line.ok))
            .map(|line| line.says)
            .collect();
        assert_eq!(said[0], format!("the vault's unlock is in: {}", places()));
        assert_eq!(
            said[1],
            "tools' sign-ins: copies in the agent's vault: gh (ada); never found on this Mac, so another Mac's or a wrong name: typo"
        );
    }

    #[test]
    fn a_vault_unlock_kept_only_in_the_login_keychain_is_red_and_names_the_secret() {
        let home = tempfile::tempdir().unwrap();
        let asked = std::cell::RefCell::new(Vec::new());
        let keychain = |account: &str| {
            asked.borrow_mut().push(account.to_string());
            true
        };
        let found = vault_unlock_custody(
            "slugger",
            &slugger_vault(),
            Some(home.path()),
            &home.path().join("my slugger.ouro"),
            &keychain,
        )
        .unwrap();
        assert_eq!(found.code, "custody_vault_unlock_single_keychain");
        assert!(
            found.message.starts_with(
                "Slugger's Ouro vault unlock (slugger@ouro.bot at https://vault.ouro.bot)"
            ),
            "{}",
            found.message
        );
        assert!(!found.message.contains("Mac password") && !found.repair.contains("Mac password"));
        assert!(found.repair.contains("ouro-v2 doctor --probe"));
        assert!(found.repair.contains(&format!(
            "ouro vault escrow --agent {}",
            shell_word("my slugger")
        )));
        assert_eq!(
            *asked.borrow(),
            vec!["https://vault.ouro.bot:slugger@ouro.bot".to_string()]
        );
    }

    #[test]
    fn a_vault_unlock_with_a_sealed_copy_is_still_red_until_a_copy_is_off_the_machine() {
        let home = tempfile::tempdir().unwrap();
        let bundle = home.path().join("slugger.ouro");
        // The name `ouro vault unlock` gives the sealed file: sha256("https://vault.ouro.bot:slugger@ouro.bot")[..24].
        let sealed = home.path().join(".ouro-cli/vault-unlock-sealed");
        std::fs::create_dir_all(&sealed).unwrap();
        std::fs::write(sealed.join("926cba6a5e57866ac1a0e25f.sealed"), "{}").unwrap();
        let found = vault_unlock_custody(
            "slugger",
            &slugger_vault(),
            Some(home.path()),
            &bundle,
            &|_| true,
        )
        .unwrap();
        assert_eq!(found.code, "custody_vault_unlock_not_escrowed");
        assert!(found.repair.contains("ouro vault escrow --agent slugger"));

        let escrow = bundle.join("vault/escrow");
        std::fs::create_dir_all(&escrow).unwrap();
        std::fs::write(escrow.join("ouroboros.json"), "{}").unwrap();
        let earlier = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(escrow.join("ouroboros.json"))
            .unwrap()
            .set_modified(earlier)
            .unwrap();
        let stale = vault_unlock_custody(
            "slugger",
            &slugger_vault(),
            Some(home.path()),
            &bundle,
            &|_| false,
        )
        .unwrap();
        assert_eq!(stale.code, "custody_vault_unlock_escrow_stale");
        assert!(stale.repair.contains("ouro vault escrow --agent slugger"));

        // With the unlock in the keychain, the newer file is only the copy v2 made of it.
        assert!(
            vault_unlock_custody(
                "slugger",
                &slugger_vault(),
                Some(home.path()),
                &bundle,
                &|_| true
            )
            .is_none()
        );

        std::fs::write(escrow.join("ouroboros.json"), "{}").unwrap();
        assert!(
            vault_unlock_custody(
                "slugger",
                &slugger_vault(),
                Some(home.path()),
                &bundle,
                &|_| false
            )
            .is_none()
        );
    }

    #[test]
    fn no_vault_or_no_local_unlock_says_nothing_here() {
        let home = tempfile::tempdir().unwrap();
        let bundle = tempfile::tempdir().unwrap();
        let none = ouro_mind::VaultCoordinates::default();
        assert!(
            vault_unlock_custody("slugger", &none, Some(home.path()), bundle.path(), &|_| {
                true
            })
            .is_none()
        );
        assert!(
            vault_unlock_custody(
                "slugger",
                &slugger_vault(),
                Some(home.path()),
                bundle.path(),
                &|_| false
            )
            .is_none()
        );
    }

    #[test]
    fn a_vault_credential_used_instead_of_an_unread_one_is_said_and_turns_nothing_red() {
        for (only_maybe, severity) in [(true, "info"), (false, "warning")] {
            let mut data = data();
            let before = lines(&data);
            let v = ouro_daemon::VaultInstead {
                provider: "anthropic".into(),
                why: "the keyring is locked and holds one".into(),
                only_maybe,
            };
            let found = vault_instead_finding(Path::new("/b/ada.ouro"), &v);
            crate::doctor_fix::add_findings(&mut data, &[found]);
            let last = data["diagnostics"].as_array().unwrap().last().unwrap();
            assert_eq!(last["severity"], severity);
            let after = lines(&data);
            assert_eq!(after.len(), before.len() + 1);
            let red = |all: &[Line]| all.iter().filter(|l| !l.ok).count();
            assert_eq!(red(&after), red(&before));
            let said = after.iter().find(|l| l.area == "credentials").unwrap();
            for part in ["`anthropic`", "locked", "--from-vault --replace", "restart"] {
                assert!(said.says.contains(part), "{part}: {}", said.says);
            }
        }
    }

    fn data() -> Value {
        json!({
            "senses": [
                {"sense": "a2a", "ok": true, "says": "connected; last reply 2 min ago"},
                {"sense": "teams", "ok": false, "code": "sense_message_unanswered",
                 "says": "the latest message came in 16 min ago and has no reply; its turn is still running",
                 "fix": "read the turn", "actor": "agent-runnable"},
            ],
            "lanes": {
                "outward": {"provider": "github-copilot", "model": "claude-opus-5.5", "complete": true},
                "inner": {"provider": "github-copilot", "model": "claude-opus-5.5", "complete": true},
            },
            "checks": [{"check": "bundle_loads", "ok": true}, {"check": "senses_answering", "ok": false}],
            "diagnostics": [
                {"severity": "warning", "code": "sense_message_unanswered", "message": "teams: x", "actor": "agent-runnable", "repair": "r"},
                {"severity": "warning", "code": "agent_json_key_unread", "message": "m", "actor": "agent-runnable", "repair": "r"},
                {"severity": "info", "code": "skill_note", "message": "m", "actor": "agent-runnable", "repair": ""},
            ],
        })
    }

    #[test]
    fn a_habit_that_cannot_run_is_one_red_line_and_the_heartbeat_is_said() {
        let mut data = data();
        data["heartbeat"] = json!("the heartbeat is paused");
        data["checks"] = json!([{"check": "habits_can_run", "ok": false}]);
        data["diagnostics"] = json!([{"severity": "error", "code": HABIT_CANNOT_RUN,
            "message": "the habit `q1-standup` isn't running as written: `trust: famly` isn't a trust level", "actor": "agent-runnable",
            "repair": "change line 3 of habits/standup.md"}]);
        let lines = lines(&data);
        let red: Vec<&Line> = lines
            .iter()
            .filter(|l| !l.ok && l.area != "teams")
            .collect();
        assert_eq!(red.len(), 1, "{red:?}");
        assert_eq!(red[0].area, HABITS);
        assert_eq!(red[0].problem.as_deref(), Some("q1-standup trust"));
        assert_eq!(
            red[0].fix.as_deref(),
            Some("change line 3 of habits/standup.md")
        );
        let beat = lines.iter().find(|l| l.ok && l.area == HABITS).unwrap();
        assert_eq!(beat.says, "the heartbeat is paused");
    }

    #[test]
    fn late_habits_are_red_and_keep_their_own_identity_as_they_get_later() {
        let mut data = data();
        data["checks"] = json!([{"check": "habits_can_run", "ok": false}]);
        let red = |data: &Value| {
            lines(data)
                .into_iter()
                .filter(|l| l.area == HABITS && !l.ok)
                .collect::<Vec<_>>()
        };
        let diagnostic = |id: &str, minutes: u64| {
            json!({
                "severity": "error", "code": HABIT_LATE, "actor": "agent-runnable",
                "message": format!("the habit `{id}` is {minutes} min late, and has not started: waiting for scheduler dispatch"),
                "repair": "read `ouro-v2 status --json`"
            })
        };
        data["diagnostics"] = json!([diagnostic("heartbeat", 60), diagnostic("standup", 30)]);
        let first = red(&data);
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].problem.as_deref(), Some("heartbeat late"));
        assert_eq!(first[1].problem.as_deref(), Some("standup late"));
        assert!(first[0].says.contains("60 min late"));
        assert_eq!(
            first[0].fix.as_deref(),
            Some("read `ouro-v2 status --json`")
        );
        data["diagnostics"] = json!([diagnostic("heartbeat", 90), diagnostic("standup", 60)]);
        let later = red(&data);
        assert_eq!(later[0].problem, first[0].problem);
        assert_eq!(later[1].problem, first[1].problem);
        // One that waits on purpose is said, and turns nothing red.
        data["checks"] = json!([{"check": "habits_can_run", "ok": true}]);
        data["diagnostics"][0]["severity"] = json!("info");
        data["diagnostics"][1]["severity"] = json!("info");
        assert!(red(&data).is_empty());
        assert!(lines(&data).iter().any(|l| l.says.contains("90 min late")));
    }

    #[test]
    fn saved_tasks_that_run_as_a_guests_are_named_and_not_a_fault() {
        let about = |data: &Value| lines(data).into_iter().find(|l| l.area == "saved tasks");
        let mut data = data();
        assert!(about(&data).is_none());
        data["guest_tasks"] = json!(["task-1", "task-2"]);
        let line = about(&data).unwrap();
        assert!(
            line.ok && line.says.contains("`task-1`, `task-2`"),
            "{}",
            line.says
        );
        assert!(
            line.says.contains("schedule the task again and cancel"),
            "{}",
            line.says
        );
    }

    #[test]
    fn the_stderr_tail_is_the_last_lines_of_the_kept_file_and_nothing_outside_it() {
        let dir = tempfile::tempdir().unwrap();
        let kept = dir.path().join("state").join("mcp");
        std::fs::create_dir_all(&kept).unwrap();
        let file = kept.join("friends.stderr");
        std::fs::write(&file, "one\n\ntwo\nthree\nfour\n").unwrap();
        assert_eq!(
            stderr_tail(&kept, &file).as_deref(),
            Some("two | three | four")
        );

        std::fs::write(&file, format!("{}é\n", "x".repeat(400))).unwrap();
        let long = stderr_tail(&kept, &file).unwrap();
        assert!(long.starts_with('…') && long.ends_with('é'), "{long}");
        assert!(long.len() <= 300 + '…'.len_utf8(), "{}", long.len());

        std::fs::write(&file, "\n  \n").unwrap();
        assert_eq!(stderr_tail(&kept, &file), None, "nothing printed");
        assert_eq!(stderr_tail(&kept, &kept.join("gone.stderr")), None);
        let outside = dir.path().join("agent.json");
        std::fs::write(&outside, "secret").unwrap();
        assert_eq!(stderr_tail(&kept, &outside), None, "only the kept files");
    }

    /// An `npx` in `root` that starts a stand-in for whichever Friends release it is given.
    #[cfg(unix)]
    fn fake_friends(root: &std::path::Path) {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let npx = root.join("npx");
        // The real Friends handshake reports 0.1.0 even on alpha.58. Ask the tool
        // separately which release is serving the call, not just what Doctor claims.
        fs::write(
            &npx,
            r#"#!/usr/bin/python3 -ISB
import json, os, sys, time
def hold(name):
    if os.path.exists('hold-' + name): open('held-' + name, 'w').close()
    while os.path.exists('hold-' + name): time.sleep(0.01)
assert sys.argv[1] == '-y' and sys.argv[3:] == ['--dir', 'friends']
version = sys.argv[2].split('@')[-1]
with open('starts', 'a') as log: print(version, file=log)
if version.endswith('.59'):
    print('private diagnostic', file=sys.stderr)
    sys.exit(3)
hold(version)
for line in sys.stdin:
    req = json.loads(line)
    if 'id' not in req: continue
    if req.get('params', {}).get('arguments', {}).get('stop'): sys.exit(4)
    if req['method'] == 'tools/call': hold('call')
    result = {
        'initialize': {'protocolVersion': '2024-11-05', 'capabilities': {'tools': {}},
            'serverInfo': {'name': 'friends-mcp-server', 'version': '0.1.0'}},
        'tools/list': {'tools': [{'name': 'release', 'inputSchema': {'type': 'object'}}]},
        'tools/call': {'content': [{'type': 'text', 'text': version}]},
    }[req['method']]
    print(json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': result}), flush=True)
"#,
        )
        .unwrap();
        fs::set_permissions(&npx, fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// A daemon that asks the made-up npm on `port`. Its servers get an hour to start, so that a
    /// busy Mac, where the first start took over 15 seconds, can't end one (#4560).
    #[cfg(unix)]
    fn open_with_npm(root: &std::path::Path, port: u16) -> Daemon {
        let mut daemon = Daemon::open(root).unwrap();
        let servers = daemon.mcp_tools_mut().unwrap();
        servers.set_timeout(std::time::Duration::from_secs(3600));
        servers.registry_on_loopback(port);
        daemon
    }

    /// A made-up npm on this machine. A Friends release ending in `.62` or `.64` needs a newer
    /// Ouro. With no latest release it answers nothing useful.
    #[cfg(unix)]
    struct FakeNpm(std::sync::Arc<tiny_http::Server>);

    #[cfg(unix)]
    impl FakeNpm {
        fn new(latest: &str) -> Self {
            let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
            let (npm, latest) = (std::sync::Arc::clone(&server), latest.to_string());
            std::thread::spawn(move || {
                for request in npm.incoming_requests() {
                    if latest.is_empty() {
                        request.respond(tiny_http::Response::empty(503)).unwrap();
                        continue;
                    }
                    let asked = request.url().strip_prefix("/@ouro.bot%2ffriends/").unwrap();
                    let version = match asked {
                        "latest" => latest.clone(),
                        exact => exact.to_string(),
                    };
                    let needs = if version.ends_with(".62") || version.ends_with(".64") {
                        ">=99.0.0"
                    } else {
                        ">=0.0.0"
                    };
                    let release = json!({"name":"@ouro.bot/friends", "version":version, "engines":{"ouro-v2":needs}});
                    let answer = tiny_http::Response::from_string(release.to_string());
                    request.respond(answer).unwrap();
                }
            });
            Self(server)
        }

        fn port(&self) -> u16 {
            self.0.server_addr().to_ip().unwrap().port()
        }
    }

    #[cfg(unix)]
    impl Drop for FakeNpm {
        fn drop(&mut self) {
            self.0.unblock();
        }
    }

    /// Something the stand-in Friends stops at until it is let go: `call`, or a release's start.
    #[cfg(unix)]
    struct Held(std::path::PathBuf, std::path::PathBuf);

    #[cfg(unix)]
    impl Held {
        fn new(root: &std::path::Path, what: &str) -> Self {
            let held = Self(
                root.join(format!("hold-{what}")),
                root.join(format!("held-{what}")),
            );
            std::fs::write(&held.0, "").unwrap();
            held
        }

        fn reached(&self) {
            until(|| self.1.exists());
        }

        fn let_go(&self) {
            std::fs::remove_file(&self.0).unwrap();
        }
    }

    /// So that a check that fails doesn't leave what it held waiting for ever.
    #[cfg(unix)]
    impl Drop for Held {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[cfg(unix)]
    fn until(happened: impl Fn() -> bool) {
        let asked = std::time::Instant::now();
        while !happened() {
            assert!(asked.elapsed() < std::time::Duration::from_secs(120));
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// An agent whose stand-in Friends runs alpha.57, asking the made-up npm on `port`.
    #[cfg(unix)]
    fn runs_friends(root: &std::path::Path, port: u16) -> Daemon {
        std::fs::create_dir_all(root.join("psyche")).unwrap();
        std::fs::write(root.join("psyche/SOUL.md"), "Keep promises.").unwrap();
        fake_friends(root);
        let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
        let friends = json!({"command":"npx", "args":["-y","@ouro.bot/friends@0.1.0-alpha.57","--dir","friends"], "env":{"PATH":root}});
        let config = json!({"name":"ada","outward":lane,"inner":lane,"desk":false,"mcpServers":{"friends":friends}});
        std::fs::write(root.join("agent.json"), config.to_string()).unwrap();
        let daemon = open_with_npm(root, port);
        daemon.mcp_tools().ensure_connected();
        daemon
    }

    #[cfg(unix)]
    fn friends_now(daemon: &Daemon) -> Value {
        daemon.mcp_tools().status_snapshot()["servers"][0].clone()
    }

    /// A model that answers once it is let go.
    #[cfg(unix)]
    struct Thinking(std::sync::Mutex<std::sync::mpsc::Receiver<()>>);

    #[cfg(unix)]
    impl ouro_core::ModelExecutor for Thinking {
        fn complete(
            &self,
            _: &ouro_core::ModelRequest,
            _: &ouro_core::CancelToken,
        ) -> Result<ouro_core::ModelStream, ouro_core::ModelError> {
            let _ = self.0.lock().unwrap().recv();
            let said = ouro_core::ModelEvent::TextDelta("Done.".into());
            Ok(Box::new(std::iter::once(Ok(said))))
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_release_goes_in_while_a_turn_that_is_not_calling_it_runs() {
        use ouro_daemon::{BackgroundScheduler, SchedulerConfig, SyntheticModel, TurnRequest};
        use std::sync::{Arc, Mutex, mpsc};

        let dir = tempfile::tempdir().unwrap();
        let npm = FakeNpm::new("0.1.0-alpha.58");
        let daemon = Arc::new(runs_friends(&dir.path().join("ada.ouro"), npm.port()));
        let scheduler = BackgroundScheduler::new(
            Arc::clone(&daemon),
            Arc::new(SyntheticModel),
            SchedulerConfig::default(),
        );
        let (answer, thinking) = mpsc::channel();
        let model = Thinking(Mutex::new(thinking));
        std::thread::scope(|threads| {
            // Gone when a check fails, which ends the turn.
            let answer = answer;
            let turn =
                threads.spawn(|| daemon.run_turn(&TurnRequest::new("chat", "Morning!"), &model));
            until(|| !daemon.active_turns(None).is_empty());
            until(|| {
                scheduler.tick();
                friends_now(&daemon)["package"]["running"] == "0.1.0-alpha.58"
            });
            assert!(!turn.is_finished() && !daemon.active_turns(None).is_empty());
            answer.send(()).unwrap();
            turn.join().unwrap().unwrap();
        });
    }

    #[test]
    #[cfg(unix)]
    fn a_call_in_flight_keeps_its_connection_and_the_release_goes_in_after_it() {
        use ouro_daemon::heart::copies::Turn;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ada.ouro");
        let npm = FakeNpm::new("0.1.0-alpha.58");
        let daemon = runs_friends(&root, npm.port());
        let check = |port| (daemon.mcp_tools()).check_updates_on_loopback(port, Turn::Alone);
        let ask = || (daemon.mcp_tools()).call("friends", "release", json!({}));
        let starts = || {
            let log = std::fs::read_to_string(root.join("starts")).unwrap();
            log.lines().count()
        };
        let waits = "0.1.0-alpha.58 goes in once the call `friends` is working on now has ended";
        // What `sense_status` and doctor each say of it.
        let says_why = || {
            let now = friends_now(&daemon);
            assert_eq!(now["package"]["behind"], true);
            assert_eq!(now["package"]["check_error"], waits);
            let lines = mcp_lines(&daemon.status().unwrap()["mcp_servers"]);
            let says = render("ada", &lines).join("\n");
            assert!(says.contains(waits), "{says}");
        };
        let pid = friends_now(&daemon)["pid"].clone();

        std::thread::scope(|threads| {
            let held = Held::new(&root, "call");
            let call = threads.spawn(ask);
            held.reached();
            // Nothing is tried for as long as the call goes on, however often it is looked at.
            check(Some(npm.port()));
            check(None);
            assert_eq!((&friends_now(&daemon)["pid"], starts()), (&pid, 1));
            says_why();
            held.let_go();
            assert_eq!(call.join().unwrap().unwrap().unwrap(), "0.1.0-alpha.57");

            // One that begins while the release is tried keeps its connection too.
            let trial = Held::new(&root, "0.1.0-alpha.58");
            let checking = threads.spawn(|| check(None));
            trial.reached();
            std::fs::remove_file(root.join("held-call")).unwrap();
            let held = Held::new(&root, "call");
            let call = threads.spawn(ask);
            held.reached();
            let tried = std::time::Instant::now();
            trial.let_go();
            until(|| friends_now(&daemon)["package"]["check_error"] == waits);
            assert_eq!(friends_now(&daemon)["pid"], pid);
            says_why();
            held.let_go();
            assert_eq!(call.join().unwrap().unwrap().unwrap(), "0.1.0-alpha.57");
            checking.join().unwrap();
            // It goes in as the call ends, without being started over, unless this took too long.
            if tried.elapsed() < ouro_daemon::DEFAULT_SCHEDULER_TICK {
                assert_eq!(starts(), 2);
            }
        });

        check(None);
        assert_eq!(ask().unwrap().unwrap(), "0.1.0-alpha.58");
        let package = &friends_now(&daemon)["package"];
        assert!(package["behind"] == false && package["check_error"].is_null());
    }

    /// Friends goes on with a call nobody waits for any more, and what it does then may write.
    #[test]
    #[cfg(unix)]
    fn a_release_waits_for_a_call_that_timed_out_and_goes_on_all_the_same() {
        use ouro_core::redact::SecretRedactor;
        use ouro_daemon::credentials::CredentialManager;
        use ouro_daemon::{McpClientTools, heart::copies::Turn, load_bundle_mcp_entries};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ada.ouro");
        let npm = FakeNpm::new("0.1.0-alpha.58");
        drop(runs_friends(&root, npm.port()));
        let (entries, _) = load_bundle_mcp_entries(&root);
        let redactor = Arc::new(SecretRedactor::new());
        let mut tools = McpClientTools::from_entries(
            &root,
            entries,
            Vec::new(),
            Arc::new(CredentialManager::new("mock", Arc::clone(&redactor))),
            redactor,
        );
        let hour = std::time::Duration::from_secs(3600);
        tools.set_timeout(hour);
        tools.ensure_connected();
        let held = Held::new(&root, "call");
        tools.set_timeout(std::time::Duration::from_secs(1));
        assert!(
            tools
                .call("friends", "release", json!({}))
                .unwrap()
                .is_err()
        );
        tools.set_timeout(hour);
        tools.registry_on_loopback(npm.port());
        let package = || tools.status_snapshot()["servers"][0]["package"].clone();
        tools.check_updates_on_loopback(Some(npm.port()), Turn::Alone);
        assert_eq!(package()["running"], "0.1.0-alpha.57");
        let why = package()["check_error"].to_string();
        assert!(why.contains("working on now"), "{why}");
        held.let_go();
        until(|| {
            tools.check_updates_on_loopback(None, Turn::Alone);
            package()["running"] == "0.1.0-alpha.58"
        });
    }

    #[test]
    #[cfg(unix)]
    fn a_release_goes_in_for_a_server_that_stopped_without_waiting_for_a_call() {
        use ouro_daemon::heart::copies::Turn;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ada.ouro");
        let npm = FakeNpm::new("0.1.0-alpha.58");
        let daemon = runs_friends(&root, npm.port());
        let pid = friends_now(&daemon)["pid"].to_string();
        let killed = std::process::Command::new("kill").arg(&pid).status();
        assert!(killed.unwrap().success());
        until(|| friends_now(&daemon)["status"] != "connected");
        (daemon.mcp_tools()).check_updates_on_loopback(Some(npm.port()), Turn::Alone);
        assert_eq!(friends_now(&daemon)["status"], "connected");
        assert_eq!(friends_now(&daemon)["package"]["running"], "0.1.0-alpha.58");
    }

    #[test]
    #[cfg(unix)]
    fn a_setting_changed_while_a_release_is_tried_is_kept_and_is_no_failure_of_it() {
        use ouro_daemon::heart::copies::Turn;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ada.ouro");
        let npm = FakeNpm::new("0.1.0-alpha.58");
        let daemon = runs_friends(&root, npm.port());
        let check = |port| (daemon.mcp_tools()).check_updates_on_loopback(port, Turn::Alone);
        let file = root.join("agent.json");
        let trial = Held::new(&root, "0.1.0-alpha.58");
        std::thread::scope(|threads| {
            let checking = threads.spawn(|| check(Some(npm.port())));
            trial.reached();
            let config = std::fs::read_to_string(&file).unwrap();
            std::fs::write(&file, config.replacen('{', "{\"note\":\"mine\",", 1)).unwrap();
            trial.let_go();
            checking.join().unwrap();
        });
        let package = &friends_now(&daemon)["package"];
        assert!(package["rollback"].is_null() && package["running"] == "0.1.0-alpha.57");
        check(None);
        assert_eq!(friends_now(&daemon)["package"]["running"], "0.1.0-alpha.58");
        let config = std::fs::read_to_string(&file).unwrap();
        assert!(config.contains("\"note\":\"mine\"") && config.contains("alpha.58"));
    }

    #[test]
    #[cfg(unix)]
    fn a_restart_on_an_older_ouro_runs_the_last_friends_release_that_worked_there() {
        use ouro_daemon::heart::copies::Turn;
        use std::fs;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ada.ouro");
        fs::create_dir_all(root.join("psyche")).unwrap();
        fs::write(root.join("psyche/SOUL.md"), "Keep promises.").unwrap();
        fake_friends(&root);
        let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
        let file = root.join("agent.json");
        // What sync brings from another machine.
        let save = |version: &str| {
            let friends = json!({"command":"npx", "args":["-y",format!("@ouro.bot/friends@{version}"),"--dir","friends"], "env":{"PATH":root}});
            let config = json!({"name":"ada","outward":lane,"inner":lane,"desk":false,"mcpServers":{"friends":friends}});
            fs::write(&file, config.to_string()).unwrap();
        };
        let open = |port: u16| open_with_npm(&root, port);
        let answers = |daemon: &Daemon| {
            let call = (daemon.mcp_tools()).call("friends", "release", json!({}));
            call.unwrap().unwrap()
        };
        // A daemon that has just started, and the release that answers in it.
        let restart = |port: u16| {
            let daemon = open(port);
            let runs = answers(&daemon);
            (daemon, runs)
        };
        let report = |daemon: &Daemon| {
            render("ada", &mcp_lines(&daemon.status().unwrap()["mcp_servers"])).join("\n")
        };
        let check = |daemon: &Daemon, port: u16| {
            (daemon.mcp_tools()).check_updates_on_loopback(Some(port), Turn::Alone);
        };
        let npm = FakeNpm::new("0.1.0-alpha.62");
        let port = npm.port();
        let needs = "0.1.0-alpha.62 needs ouro-v2 >=99.0.0";

        // Nothing has worked here yet, so the saved release runs all the same.
        save("0.1.0-alpha.64");
        let (daemon, runs) = restart(port);
        assert_eq!(runs, "0.1.0-alpha.64");
        check(&daemon, port);
        let says = report(&daemon);
        assert!(
            says.contains("0.1.0-alpha.64 needs ouro-v2 >=99.0.0"),
            "{says}"
        );
        assert!(
            says.contains("this machine remembers no earlier release that works with this Ouro"),
            "{says}"
        );

        // One that works here is remembered once npm has said this Ouro is new enough for it.
        save("0.1.0-alpha.61");
        let (daemon, runs) = restart(port);
        assert_eq!(runs, "0.1.0-alpha.61");
        check(&daemon, port);

        save("0.1.0-alpha.62");
        let synced = fs::read_to_string(&file).unwrap();
        let silent = FakeNpm::new("");
        // The daemon that runs the older release sees the newer one arrive, so later starts know
        // what it needs without npm. A daemon also checks as it starts, often before its first
        // turn needs the server.
        check(&daemon, port);
        for (checked_first, asks) in [(false, silent.port()), (true, port), (false, port)] {
            let daemon = open(asks);
            if checked_first {
                check(&daemon, port);
            }
            assert_eq!(answers(&daemon), "0.1.0-alpha.61");
            for checked in [false, true] {
                if checked {
                    check(&daemon, port);
                }
                let says = report(&daemon);
                assert!(says.contains("running 0.1.0-alpha.61"), "{says}");
                assert!(
                    says.contains(
                        "0.1.0-alpha.61, the last one that worked on this machine, runs until then"
                    ),
                    "{says}"
                );
                assert_eq!(says.matches(needs).count(), 1, "{says}");
            }
            // The other machines keep the release they can run.
            assert_eq!(fs::read_to_string(&file).unwrap(), synced);
        }

        // Without npm's word on a release it hasn't met, it starts what is saved. Once it can
        // tell, it says so, and goes back when the server next starts.
        save("0.1.0-alpha.64");
        let (daemon, runs) = restart(silent.port());
        assert_eq!(runs, "0.1.0-alpha.64");
        check(&daemon, port);
        let says = report(&daemon);
        assert!(
            says.contains("its next start goes back to 0.1.0-alpha.61"),
            "{says}"
        );
        let _ = (daemon.mcp_tools()).call("friends", "release", json!({"stop":true}));
        assert_eq!(answers(&daemon), "0.1.0-alpha.61");

        // A pinned release is the owner's choice, so it isn't swapped.
        save("0.1.0-alpha.62");
        ouro_daemon::hands::mcp_client::set_updates(&root, "friends", false).unwrap();
        let (daemon, runs) = restart(port);
        assert_eq!(runs, "0.1.0-alpha.62");
        check(&daemon, port);
        let says = report(&daemon);
        assert!(
            says.contains(needs) && says.contains("agent.json pins it"),
            "{says}"
        );

        // A release this Ouro is new enough for starts, whatever worked before it.
        save("0.1.0-alpha.63");
        assert_eq!(restart(port).1, "0.1.0-alpha.63");

        // A Friends from before alpha.60 can't read what a later one has written.
        save("0.1.0-alpha.58");
        let (daemon, _) = restart(port);
        daemon
            .mcp_tools()
            .check_updates_on_loopback(Some(port), Turn::Alone);
        save("0.1.0-alpha.62");
        let (daemon, runs) = restart(port);
        assert_eq!(runs, "0.1.0-alpha.62");
        let says = report(&daemon);
        assert!(says.contains(needs), "{says}");
        assert!(
            says.contains(
                "0.1.0-alpha.58, the last one that worked on this machine, can't read its records"
            ),
            "{says}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn a_connected_mcp_server_must_show_whether_the_published_fix_is_running() {
        use ouro_daemon::heart::copies::Turn;
        use std::fs;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ada.ouro");
        fs::create_dir_all(root.join("psyche")).unwrap();
        fs::write(root.join("psyche/SOUL.md"), "Keep promises.").unwrap();
        fake_friends(&root);
        let lane = json!({"provider": "synthetic", "model": "synthetic-1"});
        let entry = json!({"command":"npx", "args":["-y","@ouro.bot/friends@0.1.0-alpha.57","--dir","friends"],
            "env":{"PATH":root}, "sampling":true});
        let mut pin = entry.clone();
        pin["autoUpdate"] = json!(false);
        let config = json!({"name":"ada","outward":lane,"inner":lane,"desk":false,
            "mcpServers":{"friends":entry,"desk-fixed":pin}});
        let file = root.join("agent.json");
        fs::write(&file, config.to_string()).unwrap();
        // These starts can't ask npm what the saved release needs.
        let silent = FakeNpm::new("");
        let offline = silent.port();
        let open = || open_with_npm(&root, offline);
        let daemon = open();
        let tools = daemon.mcp_tools();
        let report_of = |daemon: &Daemon| {
            let mcp = daemon.status().unwrap()["mcp_servers"].clone();
            let printed = render("ada", &mcp_lines(&mcp)).join("\n");
            println!("{printed}");
            printed
        };
        let report = || report_of(&daemon);
        let check_on = |daemon: &Daemon, version: &str, turn: Turn| {
            let npm = FakeNpm::new(version);
            (daemon.mcp_tools()).check_updates_on_loopback(Some(npm.port()), turn);
        };
        let check = |version: &str| check_on(&daemon, version, Turn::Alone);
        let release = |name| tools.call(name, "release", json!({})).unwrap().unwrap();
        let current = || tools.status_snapshot()["servers"][1].clone();
        let old = "0.1.0-alpha.57";
        let new = "0.1.0-alpha.58";
        check(new);
        assert!(current()["package"]["running"].is_null());
        assert!(!root.join("starts").exists(), "a check is not a first turn");
        assert_eq!(release("friends"), old);
        let before = report();
        assert!(before.contains("2 of 2 servers connected"));
        assert!(before.contains(
            "`friends`: running 0.1.0-alpha.57, published 0.1.0-alpha.58; automatic update is next"
        ));
        assert!(
            before
                .contains("`desk-fixed`: running 0.1.0-alpha.57, published 0.1.0-alpha.58; pinned")
        );

        // Nobody chose anything for this server: it follows the agent's own setting.
        assert_eq!(current()["package"]["mode"], "auto");
        let first = current()["pid"].clone();
        tools.check_updates_on_loopback(None, Turn::Alone);
        assert_eq!(release("friends"), new);
        assert_eq!(release("desk-fixed"), old);
        let good = current()["pid"].clone();
        assert_ne!(first, good);
        assert!(report().contains("`friends`: running 0.1.0-alpha.58, published 0.1.0-alpha.58"));
        let saved = fs::read_to_string(&file).unwrap();
        let mut expected = config;
        expected["mcpServers"]["friends"]["args"][1] = json!("@ouro.bot/friends@0.1.0-alpha.58");
        assert_eq!(serde_json::from_str::<Value>(&saved).unwrap(), expected);

        check("0.1.0-alpha.59");
        let after = report();
        assert!(after.contains("nothing red, 1 unproven"));
        assert!(after.contains("running 0.1.0-alpha.58, published 0.1.0-alpha.59"));
        assert!(after.contains("kept the previous version after 0.1.0-alpha.59 failed: the server process exited during startup"), "{after}");
        assert!(!after.contains("private diagnostic"));
        assert_eq!(release("friends"), new);
        assert_eq!(current()["pid"], good);
        assert_eq!(fs::read_to_string(&file).unwrap(), saved);
        check("0.1.0-alpha.9");
        check("invalid");
        assert!(report().contains("published unknown"));
        assert_eq!(
            fs::read_to_string(root.join("starts"))
                .unwrap()
                .lines()
                .count(),
            4
        );
        assert_eq!(
            open()
                .mcp_tools()
                .call("friends", "release", json!({}))
                .unwrap()
                .unwrap(),
            new
        );
        expected["autoUpdate"] = json!(false);
        fs::write(&file, expected.to_string()).unwrap();
        check("0.1.0-alpha.60");
        assert_eq!(current()["package"]["mode"], "paused");
        assert_eq!(release("friends"), new);
        expected["autoUpdate"] = json!(true);
        fs::write(&file, expected.to_string()).unwrap();
        let trial = Held::new(&root, "0.1.0-alpha.60");
        std::thread::scope(|threads| {
            let checking = threads.spawn(|| check("0.1.0-alpha.60"));
            trial.reached();
            // The trial is still under way, and a call to the working server doesn't wait.
            assert_eq!(release("friends"), new);
            ouro_daemon::hands::mcp_client::set_updates(&root, "friends", false).unwrap();
            trial.let_go();
            checking.join().unwrap();
        });
        assert_eq!(current()["package"]["mode"], "pinned");
        assert_eq!(current()["pid"], good);
        assert_eq!(release("friends"), new);
        expected["mcpServers"]["friends"]["autoUpdate"] = json!(false);
        assert_eq!(
            serde_json::from_str::<Value>(&fs::read_to_string(&file).unwrap()).unwrap(),
            expected
        );
        // A changed file is not evidence about the connected process.
        expected["mcpServers"]["friends"]["args"][1] = json!("@ouro.bot/friends@0.1.0-alpha.60");
        fs::write(&file, expected.to_string()).unwrap();
        assert_eq!(current()["package"]["running"], new);
        assert_eq!(release("friends"), new);

        // Another machine sharing the bundle saved alpha.60 first. An older release than that never
        // replaces it in the file, and this machine follows once the registry has it.
        expected["mcpServers"]["friends"]["autoUpdate"] = json!(true);
        fs::write(&file, expected.to_string()).unwrap();
        check("0.1.0-alpha.59");
        assert!(
            report().contains("agent.json names 0.1.0-alpha.60, which this machine takes once")
        );
        check("0.1.0-alpha.60");
        assert_eq!(release("friends"), "0.1.0-alpha.60");
        check("0.1.0-alpha.62");
        assert!(report().contains("0.1.0-alpha.62 needs ouro-v2 >=99.0.0"));
        assert_eq!(release("friends"), "0.1.0-alpha.60");
        assert_eq!(
            serde_json::from_str::<Value>(&fs::read_to_string(&file).unwrap()).unwrap(),
            expected
        );

        // While another machine is to take a release first, this one changes nothing. It follows
        // on a later tick once sync brings the file, and by itself if that never comes.
        let saved = || fs::read_to_string(&file).unwrap();
        let before = saved();
        check_on(&daemon, "0.1.0-alpha.61", Turn::Later);
        assert!(report().contains("another of the agent's machines takes 0.1.0-alpha.61 first"));
        assert_eq!(release("friends"), "0.1.0-alpha.60");
        assert_eq!(saved(), before);
        fs::write(&file, before.replace("alpha.60", "alpha.61")).unwrap();
        tools.check_updates_on_loopback(None, Turn::Later);
        assert_eq!(release("friends"), "0.1.0-alpha.61");
        assert!(!report().contains("another of the agent's machines"));
        check_on(&daemon, "0.1.0-alpha.63", Turn::Later);
        assert_eq!(release("friends"), "0.1.0-alpha.61");
        check_on(&daemon, "0.1.0-alpha.63", Turn::Later);
        assert_eq!(release("friends"), "0.1.0-alpha.63");

        // Alpha.60 changed the form of the records, so machines that share them don't cross it one
        // by one. Once somebody saves it, this one follows.
        let new_form = saved();
        fs::write(&file, new_form.replace("alpha.63", "alpha.58")).unwrap();
        let shared = open();
        shared.mcp_tools().ensure_connected();
        for turn in [Turn::First, Turn::Later, Turn::Later] {
            check_on(&shared, "0.1.0-alpha.63", turn);
            assert!(report_of(&shared).contains("a form that older Friends can't read"));
            assert!(saved().contains("alpha.58"));
        }
        fs::write(&file, &new_form).unwrap();
        shared
            .mcp_tools()
            .check_updates_on_loopback(None, Turn::First);
        let answer = shared.mcp_tools().call("friends", "release", json!({}));
        assert_eq!(answer.unwrap().unwrap(), "0.1.0-alpha.63");

        // Another machine saved a release that can't start here, and the one after it fixes that.
        fs::write(&file, new_form.replace("alpha.63", "alpha.58")).unwrap();
        let stuck = open();
        stuck.mcp_tools().ensure_connected();
        fs::write(&file, new_form.replace("alpha.63", "alpha.59")).unwrap();
        check_on(&stuck, "0.1.0-alpha.59", Turn::First);
        assert!(report_of(&stuck).contains("after 0.1.0-alpha.59 failed"));
        check_on(&stuck, "0.1.0-alpha.59.1", Turn::First);
        let answer = stuck.mcp_tools().call("friends", "release", json!({}));
        assert_eq!(answer.unwrap().unwrap(), "0.1.0-alpha.59.1");
        fs::write(&file, &new_form).unwrap();

        // A machine whose file already names a release that needs a newer Ouro says so.
        let good = saved();
        fs::write(&file, good.replace("alpha.63", "alpha.62")).unwrap();
        let behind = open();
        behind.mcp_tools().ensure_connected();
        check_on(&behind, "0.1.0-alpha.62", Turn::Alone);
        assert!(report_of(&behind).contains("0.1.0-alpha.62 needs ouro-v2 >=99.0.0"));

        // A server whose release can't start gets the next one, which is what fixes it.
        fs::write(&file, good.replace("alpha.63", "alpha.59")).unwrap();
        let broken = open();
        broken.mcp_tools().ensure_connected();
        assert!(report_of(&broken).contains("`friends` isn't running"));
        check_on(&broken, "0.1.0-alpha.63", Turn::Alone);
        assert!(!report_of(&broken).contains("isn't running"));
        let answer = broken.mcp_tools().call("friends", "release", json!({}));
        assert_eq!(answer.unwrap().unwrap(), "0.1.0-alpha.63");
        assert_eq!(saved(), good);
    }

    /// #5395: the list and the answers came from two daemons when one restarted during a probe.
    #[test]
    fn sign_ins_are_good_news_only_when_the_servers_asked_stayed_connected() {
        let list = |web: &str, other: &str| json!([{"name": "web", "status": web}, {"name": "other", "status": other}]);
        let asked = |before: Value, after: Value, said: Value| {
            let lists = std::cell::RefCell::new(vec![after, before]);
            let (servers, said, changed) =
                ask_sign_ins(|| lists.borrow_mut().pop(), || Some(said)).unwrap();
            mcp_lines(&json!({"servers": servers, "sign_ins": said, "changed": changed}))
        };
        let (up, waiting) = (
            list("connected", "connected"),
            list("configured", "connected"),
        );
        for (before, after) in [(&waiting, &waiting), (&waiting, &up), (&up, &waiting)] {
            assert!(asked(before.clone(), after.clone(), json!({}))[0].unread);
        }
        let said = json!({"web": {"authenticated": true}});
        assert!(!asked(up.clone(), up.clone(), said)[0].unread);
        // It stopped and was back before the second list, so nobody asked it.
        let mut back = up.clone();
        back[0]["restarts"] = json!(1);
        assert!(asked(up.clone(), back, json!({}))[0].unread);
        // Asking can start a server that had stopped. What another one said is still told.
        let said = json!({"web": {"authenticated": false}});
        let lines = asked(list("connected", "down"), up, said);
        assert_eq!(lines[0].problem.as_deref(), Some("mcp_signed_out:web"));
        assert!(!lines[0].ok && lines[0].unread, "{lines:?}");
    }

    #[test]
    fn tool_servers_are_unread_when_the_daemon_answers_without_listing_them() {
        let has = json!({"servers": [{"name": "web"}, {"name": "desk"}]});
        // What `/health` says when the daemon can't read its database.
        let health = json!({"status": "ok", "senses": []});
        let lines = mcp_lines(&unlisted_servers(Some(&health), &has, &[]).unwrap());
        assert!(lines.len() == 1 && lines[0].unproven(), "{lines:?}");
        assert!(lines[0].says.starts_with("couldn't check `web`:"));
        let desk = json!({"servers": [{"name": "desk"}]});
        assert_eq!(unlisted_servers(None, &desk, &["desk".into()]), None);
        let listed = json!({"mcp_servers": {"servers": []}});
        assert_eq!(unlisted_servers(Some(&listed), &has, &[]), None);
    }

    #[test]
    fn the_mcp_line_is_red_for_a_server_that_wont_come_back_on_a_call_and_says_when_it_retries() {
        let lines = |servers: Value| mcp_lines(&json!({"servers": servers}));
        assert!(mcp_lines(&Value::Null).is_empty(), "no daemon, no line");
        assert!(lines(json!([{"name": "desk", "status": "failed"}])).is_empty());

        let green = lines(json!([
            {"name": "friends", "status": "connected"},
            {"name": "gh", "status": "configured"},
            {"name": "desk", "status": "failed", "error": "covered by desk"},
        ]));
        assert_eq!(green.len(), 1);
        assert!(green[0].ok);
        assert_eq!(
            green[0].says,
            "1 of 2 servers connected; 1 start or restart on the next turn or call that needs them"
        );

        let red = lines(json!([
            {"name": "friends", "status": "failed", "error": "the server process exited during startup (exit status: 1)",
             "retry_after_secs": 60, "stderr_file": "/b/state/mcp/friends.stderr",
             "stderr_tail": "npm error code ETARGET | npm error notarget No matching version found for @ouro.bot/friends@0.1.0-alpha.47."},
            {"name": "gh", "status": "failed", "error": "it kept stopping", "restart_after_secs": 12},
            {"name": "web", "status": "connected"},
        ]));
        assert_eq!(red.len(), 2);
        assert!(
            red.iter()
                .all(|l| !l.ok && l.actor.as_deref() == Some("agent-runnable"))
        );
        assert_eq!(
            red[0].says,
            "`friends` isn't running: the server process exited during startup (exit status: 1); Ouro tries it again on the first turn after 60s; it printed: npm error code ETARGET | npm error notarget No matching version found for @ouro.bot/friends@0.1.0-alpha.47."
        );
        assert!(
            red[0]
                .fix
                .as_deref()
                .unwrap()
                .starts_with("read all it printed in /b/state/mcp/friends.stderr"),
            "{red:?}"
        );
        assert_eq!(red[0].problem.as_deref(), Some("mcp_server_failed:friends"));
        assert_eq!(
            red[1].says,
            "`gh` isn't running: it kept stopping; a call restarts it after 12s"
        );
        assert!(
            red[1]
                .fix
                .as_deref()
                .unwrap()
                .starts_with("run the `mcpServers.gh` command from agent.json by hand"),
            "{red:?}"
        );
        // What each server says about its own sign-in, with `--probe`.
        let asked = |status: &str, sign_ins: Value| {
            let servers = json!([{"name": "web", "status": status}]);
            mcp_lines(&json!({"servers": servers, "sign_ins": sign_ins}))
        };
        let signed = |sign_ins: Value| asked("connected", sign_ins).remove(0);
        let line = signed(json!({"web": {"authenticated": true}}));
        assert!(line.ok && !line.unread, "{line:?}");
        let line = signed(json!({"web": {"authenticated": false}}));
        assert!(!line.ok && !line.unread, "{line:?}");
        assert_eq!(line.problem.as_deref(), Some("mcp_signed_out:web"));
        // Not known isn't signed out, and only for the server that couldn't say.
        let lines = asked("connected", json!({"web": {"error": "timed out"}}));
        assert!(lines[0].ok && !lines[0].unread, "{lines:?}");
        assert!(lines[1].ok && lines[1].unread, "{lines:?}");
        assert_eq!(lines[1].problem.as_deref(), Some("mcp_signed_out:web"));
        assert_eq!(
            lines[1].says,
            "couldn't check whether `web` is signed in: timed out"
        );
        // Nor is one that wasn't asked signed in: not started since a restart, or no answer at all.
        for lines in [asked("pending", json!({})), asked("connected", Value::Null)] {
            assert!(
                lines.len() == 1 && lines[0].ok && lines[0].unread,
                "{lines:?}"
            );
        }

        let mut d = data();
        d["mcp"] = json!({"servers": [{"name": "gh", "status": "failed", "error": "x"}]});
        assert!(super::lines(&d).iter().any(|l| l.area == "mcp" && !l.ok));
    }

    #[test]
    fn a_lost_full_disk_access_is_red_and_says_who_brings_it_back() {
        let line_by = |kvm: Option<&str>, access: Value, version: &str| {
            let data =
                json!({"macos": {"full_disk_access": access, "version": version, "kvm": kvm}});
            let line = lines(&data).into_iter().find(|l| l.area == "macos")?;
            Some((
                line.ok,
                line.actor.unwrap_or_default(),
                line.fix.unwrap_or_default(),
            ))
        };
        let line = |access: Value, version: &str| line_by(None, access, version);
        assert_eq!(line(Value::Null, "v2-alpha.70"), None, "never had it");
        assert!(line(json!("granted"), "v2-alpha.70").unwrap().0);
        let (ok, actor, fix) = line(json!("lost"), "v2-alpha.70").unwrap();
        assert_eq!((ok, actor.as_str()), (false, "human-required"));
        assert!(fix.contains("Full Disk Access"), "{fix}");
        let (_, actor, fix) = line_by(Some("studio"), json!("lost"), "v2-alpha.70").unwrap();
        assert_eq!(actor, "agent-runnable");
        assert!(fix.contains("`housesitter want-desktop studio"), "{fix}");
        let (ok, actor, fix) = line(json!("lost"), "0.1.0").unwrap();
        assert_eq!((ok, actor.as_str()), (false, "agent-runnable"));
        assert!(fix.contains("ouro-v2 update --version"), "{fix}");
    }

    #[test]
    fn a_kill_by_macos_has_a_green_line_of_its_own() {
        let kills = "macOS's code-signing check killed ouro-v2 since this Mac started";
        let data = json!({"macos": {"full_disk_access": "granted"}, "macos_kills": kills});
        let said = lines(&data)
            .into_iter()
            .find(|l| l.area == crate::launchd_check::MACOS_KILLS);
        let said = said.map(|l| (l.ok, l.says));
        assert_eq!(said, Some((true, kills.to_string())));
    }

    #[test]
    fn the_desk_line_is_red_only_when_a_running_daemon_serves_no_desk() {
        let line =
            |desk: Value| desk_line(&desk).map(|l| (l.ok, l.says, l.fix.unwrap_or_default()));
        assert_eq!(line(Value::Null), None, "an offline model has no Desk");
        assert!(
            line(json!({"off": true})).is_some_and(|(ok, says, _)| ok && says.starts_with("off"))
        );
        let desk = |servers: Value| json!({"version": "3.2.953", "skills": 51, "servers": servers});
        let has = "Desk 3.2.953, 51 skills";
        assert_eq!(
            line(desk(Value::Null)),
            Some((true, has.into(), String::new()))
        );
        let served = json!([{"name": "desk", "connected": true}, {"name": "desk-ari", "connected": false}, {"name": "gh"}]);
        let says = format!("{has}, served as desk, desk-ari");
        assert_eq!(line(desk(served)), Some((true, says, String::new())));

        let (ok, says, fix) = line(desk(json!([{"name": "gh"}]))).unwrap();
        assert_eq!((ok, fix.as_str()), (false, "run `ouro-v2 restart`"));
        assert!(
            says.ends_with("the running daemon started without it"),
            "{says}"
        );
        let browser = json!([{"name": "desk-web", "connected": true}]);
        assert!(!line(desk(browser)).unwrap().0, "a browser is no desk");
        let broken = json!([{"name": "desk", "connected": false, "last_error": "no node"}]);
        let (ok, says, _) = line(desk(broken)).unwrap();
        assert_eq!(
            (ok, says.as_str()),
            (false, "`desk` isn't working: no node")
        );

        let missing =
            |servers: Value| line(json!({"error": "not here yet", "servers": servers})).unwrap();
        let coming = "not here yet; the daemon fetches it when a turn next needs it";
        assert_eq!(missing(Value::Null), (true, coming.into(), String::new()));
        let stopped = json!([{"name": "desk", "connected": false}]);
        let (ok, says, _) = missing(stopped);
        assert!(ok && says.starts_with(coming), "{says}");
        let failed = json!([{"name": "desk", "connected": false, "last_error": "cannot fetch"}]);
        let (ok, says, _) = missing(failed);
        assert!(!ok && says.ends_with("cannot fetch"), "{says}");
        assert!(!missing(json!([])).0, "a daemon that started without it");
    }

    #[test]
    fn custody_reports_a_readable_copy_independently_of_other_diagnostics() {
        let mut data = data();
        data["vault_provider_copies"] = json!(["github-copilot"]);
        let custody = lines(&data)
            .into_iter()
            .find(|line| line.area == "custody")
            .unwrap();
        assert!(custody.ok && custody.unread);
        assert!(custody.says.contains("present; provider not tested"));
    }

    #[test]
    fn one_line_per_sense_then_lanes_work_and_bundle() {
        let lines = lines(&data());
        let areas: Vec<&str> = lines.iter().map(|l| l.area.as_str()).collect();
        assert_eq!(areas, ["a2a", "teams", "lanes", "work", "bundle"]);
        let printed = render("ouroboros", &lines);
        assert_eq!(
            printed,
            [
                "ouroboros: 1 red",
                "  a2a     green  connected; last reply 2 min ago",
                "  teams   red    the latest message came in 16 min ago and has no reply; its turn is still running. Fix (agent-runnable): read the turn",
                "  lanes   green  outward github-copilot/claude-opus-5.5, inner github-copilot/claude-opus-5.5",
                "  work    green  nothing stuck",
                "  bundle  green  loads; 1 note(s) to tidy (`ouro-v2 doctor --json` lists them)",
            ]
        );
        assert_eq!(lines[1].to_json()["ok"], false);
    }

    #[test]
    fn a_job_behind_builds_has_its_own_line_and_leaves_the_bundle_green() {
        let mut data = data();
        let before = lines(&data);
        let found = json!({"severity": "warning", "code": "launchd_behind_builds", "message": "macOS runs the daemon behind builds", "actor": "agent-runnable", "repair": "add the key"});
        data["diagnostics"].as_array_mut().unwrap().push(found);
        let mut after = lines(&data);
        let at = after.iter().position(|l| l.area == "priority").unwrap();
        let line = after.remove(at);
        assert!(!line.ok);
        assert_eq!(line.says, "macOS runs the daemon behind builds");
        assert_eq!(line.fix.as_deref(), Some("add the key"));
        assert_eq!(after, before, "no other line changes");
    }

    #[test]
    fn turns_waiting_for_a_credential_say_so_and_turn_red_only_after_a_while() {
        let mut d = json!({"credential_waits": [
            {"agent": "keeper", "provider": "github-copilot", "turns": 2, "waiting_ms": 120_000, "why": "vault-locked"}
        ]});
        let says = |d: &Value| lines(d).into_iter().find(|l| l.area == "turns").unwrap();
        let line = says(&d);
        assert!(line.ok, "a restart alone is no fault");
        assert!(
            line.says.starts_with("2 turns have waited up to 2")
                && line.says.contains("`github-copilot` credential")
                && line.says.contains("(vault-locked)"),
            "{}",
            line.says
        );
        d["credential_waits"][0]["waiting_ms"] = json!(LONG_CREDENTIAL_WAIT_MS);
        let line = says(&d);
        assert!(!line.ok);
        assert!(
            line.fix
                .unwrap()
                .contains("ouro vault unlock --agent keeper")
        );
        d["credential_waits"][0]["refused"] = json!(true);
        let line = says(&d);
        assert!(
            line.says.contains("which the provider refuses"),
            "{}",
            line.says
        );
        let sign_in = "`ouro auth --agent keeper --provider github-copilot`";
        assert_eq!(line.fix.unwrap(), format!("sign in again: {sign_in}"));
    }

    #[test]
    fn a_login_that_ends_this_week_is_said_before_it_ends() {
        const DAY: u64 = 24 * 60 * 60_000;
        // 2027-01-20 08:00 UTC.
        let line = |left: Option<u64>| {
            sign_in_end_line(&json!({
                "credential": SECOND_COPILOT, "agent": "keeper", "left_ms": left,
                "ends_ms": left.map(|_| 1_800_432_000_000u64),
                "unknown": left.is_none().then_some("GitHub gave no end date"),
            }))
        };
        let far = line(Some(26 * DAY));
        assert!(far.ok && !far.unread && far.fix.is_none());
        assert!(
            far.says.contains("ends on 2027-01-20 08:00 UTC, in 26 d"),
            "{}",
            far.says
        );
        assert!(line(Some(8 * DAY)).ok);
        // The first look can find it hours before its end.
        let late = line(Some(20 * DAY / 24));
        assert!(!late.ok && late.says.contains("in 20 h"), "{}", late.says);
        let soon = line(Some(6 * DAY));
        assert!(!soon.ok);
        assert_eq!(soon.to_json()["ends_ms"], 1_800_432_000_000u64);
        let fix = soon.fix.unwrap();
        assert!(
            fix.contains("--second --credential-stdin`")
                && fix.contains("choose its expiry")
                && fix.contains("ask yours for that once"),
            "{fix}"
        );
        assert_eq!(
            soon.problem.unwrap(),
            format!("sign_in_ends {SECOND_COPILOT}")
        );
        let unknown = line(None);
        assert!(unknown.ok && unknown.unread);
        assert!(
            unknown.says.starts_with("can't tell when"),
            "{}",
            unknown.says
        );
    }

    #[test]
    fn a_tool_servers_sign_in_is_said_before_it_ends_and_one_with_no_date_is_named() {
        let now = 1_800_000_000_000u64;
        let at = |hours: u64| ouro_arc::format_iso8601_utc(now + hours * 3_600_000);
        let mut data = json!({"ok": true, "mcp": {"sign_ins": {
                "days": {"authenticated": true, "ends_at": at(20 * 24)},
                "hours": {"authenticated": true, "ends_at": at(20)},
                "late": {"error": "timed out\nand more"},
                "out": {"authenticated": false, "ends_at": at(20)},
                "past": {"authenticated": true, "ends_at": "2020-01-01T00:00:00Z"},
                "quiet": {"authenticated": true},
                "steady": {"authenticated": true, "ends_at": null},
                "vague": {"authenticated": true, "ends_at": "soon"},
        }}});
        let other = |name: &str| {
            vec![
                json!({"credential": name, "ends_ms": null, "none": false, "why": "w", "unknown": "u"}),
            ]
        };
        add_sign_in_ends(&mut data, other("first"), other("key"), "nora", now);
        assert_eq!(data["ok"], false);
        let ends = data["sign_in_ends"].as_array().unwrap();
        let lines: Vec<Line> = ends.iter().map(sign_in_end_line).collect();
        let [first, days, hours, late, out, past, vague] = &lines[..] else {
            panic!("{lines:?}")
        };
        assert_eq!(first.area, "copilot");
        assert!(days.ok && !days.unread, "{days:?}");
        assert!(
            !hours.ok && hours.area == "mcp" && hours.ends_ms == Some(now + 20 * 3_600_000),
            "{hours:?}"
        );
        assert!(
            hours.says.starts_with("the `hours` sign-in ends on") && hours.says.contains("in 20 h"),
            "{}",
            hours.says
        );
        let fix = hours.fix.as_deref().unwrap();
        assert!(
            fix.contains("ask yours for it once") && fix.contains("restart"),
            "{fix}"
        );
        for unknown in [late, out, past, vague] {
            assert!(unknown.ok && unknown.unread, "{unknown:?}");
        }
        assert_eq!(
            late.says,
            "can't tell when the `late` sign-in ends: timed out"
        );
        let undated = undated_line(&data["sign_ins_undated"]).unwrap();
        assert_eq!(
            undated.says,
            "not known when these end: `key` (w), `quiet` (its tool server doesn't say); no end date: `steady` (its tool server says so)"
        );
    }

    #[test]
    fn an_unknown_end_is_not_called_fine() {
        let one = |name: &str, none: bool| json!({"credential": name, "none": none, "why": "w"});
        let both = [one("github-copilot", true), one("anthropic", false)];
        let says = |data: Value| undated_line(&data);
        assert_eq!(says(json!([])), None);
        let line = says(json!(both)).unwrap();
        assert!(line.ok && line.unread);
        assert_eq!(
            line.says,
            "not known when these end: `anthropic` (w); no end date: `github-copilot` (w)"
        );
        assert!(!says(json!([both[0]])).unwrap().unread);
    }

    #[test]
    fn two_copilot_sign_ins_have_a_line_each_and_a_refused_one_is_red() {
        let first = |refused: Value| json!({"credential": "github-copilot", "answered_ms_ago": 60_000, "listed_ms_ago": null, "refused": refused});
        let second = json!({"credential": SECOND_COPILOT, "answered_ms_ago": null, "listed_ms_ago": 0, "refused": null});
        let refused = |of_listings: bool| json!({"why": "HTTP 401: Bad credentials", "for_ms": 7_200_000, "last_ms_ago": 3_600_000, "of_listings": of_listings});
        let kinds = |unchecked: Value| {
            vec![
                json!({"credential": "github-copilot", "kind": "OAuth app token", "unchecked": null}),
                json!({"credential": SECOND_COPILOT, "kind": "GitHub App user token", "unchecked": unchecked}),
            ]
        };
        let read = |checked: Option<&[Value]>, here: &[Value], running: &Value| {
            let data = copilot_sign_ins(checked, here, Some(running), "my agent").unwrap();
            copilot_lines(&data)
        };
        assert_eq!(copilot_sign_ins(None, &[], None, "a"), None);
        let one = json!([first(Value::Null)]);
        assert_eq!(copilot_sign_ins(None, &[], Some(&one), "a"), None);

        let checked = kinds(Value::Null);
        let both = [first(Value::Null), second.clone()];
        let fine = read(Some(&checked), &both, &one);
        assert!(fine.iter().all(|line| line.ok && !line.unread), "{fine:?}");
        assert!(fine[0].says.starts_with("`github-copilot` is in use"));
        assert!(
            fine[1].says.contains("doesn't prove that they answer"),
            "{}",
            fine[1].says
        );
        assert!(fine[2].says.contains("not from the same app"));

        // GitHub down: nothing is known of the spare.
        let down = read(Some(&kinds(json!("HTTP 503"))), &[], &one);
        assert!(down[1].ok && down[1].unread);
        assert!(down[1].says.ends_with("not checked yet (HTTP 503)"));

        let mut used = second.clone();
        used["answered_ms_ago"] = json!(60_000);
        let answered = read(
            Some(&kinds(json!("HTTP 503"))),
            &[],
            &json!([first(Value::Null), used]),
        );
        assert!(answered[1].ok && !answered[1].unread);
        assert!(
            !answered[1].says.contains("not checked"),
            "{}",
            answered[1].says
        );

        // Turns are answered on the second, and the first is still red.
        let here = [first(refused(true)), second.clone()];
        let lines = read(Some(&checked), &here, &json!([]));
        assert!(!lines[0].ok && lines[1].ok);
        assert!(
            lines[0].says.contains("`github-copilot` sign-in")
                && lines[0].says.contains("Bad credentials")
                && lines[0].says.contains("turns try `github-copilot-second`"),
            "{}",
            lines[0].says
        );
        assert_eq!(
            lines[0].problem.as_deref(),
            Some("sign_in_refused github-copilot")
        );
        assert_eq!(
            lines[0].fix.as_deref(),
            Some(&*format!(
                "sign in again: `ouro auth --agent {} --provider github-copilot`",
                shell_word("my agent")
            ))
        );
        assert!(lines[1].says.contains("is the one turns try"));

        // A listing ends a listing's refusal, and never a model's.
        let now = |name: &str, answered: Value| json!({"credential": name, "answered_ms_ago": answered, "listed_ms_ago": 0, "refused": null});
        let here = |answered| {
            let first = now("github-copilot", answered);
            [first, now(SECOND_COPILOT, Value::Null)]
        };
        for of_listings in [true, false] {
            let mut spare = second.clone();
            spare["refused"] = refused(of_listings);
            let running = json!([first(refused(of_listings)), spare]);
            let lines = read(Some(&checked), &here(Value::Null), &running);
            assert_eq!((lines[0].ok, lines[1].ok), (of_listings, of_listings));
            assert!(read(Some(&checked), &here(json!(0)), &running)[0].ok);
        }
        // The spare that a model refused and GitHub lists models for.
        let mut spare = second.clone();
        spare["refused"] = refused(false);
        let line = &read(Some(&checked), &here(Value::Null), &json!([spare]))[1];
        let says = "a model refused the `github-copilot-second` sign-in 60 min ago (HTTP 401: Bad credentials), and only a listing of models has worked since";
        assert!(!line.ok && line.says.starts_with(says), "{}", line.says);
        let fix = line.fix.as_deref().unwrap();
        assert!(
            fix.starts_with(&format!(
                "`ouro-v2 models --agent {} --test --second` asks its models",
                shell_word("my agent")
            )),
            "{fix}"
        );

        let mut same = checked.clone();
        same[1]["same_token"] = json!(true);
        let lines = read(Some(&same), &here(json!(0)), &json!([]));
        assert_eq!(lines.len(), 3);
        assert!(!lines[2].ok && lines[2].says.contains("really only one sign-in"));
        // An agent whose only sign-in is the second has nothing to compare.
        let only = json!([now(SECOND_COPILOT, json!(0))]);
        assert_eq!(copilot_sign_ins(None, &[], Some(&only), "a"), None);

        let mut spare = second;
        spare["refused"] = refused(true);
        let lines = read(None, &[], &json!([first(refused(true)), spare]));
        assert_eq!(lines.len(), 2, "no kinds without the credentials");
        assert!(
            lines
                .iter()
                .all(|line| !line.ok && line.says.contains("so turns wait"))
        );
        assert!(
            lines[1]
                .fix
                .as_ref()
                .unwrap()
                .contains("--provider github-copilot --second")
        );
    }

    #[test]
    fn the_lines_an_update_compares_stay_when_they_have_nothing_to_say() {
        let areas = |d: &Value| -> Vec<(String, bool)> {
            let all = listed(d, &lines(d));
            let named = all.as_array().unwrap().iter();
            let named = named.filter(|l| l["area"] == "turns" || l["area"] == "refusals");
            named.map(|l| (text(&l["area"]), l["ok"] == true)).collect()
        };
        let both = vec![("refusals".to_string(), true), ("turns".to_string(), true)];
        let busy = json!({
            "diagnostics": [{"code": "turn_refused", "severity": "info", "message": "m", "repair": "r"}],
            "detached_turns": [{"agent": "a", "session": "cli", "state": "running", "running_ms": 1}],
        });
        assert_eq!(areas(&busy), both);
        let quiet = json!({"diagnostics": [], "detached_turns": []});
        assert_eq!(areas(&quiet), both);
        // A daemon that couldn't be asked says nothing about its turns.
        assert_eq!(areas(&json!({"diagnostics": []})), both[..1]);
        // With the database's lock lost, nothing else was read.
        let lost = json!({"diagnostics": [{"code": DATABASE_LOCK_LOST}], "detached_turns": []});
        assert!(areas(&lost).is_empty());
    }

    #[test]
    fn a_turn_nobody_waits_on_is_listed_and_red_only_when_it_will_not_stop() {
        let mut d = json!({"detached_turns": [{
            "agent": "slugger", "session": "cli", "transport": "cli", "state": "running",
            "running_ms": 2_520_000,
            "since_progress_ms": 10_000, "model_steps": 12, "last_tool": "shell",
            "stopping_ms": null,
        }]});
        let line = |d: &Value| lines(d).into_iter().find(|l| l.area == "turns").unwrap();
        assert_eq!(
            row(&line(&d), 5),
            "turns  green  `cli` has run 42 min with nobody waiting for its reply; last progress 10 s ago, last calling `shell`. Stop it with `ouro-v2 cancel --agent slugger --session cli`"
        );
        d["detached_turns"][0]["last_tool"] = Value::Null;
        d["detached_turns"][0]["stopping_ms"] = json!(240_000);
        let stuck = row(&line(&d), 5);
        assert!(
            stuck.starts_with("turns  red    `cli` has run 42 min with nobody waiting for its reply; last progress 10 s ago; it was told to stop 4 min ago and has not. Fix (agent-runnable): run `ouro-v2 restart --agent slugger`"),
            "{stuck}"
        );
        let mut waits = json!({
            "agent": "slugger", "session": "cli", "transport": "cli", "state": "queued",
            "waiting_ms": 2_520_000, "waits_for_session": "cli", "model_steps": 0,
            "last_tool": null, "stopping_ms": 240_000,
        });
        let queued = line(&json!({"detached_turns": [waits]}));
        assert!(queued.ok, "it ends when its place comes");
        assert!(
            queued
                .says
                .starts_with("a turn has been queued 42 min behind the one running in `cli`"),
            "{}",
            queued.says
        );
        waits["state"] = json!("waiting");
        let waiting = line(&json!({"detached_turns": [waits]}));
        assert!(waiting.ok);
        assert!(
            waiting
                .says
                .starts_with("a turn for `cli` has waited 42 min to start"),
            "{}",
            waiting.says
        );
        let older = json!({
            "agent": "slugger", "session": "cli", "running_ms": 2_520_000,
            "since_progress_ms": 2_520_000, "model_steps": 0,
        });
        let older = line(&json!({"detached_turns": [older]})).says;
        assert!(older.contains("has waited 42 min to start"), "{older}");
        let begun = json!({
            "agent": "slugger", "session": "cli", "transport": "cli", "state": "running",
            "running_ms": 5_000, "model_steps": 0, "last_tool": null, "stopping_ms": null,
        });
        let begun = line(&json!({"detached_turns": [begun]})).says;
        assert!(
            begun.contains("its reply; no model step yet. Stop"),
            "{begun}"
        );
    }

    #[test]
    fn plugin_lines_merge_the_two_reports_and_keep_each_reason_on_one_line() {
        let download = "plugin `fake-1` isn't on this machine yet: it is downloading. The running agent gets it by itself, and its skills work from the first turn after that";
        let pin = "plugin `fake-2`: tree digest mismatch: expected abc, actual def";
        let other = "plugin `fake-3`: no manifest\n- lanes: fake line, token ghp_abcdefghijklmnopqrstuvwxyz";
        let mut data = json!({
            "checks":[{"check":"plugins_and_skills_valid","ok":false}],
            "plugin_diagnostics":[download, pin, pin],
            "diagnostics":[
                {"code":"plugin_not_loaded","severity":"error","message":download,"repair":"VAGUE"},
                {"code":"plugin_not_loaded","severity":"error","message":other},
                {"code":"plugin_not_loaded","severity":"error","message":"plugin `fake-2`: VAGUE"},
                {"code":"launchd_job_missing","severity":"error","message":"no launchd job"}
            ]
        });
        let printed = render("slugger", &lines(&data));
        assert!(printed[0].starts_with("slugger: 3 red"), "{printed:?}");
        let row = |name: &str| printed.iter().find(|s| s.contains(name)).unwrap();
        assert!(row("fake-1").contains("unproven") && row("fake-1").contains("downloading"));
        assert!(row("fake-2").contains("expected abc, actual def"));
        assert!(row("fake-2").contains("plugins.lock.json"));
        assert!(row("fake-3").contains("no manifest - lanes: fake line, token [REDACTED:github]"));
        assert!(row("fake-3").contains("plugins.lock.json"));
        assert!(row("launchd").contains("no launchd job"));
        assert!(!printed.join("\n").contains("VAGUE"));
        data["plugin_diagnostics"].as_array_mut().unwrap().reverse();
        data["diagnostics"].as_array_mut().unwrap().reverse();
        assert_eq!(render("slugger", &lines(&data)), printed);
    }

    #[test]
    fn plugin_repairs_do_not_guess_a_name_from_a_path_or_a_skill() {
        let data = json!({
            "checks":[{"check":"plugins_and_skills_valid","ok":false}],
            "plugin_diagnostics":[
                "plugin `arrived` has arrived: its skills work from the next turn",
                "plugins.lock.json: unpinned plugin `pin`: no commit",
                "plugin skills conflict: duplicate skill name `shared`",
                "plugins.lock.json: invalid name `../a`: must be kebab-case",
                "`../b` can't be a plugin's name: correct it in `plugins` in agent.json, or take it out",
                "`../c` can't be a plugin's name: correct it in `plugins` in agent.json, or take it out",
                "plugin `cached`: invalid skill /h/.cache/ouroboros/desk-v2/1/cached/SKILL.md: missing `name`",
            ]
        });
        let printed = render("slugger", &lines(&data)).join("\n");
        for text in [
            "next turn",
            "plugin `pin` doesn't match a valid pin: no commit",
            "duplicate skill name `shared`",
            "lockfile couldn't load: invalid name `../a`",
            "`../b` in `plugins` in agent.json isn't a plugin's name",
            "`../c` in `plugins`",
            "delete that plugin's folder",
            "correct or remove",
        ] {
            assert!(printed.contains(text), "{printed}");
        }
        assert!(!printed.contains("plugin `../"), "{printed}");
    }

    #[test]
    fn a_download_on_its_way_does_not_hide_a_failure_nobody_could_read() {
        let coming = "plugin `fake-1` isn't on this machine yet: it is downloading. The running agent gets it by itself, and its skills work from the first turn after that";
        let mut data = json!({"checks":[{"check":"plugins_and_skills_valid","ok":false}],
            "plugin_diagnostics":[coming, null]});
        let red = |data: &Value| lines(data).iter().filter(|l| !l.ok).count();
        assert_eq!(red(&data), 1);
        data["plugin_diagnostics"] = json!([coming]);
        assert_eq!(red(&data), 0);
    }

    #[test]
    fn missing_plugin_details_stay_red_and_direct_the_reader_to_the_right_place() {
        let mut data = json!({"checks":[{"check":"plugins_and_skills_valid","ok":false}]});
        for details in [Value::Null, json!([]), json!(["plugin `../PRIVATE`: bad"])] {
            data["plugin_diagnostics"] = details;
            let printed = render("slugger", &lines(&data));
            assert_eq!(printed[0], "slugger: 1 red");
            let red = printed.last().unwrap();
            assert!(
                red.contains("plugins_and_skills_valid") && red.contains("agent.json"),
                "{red}"
            );
            assert!(!red.contains("PRIVATE"));
        }
    }

    #[test]
    fn lane_work_imessage_and_bundle_findings_are_red_lines() {
        let mut d = data();
        d["senses"] = json!([]);
        d["lanes"]["inner"]["complete"] = json!(false);
        d["checks"] = json!([{"check": "hooks_load", "ok": false}]);
        d["diagnostics"] = json!([
            {"severity": "warning", "code": "turn_stuck", "message": "2 turns stuck", "actor": "agent-runnable", "repair": "restart"},
            {"severity": "warning", "code": "imessage_send_failing", "message": "sends fail", "actor": "agent-runnable", "repair": "check BlueBubbles"},
        ]);
        let printed = render("slugger", &lines(&d));
        assert_eq!(printed[0], "slugger: 4 red");
        assert!(
            printed[1].starts_with(
                "  imessage  red    sends fail. Fix (agent-runnable): check BlueBubbles"
            )
        );
        assert!(printed[2].contains("the inner lane names no provider and model"));
        assert!(printed[3].starts_with("  work      red    2 turns stuck. Fix"));
        assert!(printed[4].contains("failing check(s): hooks_load"));

        d["checks"] = json!([]);
        d["diagnostics"] = json!([
            {"severity": "error", "code": "model_not_offered", "message": "m9 is not offered", "actor": "agent-runnable", "repair": "pick another"},
            {"severity": "error", "code": "launchd_job_missing", "message": "no launchd job", "actor": "agent-runnable", "repair": "install it"},
        ]);
        let printed = render("slugger", &lines(&d));
        assert_eq!(printed.len(), 5, "{printed:?}");
        assert!(printed[1].starts_with("  lanes   red    m9 is not offered"));
        assert!(printed[2].contains("the inner lane names no provider and model"));
        assert_eq!(printed[3], "  work    green  nothing stuck");
        assert!(printed[4].starts_with("  bundle  red    no launchd job"));
    }

    #[test]
    fn one_stuck_send_is_one_red_line_and_a_defaulted_lane_option_is_a_note() {
        let mut d = data();
        d["senses"] = json!([{"sense": "a2a", "ok": false, "code": "sense_sends_unconfirmed",
            "says": "1 reply was sent with no delivery receipt", "fix": "f", "actor": "agent-runnable"}]);
        d["checks"] = json!([]);
        d["diagnostics"] = json!([
            {"severity": "warning", "code": "sense_sends_unconfirmed", "message": "a2a: x"},
            {"severity": "warning", "code": "outbound_send_unresolved", "message": "1 send"},
            {"severity": "warning", "code": "lane_option_invalid", "message": "using default"},
        ]);
        let printed = render("a", &lines(&d));
        assert_eq!(printed[0], "a: 1 red", "{printed:?}");
        assert_eq!(printed[3], "  work    green  nothing stuck");
        assert_eq!(
            printed[4],
            "  bundle  green  loads; 1 note(s) to tidy (`ouro-v2 doctor --json` lists them)"
        );

        d["senses"] = json!([]);
        d["lanes"]["inner"]["complete"] = json!(false);
        d["diagnostics"] = json!([
            {"severity": "warning", "code": "lane_option_invalid", "message": "using default"},
        ]);
        let printed = render("a", &lines(&d));
        assert!(
            printed[1].contains("the inner lane names no provider and model"),
            "{printed:?}"
        );
        d["diagnostics"] = json!([
            {"severity": "error", "code": "lane_missing", "message": "inner lane is missing", "repair": "set it"},
        ]);
        let printed = render("a", &lines(&d));
        assert_eq!(
            printed.len(),
            4,
            "the incomplete lane is said once: {printed:?}"
        );
        assert!(printed[1].starts_with("  lanes   red    inner lane is missing"));
    }

    #[test]
    fn backups_on_one_sign_in_are_said_whether_the_lanes_are_green_or_red() {
        let mut d = data();
        d["senses"] = json!([]);
        d["lanes"]["outward"]["backups_share_sign_in"] = json!("They all share one");
        let said = |d: &Value| {
            let lines = lines(d);
            let lanes: Vec<_> = lines.into_iter().filter(|l| l.area == "lanes").collect();
            assert!(lanes.iter().any(|l| l.ok && l.says == "They all share one"));
            lanes.iter().all(|l| l.ok)
        };
        assert!(said(&d));
        d["diagnostics"] = json!([{"severity": "error", "code": "lane_model_unanswered",
            "message": "x/y didn't answer", "repair": "r", "actor": "agent-runnable"}]);
        assert!(!said(&d));
    }

    #[test]
    fn a_live_probe_says_the_chain_answered_or_names_the_model_that_did_not() {
        let mut d = data();
        d["senses"] = json!([]);
        d["probe"] = json!({"lanes": [
            {"lane": "outward", "provider": "p", "model": "a"},
            {"lane": "outward", "provider": "q", "model": "b", "fallback": true},
            {"lane": "inner", "provider": "p", "model": "a"},
        ]});
        let printed = render("a", &lines(&d));
        assert!(
            printed[1].ends_with("; all 2 models in the lanes' chains answered a live request"),
            "{printed:?}"
        );
        for code in ["lane_model_unanswered", "lane_model_busy"] {
            d["diagnostics"] = json!([{"severity": "error", "code": code,
                "message": "the `outward` lane's fallback model `x/y` didn't answer",
                "repair": "r", "actor": "agent-runnable"}]);
            let printed = render("a", &lines(&d));
            assert!(
                printed[1]
                    .starts_with("  lanes   red    the `outward` lane's fallback model `x/y`"),
                "{printed:?}"
            );
        }
    }

    #[test]
    fn a_machine_that_reaches_no_model_says_when_it_is_also_short_of_memory() {
        let unreached = || {
            let mut d = data();
            d["diagnostics"] = json!([{"severity": "error", "code": NONE_REACHED,
                "message": "this machine couldn't reach any", "repair": "r", "actor": "agent-runnable"}]);
            d
        };
        for (pressure, says) in [("critical", true), ("warning", false)] {
            let mut d = unreached();
            note_memory(&mut d, &json!({"pressure": pressure}));
            let lanes: Vec<_> = lines(&d)
                .into_iter()
                .filter(|l| l.area == "lanes")
                .collect();
            assert_eq!(lanes.len(), 1);
            assert!(!lanes[0].ok);
            assert_eq!(
                lanes[0].says.contains("Memory pressure here is critical"),
                says,
                "{}",
                lanes[0].says
            );
        }
        let mut other = data();
        other["diagnostics"] = json!([{"severity": "error", "code": "lane_model_unanswered",
            "message": "m", "repair": "r"}]);
        let before = other.clone();
        note_memory(&mut other, &json!({"pressure": "critical"}));
        assert_eq!(other, before);
    }

    #[test]
    fn a_sense_probe_adds_what_it_proved_or_turns_the_line_red() {
        let mut d = data();
        d["senses"] = json!([
            {"sense": "teams", "ok": true, "says": "connected"},
            {"sense": "mail", "ok": true, "says": "connected"},
            {"sense": "a2a", "ok": true, "says": "connected"},
            {"sense": "voice", "ok": true, "says": "connected"},
            {"sense": "sms", "ok": false, "says": "disconnected"},
            {"sense": "phone", "ok": true, "says": "connected"},
        ]);
        let said = std::cell::RefCell::new(Vec::new());
        let next = |id: &str, so_far: &Value| {
            let failed = so_far["ok"] == false && so_far["senses"][2]["ok"] == false;
            said.borrow_mut().push((id.to_string(), failed));
        };
        probe_senses(&mut d, &shell_word("my agent"), next, |id| match id {
            "teams" => Ok(json!({"ok": true, "says": "bot credential refreshed OK"})),
            "mail" => Ok(json!({"ok": true, "says": null})),
            "voice" => Err("404 from an older daemon".into()),
            "a2a" => Ok(json!({"ok": false, "error": "relay refused"})),
            "phone" => Ok(
                json!({"ok": false, "error": "no answer. Fix: run `ouro connect voice --agent <agent>`"}),
            ),
            other => panic!("{other} is red; it isn't probed"),
        });
        // Time can run out while voice is asked, so a2a's failure is said by then. Sms isn't asked.
        let said = said.into_inner();
        let said: Vec<_> = said.iter().map(|(id, a2a)| (id.as_str(), *a2a)).collect();
        assert_eq!(
            said,
            [
                ("teams", false),
                ("mail", false),
                ("a2a", false),
                ("voice", true),
                ("sms", true),
                ("phone", true)
            ]
        );
        let printed = render("a", &lines(&d));
        assert_eq!(
            printed[1],
            "  teams   green  connected; bot credential refreshed OK"
        );
        assert_eq!(printed[2], "  mail    green  connected");
        assert!(
            printed[3].starts_with("  a2a     red    its live round trip failed: relay refused. Fix (agent-runnable): run `ouro-v2 doctor --fix`, which asks the sense"),
            "{printed:?}"
        );
        assert_eq!(printed[4], "  voice   green  connected");
        let fix = format!(
            "run `ouro connect voice --agent {}`",
            shell_word("my agent")
        );
        assert_eq!(d["senses"][5]["fix"], fix);
        assert_eq!(d["ok"], json!(false));
    }

    #[test]
    fn quiet_and_unknown_traffic_are_unproven_without_hiding_a_recovery() {
        let mut d = data();
        d["senses"] = json!([
            {"sense":"mail","ok":true,"incoming":"quiet","says":"unusually quiet"},
            {"sense":"voice","ok":true,"incoming":"unproven","says":"too little history"},
            {"sense":"a2a","ok":true,"incoming":"usual","says":"connected"}
        ]);
        d["diagnostics"] = json!([]);
        let report = lines(&d);
        let printed = render("sample", &report);
        assert_eq!(printed[0], "sample: nothing red, 2 unproven");
        assert!(printed[1].contains("unproven  unusually quiet"));
        assert!(printed[2].contains("unproven  too little history"));
        assert!(printed[3].contains("green  connected"));
        assert!(
            report[..3]
                .iter()
                .all(|l| l.ok && !l.unread && l.fix.is_none())
        );
        assert_eq!(report[0].to_json()["unproven"], true);

        probe_senses(
            &mut d,
            "sample",
            |_, _| (),
            |_| Ok(json!({"ok":false,"error":"read failed"})),
        );
        assert!(render("sample", &lines(&d))[1].contains("red    its live round trip failed"));
        assert!(d["senses"][0]["incoming"].is_null());
    }

    #[test]
    fn slow_answers_are_red_on_their_own_line_so_no_update_is_put_back_for_them() {
        let areas = |senses: Value| {
            let mut d = data();
            d["senses"] = senses;
            let all: Vec<_> = lines(&d).into_iter().map(|l| (l.area, l.ok)).collect();
            (crate::auto_update::green(&all), all)
        };
        let (before, _) = areas(json!([{"sense": "imessage", "ok": true, "says": "connected"}]));
        let (after, all) = areas(json!([{"sense": "imessage", "ok": false, "fix": "f",
            "code": SENSE_ANSWERS_SLOW, "says": "slow", "actor": "agent-runnable"}]));
        assert_eq!(after, before, "no line that was green is lost");
        assert!(all.contains(&("imessage answers".into(), false)), "{all:?}");

        let mut d = data();
        d["senses"] = json!([{"sense": "imessage", "ok": false, "code": SENSE_ANSWERS_SLOW,
            "says": "slow", "runs_on": null}]);
        probe_senses(
            &mut d,
            "sample",
            |_, _| (),
            |_| Ok(json!({"ok": false, "error": "signed out"})),
        );
        let all = lines(&d);
        let line = all.iter().find(|l| l.area == "imessage").unwrap();
        assert!(!line.ok && line.says.contains("signed out"), "{line:?}");
    }

    #[test]
    fn a_quiet_imessage_is_unproven_not_green_or_red() {
        let mut d = data();
        d["senses"] = json!([{"sense": "imessage", "ok": true, "says": "connected"}]);
        d["diagnostics"] = json!([]);
        d["checks"] = json!([]);
        d["self_healing"] = json!({"imessage_probe": {"reachable": true, "ok": true,
            "unproven_for_ms": 3 * 3_600_000}});
        let unproven = lines(&d);
        let printed = render("a", &unproven);
        assert_eq!(printed[0], "a: nothing red, 1 unproven");
        assert!(
            printed[1].starts_with("  imessage  unproven  connected; not proven yet: since it last failed or started, 3 h ago"),
            "{printed:?}"
        );
        assert!(unproven.iter().all(|l| l.ok), "quiet wakes no one");
        d["self_healing"]["imessage_probe"]["unanswered_sends"] = json!(1);
        let unanswered = render("a", &lines(&d));
        assert_eq!(unanswered[0], "a: nothing red, 1 unproven");
        assert!(unanswered[1].contains("Look in the chat"), "{unanswered:?}");
        d["self_healing"]["imessage_probe"]["unproven_for_ms"] = Value::Null;
        assert_eq!(render("a", &lines(&d))[0], "a: all green");
    }

    #[test]
    fn a_quiet_push_connection_and_an_unreadable_one_are_not_outages() {
        let mut d = data();
        d["senses"] = json!([{"sense":"imessage","ok":true,"says":"connected"}]);
        d["diagnostics"] = json!([]);
        d["checks"] = json!([]);
        d["self_healing"] = json!({
            "imessage_probe":{"reachable":true,"ok":true},
            "imessage_week":{"count":0,"of":17,"handed_over":0,"late_after_ms":60_000}
        });
        for state in ["quiet", "connecting", "unavailable", "receiving"] {
            d["self_healing"]["imessage_probe"]["apple_push"] = json!(state);
            let found = lines(&d);
            let line = found.iter().find(|l| l.area == "imessage").unwrap();
            assert!(line.ok);
            assert_eq!(line.unread, state != "receiving");
            assert!(line.says.contains("0 of 17"), "{}", line.says);
            assert!(line.says.contains("7 days"), "{}", line.says);
        }
        d["diagnostics"] = json!([{"code":"imessage_push_retrying","severity":"warning",
            "message":"Apple push keeps retrying", "repair":"check the connection"}]);
        d["self_healing"]["imessage_probe"]["apple_push"] = json!("retrying");
        let found = lines(&d);
        let imessage: Vec<_> = found.iter().filter(|l| l.area == "imessage").collect();
        assert_eq!(imessage.len(), 1);
        assert!(!imessage[0].ok);
        assert_eq!(imessage[0].says, "Apple push keeps retrying");
        assert!(found.iter().any(|l| l.says.contains("0 of 17")));
        d["senses"][0] = json!({"sense":"imessage","ok":false,"says":"one unanswered message"});
        d["diagnostics"] = json!([]);
        d["self_healing"]["imessage_probe"]["apple_push"] = json!("unavailable");
        let found = lines(&d);
        assert!(
            found
                .iter()
                .any(|l| !l.ok && l.says == "one unanswered message")
        );
        assert!(
            found.iter().any(|l| l.ok
                && l.unread
                && l.problem.as_deref() == Some("imessage_push_retrying"))
        );
    }

    #[test]
    fn a_sense_whose_replies_go_missing_is_asked_why() {
        let red = |sense: &str| {
            json!({"sense": sense, "ok": false, "says": "2 replies have no receipt",
                "code": "sense_sends_unconfirmed", "fix": "f", "actor": "agent-runnable"})
        };
        let mut d = data();
        d["senses"] = json!([red("imessage"), red("teams")]);
        probe_senses(
            &mut d,
            "'my agent'",
            |_, _| (),
            |id| match id {
                "imessage" => Ok(
                    json!({"ok": false, "error": "iMessage is signed out on bot. Fix: sign in there"}),
                ),
                _ => Ok(json!({"ok": true, "says": "answers"})),
            },
        );
        let lines = lines(&d);
        let says = |area: &str| {
            let line = lines.iter().find(|l| l.area == area).unwrap();
            assert!(!line.ok && line.unread, "{line:?}");
            line.says.clone()
        };
        assert_eq!(
            says("imessage"),
            "its live round trip failed: iMessage is signed out on bot."
        );
        let fix = lines.iter().find(|l| l.area == "imessage").unwrap();
        assert_eq!(fix.fix.as_deref(), Some("sign in there"));
        assert_eq!(says("teams"), "2 replies have no receipt");
    }

    #[test]
    fn a_clean_bundle_reads_cleanly() {
        let mut d = data();
        d["senses"] = json!([]);
        d["diagnostics"] = json!([]);
        d["checks"] = json!([]);
        let printed = render("butler", &lines(&d));
        assert_eq!(printed[0], "butler: all green");
        assert_eq!(printed[3], "  bundle  green  loads cleanly");
    }

    #[test]
    fn work_that_waits_to_hear_its_machine_is_red_and_says_why() {
        let mut d = data();
        assert!(lines(&d).iter().all(|l| l.area != "waiting"));
        for (why, says, fix) in [
            (
                "notes_out_of_reach",
                "can't reach the bundle's git remote",
                "`git fetch`",
            ),
            (
                "copy_unreadable",
                "can't read the notes",
                "ouro vault unlock",
            ),
        ] {
            d["waiting"] = json!([
                {"what": "habit", "title": "heartbeat", "home": "old-mac", "why": why},
                {"what": "task", "title": "Bins", "home": "machine_old", "why": why},
            ]);
            let all = lines(&d);
            let line = all.iter().find(|l| l.area == "waiting").unwrap();
            assert!(!line.ok && line.says.contains(says), "{}", line.says);
            let work = "habit `heartbeat` of old-mac and task `Bins` of machine_old waiting";
            assert!(line.says.starts_with(work), "{}", line.says);
            assert!(line.fix.as_ref().unwrap().contains(fix));
            assert_eq!(line.problem.as_deref(), Some(why));
        }
    }

    /// What the `copies` line says and advises about studio, but for how to add a machine, which
    /// has `up` in it, and how many other lines name studio.
    fn of_studio(studio: Value, more: Value) -> (bool, String, String, usize) {
        let mut d = data();
        d["running"] = json!(true);
        d["answers"] = json!(true);
        d["copies"] = json!([
            {"machine": "m-mini", "name": "mini", "host": "h1", "here": true, "alive": true,
                "stopped": false, "seen_s_ago": 5},
            {"machine": "m-studio", "name": "studio", "host": "h2", "here": false, "alive": false,
                "stopped": false, "seen_s_ago": 300, "last_seen_ms": 1_000},
        ]);
        for (key, value) in studio.as_object().unwrap() {
            d["copies"][1][key] = value.clone();
        }
        for (key, value) in more.as_object().unwrap() {
            d[key] = value.clone();
        }
        let named = lines(&d)
            .iter()
            .filter(|l| ["quiet copy", "copy start"].contains(&l.area.as_str()))
            .count();
        let line = copies_line_in(&d);
        let fix = line.fix.unwrap_or_default();
        let fix = fix.split(". If a machine is gone").next().unwrap().into();
        (line.ok, line.says, fix, named)
    }

    fn start_of_studio(stopped: bool, last_seen_ms: u64, gone: Value) -> Value {
        json!({"copy_starts": [{"machine": "m-studio", "name": "studio", "build": "b",
            "silent": false, "stopped": stopped, "last_seen_ms": last_seen_ms,
            "reported_gone": gone}]})
    }

    #[test]
    fn a_late_note_a_stop_and_a_failed_note_each_get_their_own_advice() {
        // Late, as on 29 December 2026 when its daemon had run for five hours (#4626), with a start
        // record and, from an older build, without.
        for more in [start_of_studio(false, 900, Value::Null), json!({})] {
            let (ok, says, fix, named) = of_studio(json!({}), more);
            assert!(
                !ok && says.contains("studio: last heard from 5 min ago"),
                "{says}"
            );
            assert!(says.contains("Only mini is known to be alive"), "{says}");
            assert!(
                fix.contains("studio may be running with a late note"),
                "{fix}"
            );
            assert!(
                !fix.contains("ouro-v2 up") && !fix.contains("ouro-v2 down"),
                "{fix}"
            );
            assert_eq!(named, 0, "no other line tells anyone to stop it");
        }
        // The next note clears it.
        let (ok, _, fix, named) = of_studio(json!({"alive": true, "seen_s_ago": 5}), json!({}));
        assert!(ok && fix.is_empty() && named == 0, "{fix}");
        // Quiet for hours: named, so it can be found and stopped, and still not started blind.
        let (_, _, fix, named) = of_studio(json!({"seen_s_ago": 10_800}), json!({}));
        assert!(
            fix.starts_with("studio went quiet without saying it stopped"),
            "{fix}"
        );
        assert!(!fix.contains("ouro-v2 up"), "{fix}");
        assert_eq!(named, 1);

        // It said it stopped.
        let up = "start the copy on studio with `ouro-v2 up` there";
        let (ok, says, fix, named) = of_studio(json!({"stopped": true}), json!({}));
        assert!(!ok && says.contains("studio: stopped 5 min ago"), "{says}");
        assert_eq!((fix.as_str(), named), (up, 0));

        // This copy's own note failed: git's words, whatever the other copy does.
        let own = json!({"local_copies": [{"here": true, "running": true,
            "note_problem": "can't publish its note: remote: not that ref",
            "failed_since_ms": 1_797_760_800_000_u64}]});
        let (ok, says, fix, _) = of_studio(json!({"alive": true, "seen_s_ago": 5}), own);
        assert!(!ok && says.contains("remote: not that ref"), "{says}");
        assert!(
            fix.contains("refs/ouro/copies/*") && !fix.contains("ouro-v2 up"),
            "{fix}"
        );
    }

    #[test]
    fn a_start_record_newer_than_the_note_decides_whether_a_copy_is_to_be_started() {
        let up = "start the copy on studio with `ouro-v2 up` there";
        let stopped = || json!({"stopped": true});
        // Started again since the note that says it stopped, or another copy there still runs.
        for seen in [2_000, 900] {
            let (_, says, fix, _) = of_studio(stopped(), start_of_studio(false, seen, Value::Null));
            assert!(fix.starts_with("a copy on studio may be running"), "{fix}");
            assert!(
                !fix.contains("ouro-v2 up") && !fix.contains("quiet"),
                "{fix}"
            );
            assert!(says.contains("Only mini is known to be alive"), "{says}");
        }
        // One silent since before that stop doesn't undo it.
        let mut old = start_of_studio(false, 900, Value::Null);
        old["copy_starts"][0]["silent"] = json!(true);
        let (_, _, fix, _) = of_studio(stopped(), old);
        assert_eq!(fix, up);
        // It started again after its stop, and then its machine was reported gone.
        let gone = start_of_studio(false, 2_000, json!({"at_ms": 3_000}));
        let (_, _, fix, _) = of_studio(stopped(), gone.clone());
        assert!(fix.starts_with("add a copy on another machine"), "{fix}");
        // Another copy there stopped later than that report, so the machine is back.
        let mut both = gone;
        let later = start_of_studio(true, 4_000, Value::Null)["copy_starts"][0].clone();
        both["copy_starts"] = json!([both["copy_starts"][0], later]);
        let (_, _, fix, _) = of_studio(json!({}), both);
        assert_eq!(fix, up);
        // It crashed, and `down` recorded the stop.
        let (_, says, fix, _) = of_studio(json!({}), start_of_studio(true, 2_000, Value::Null));
        assert_eq!(fix, up);
        assert!(says.contains("Only mini is alive"), "{says}");
        // It wrote a note after that stop.
        let (_, _, fix, _) = of_studio(json!({}), start_of_studio(true, 900, Value::Null));
        assert!(!fix.contains("ouro-v2 up"), "{fix}");
        // Reported gone, by its start record or by its note: only another machine helps.
        for more in [
            start_of_studio(false, 900, json!({"at_ms": 2_000})),
            json!({"reported_gone": ["m-studio-1000"]}),
        ] {
            let (_, _, fix, _) = of_studio(json!({}), more);
            assert!(fix.starts_with("add a copy on another machine"), "{fix}");
        }
    }

    #[test]
    fn a_fresh_note_that_cannot_be_read_still_names_its_machine() {
        let (ok, _, _, named) = of_studio(
            json!({"unreadable": true, "name": "another copy"}),
            json!({}),
        );
        assert!(!ok);
        assert_eq!(named, 1);
    }

    #[test]
    fn a_copies_line_that_could_not_read_the_notes_is_red_only_when_the_daemon_has_not_either() {
        let line = |no_git: bool, hears: Value| {
            copies_line(&json!({"unread": "git: gone", "no_git": no_git, "daemon_reads": hears}))
        };
        for (no_git, hears, red) in [
            (true, json!(true), false),
            (true, json!(false), true),
            (true, Value::Null, false),
            (false, json!(true), false),
            (false, Value::Null, false),
            (false, json!(false), true),
        ] {
            let found = line(no_git, hears.clone());
            assert_eq!((found.ok, found.unread), (!red, true), "{no_git} {hears}");
            assert_eq!(found.problem.is_some(), red);
            assert!(found.says.contains("(git: gone)"), "{}", found.says);
            assert_eq!(found.says.contains("it did so lately"), hears == true);
            let fix = found.fix.unwrap();
            assert_eq!(fix.contains("PATH"), no_git, "{fix}");
        }

        // What the notes alone could say stays open instead of counting as fixed.
        let unread = json!({"unread": "git: gone", "no_git": true});
        let data = json!({"copies": unread, "senses": [{"sense": "teams", "ok": true}]});
        let listed = lines(&data);
        let bot = listed.iter().find(|l| l.area == "teams bot").unwrap();
        assert!(bot.ok && bot.unread);
        let answering = listed.iter().find(|l| l.area == ANSWERING).unwrap();
        assert!(answering.ok && answering.unread);
        let copy = |name: &str, alive: bool| json!({"name": name, "here": alive, "alive": alive, "host": name});
        let found = |copies: Value| {
            let listed = lines(&json!({"copies": copies}));
            listed.into_iter().find(|l| l.area == ANSWERING)
        };
        let asleep = found(json!([copy("mini", true), copy("studio", false)])).unwrap();
        assert!(asleep.ok && asleep.unread);
        // An agent that is one copy has nothing open.
        assert!(found(json!([copy("mini", true)])).is_none());
        assert!(found(json!({"off": "sync_off"})).is_none());
    }

    #[test]
    fn copy_readiness_names_what_keeps_a_live_machine_from_answering() {
        let here = json!({"name": "mini", "here": true, "alive": true, "seen_s_ago": 5,
            "host": "h1", "paused": false, "people_senses": ["mail"]});
        let mut peer = json!({"name": "studio", "host": "h2", "alive": true, "seen_s_ago": 5});
        let answered = |copies: &Value| {
            assert!(copies_line(copies).ok, "{copies}");
            answering_line(copies).unwrap()
        };
        let check = |peer: &Value, reason: &str, next: &str| {
            let line = answered(&json!([here, peer]));
            assert!(!line.ok, "{}", line.says);
            assert!(
                line.says.contains(&format!("studio: {reason}")),
                "{}",
                line.says
            );
            assert!(line.fix.unwrap().contains(next));
        };
        check(&peer, "can't tell", "ouro-v2 update");
        let mut stale = here.clone();
        stale["here"] = json!(false);
        stale["name"] = json!("studio");
        stale["host"] = json!("h2");
        stale["seen_s_ago"] = json!(ouro_daemon::heart::copies::SILENT / 1000);
        check(
            &stale,
            "can't tell whether it can still",
            "publish its notes",
        );
        stale["seen_s_ago"] = json!(0);
        stale["clock_ahead"] = json!(true);
        check(&stale, "can't tell", "both clocks");
        peer["paused"] = json!(false);
        check(&peer, "can't tell", "ouro-v2 update");
        peer["people_senses"] = json!([]);
        check(&peer, "no connected", "ouro-v2 senses");
        peer["paused"] = json!(true);
        check(
            &peer,
            "paused, with no connected",
            "ouro-v2 senses --resume",
        );
        // A paused agent still answers, so the line doesn't say that it can't.
        peer["people_senses"] = json!(["mail"]);
        check(&peer, "paused: it still answers", "ouro-v2 senses --resume");
        // An agent can act on one of these, so the other's choice doesn't hide it.
        let mut old = here.clone();
        old["name"] = json!("mini");
        old["paused"] = json!(null);
        let line = answered(&json!([old, peer]));
        assert_eq!(line.actor.as_deref(), Some("agent-runnable"));
        assert!(line.fix.unwrap().contains("senses --resume"));
        peer["paused"] = json!(false);
        peer["people_senses"] = json!(["teams"]);
        check(&peer, "can't tell", "Teams bot points");
        for (kind, why, reason, next) in [
            ("held", json!(null), "its only sense", "by hand"),
            ("lost", json!(null), "its only sense", "by hand"),
            ("off", json!("not_set_up"), "can't tell", "Teams bot points"),
            ("unreadable", json!(null), "can't tell", "Teams bot points"),
            (
                "here",
                json!("other_controller"),
                "its only sense",
                "`teams bot` line",
            ),
            (
                "unclaimed",
                json!(null),
                "its only sense",
                "`teams bot` line",
            ),
            (
                "here",
                json!("sense_unhealthy"),
                "its only sense",
                "`teams bot` line",
            ),
        ] {
            peer["teams"] = json!({"why": why, "verdict": {"kind": kind}});
            check(&peer, reason, next);
        }
        peer["teams"] = json!({"verdict": {"kind": "here"}});
        assert!(answered(&json!([here, peer])).ok);
        peer["people_senses"] = json!([]);
        peer["paused"] = json!(true);
        let mut third = here.clone();
        third["here"] = json!(false);
        third["name"] = json!("laptop");
        assert!(!answered(&json!([here, peer, third])).ok);
        // One machine alone is the copies line's to say.
        assert!(answering_line(&json!([here])).is_none());
        third["host"] = json!("h3");
        let line = answered(&json!([here, peer, third]));
        assert!(
            line.ok && line.says.contains("studio: paused"),
            "{}",
            line.says
        );
        let mut paused = json!([here, third]);
        check_here(&mut paused, &json!({"paused": true}));
        let line = answered(&paused);
        assert!(!line.ok && line.says.contains("mini (here): paused"));
        let mut disconnected = json!([here, third]);
        check_here(&mut disconnected, &json!({"senses": {"senses": []}}));
        let line = answered(&disconnected);
        assert!(!line.ok && line.says.contains("mini (here): no connected"));
        // Each part of the live status counts by itself, as `GET /v1/senses` words it.
        let live = json!({"id": "mail", "enabled": true, "connected": true, "paused": false,
            "health": {"status": "running"}});
        let now = |field: &str, value: Value| {
            let mut sense = live.clone();
            sense[field] = value;
            let mut copies = json!([here, third]);
            check_here(&mut copies, &json!({"senses": {"senses": [sense]}}));
            answered(&copies).ok
        };
        assert!(now("enabled", json!(true)));
        assert!(!now("enabled", json!(false)));
        assert!(!now("connected", json!(false)));
        assert!(!now("paused", json!(true)));
        assert!(!now("health", json!({"status": "error"})));
        let mut sense = live.clone();
        sense["paused"] = json!(true);
        let mut copies = json!([here, third]);
        let status = json!({"senses": {"paused": true, "senses": [sense]}});
        check_here(&mut copies, &status);
        let says = answered(&copies).says;
        assert!(says.contains("mini (here): paused: it still"), "{says}");
    }

    #[test]
    fn the_copies_line_is_green_only_for_two_live_copies_on_two_machines() {
        let mut d = data();
        let here = json!({"name": "mini", "host": "h1", "here": true, "alive": true,
            "stopped": false, "seen_s_ago": 5, "acted_s_ago": 120});
        d["copies"] = json!([
            here,
            {"name": "studio", "host": "h2", "alive": true, "seen_s_ago": 9, "acted_s_ago": null},
            {"name": "attic", "host": "h3", "alive": false, "stopped": true, "seen_s_ago": 7_200},
            {"name": "shed", "host": "h4", "alive": false, "stopped": false,
                "seen_s_ago": 259_200},
        ]);
        let line = copies_line_in(&d);
        assert!(line.ok);
        assert_eq!(
            line.says,
            "mini (here): alive, last turn 2 min ago; studio: alive, no turn yet today; \
             attic: stopped 2 h ago; shed: last heard from 3 days ago; 2 live copies, on 2 machines"
        );
        assert!(lines(&d).iter().any(|l| l.area == "copies"));
        assert!(lines(&d).iter().any(|l| l.area == ANSWERING && !l.ok));
        d["silent_copies"] = json!([{"name": "spare", "last_seen_ms": 1_700_000_000_000_u64}]);
        let quiet: Vec<_> = lines(&d)
            .into_iter()
            .filter(|l| l.area == "quiet copy")
            .collect();
        assert_eq!(
            quiet.len(),
            2,
            "neither the stopped nor the live copy needs a stop instruction"
        );
        assert!(quiet[0].says.starts_with("shed (build unknown)"));
        assert!(
            quiet[1]
                .says
                .starts_with("spare (build unknown), last heard from 2023")
        );
        assert!(
            quiet
                .iter()
                .all(|l| l.unread && l.says.contains("down --bundle <path>` there"))
        );
        d["copies"][0]["given_up"] =
            json!([{"what": "habit:pulse", "due": "2026-12-20T10:00:00Z"}]);
        let line = copies_line_in(&d);
        assert!(line.ok);
        assert!(line.says.starts_with(
            "mini (here): alive, last turn 2 min ago, gave up habit pulse due 2026-12-20T10:00:00Z \
             (a restart cut it off, and another copy may have finished it); studio"
        ));
        let red = |copies: Value| {
            let line = copies_line(&copies);
            assert!(!line.ok, "{copies}");
            line
        };

        // The other live copy has gone quiet: start only the one that said it stopped.
        let mut quiet = d["copies"].clone();
        quiet[1]["alive"] = json!(false);
        let line = red(quiet);
        assert_eq!(line.problem.as_deref(), Some("copies_too_few"));
        assert!(line.says.contains("Only mini is known to be alive"));
        let fix = line.fix.unwrap();
        assert!(fix.starts_with(
            "start the copy on attic with `ouro-v2 up` there. studio may be running with a late note"
        ));
        assert!(fix.contains("shed went quiet without saying it stopped"));
        assert_eq!(line.actor.as_deref(), Some("agent-runnable"));

        // Never another copy: which machine gets one is a person's call.
        let line = red(json!([here]));
        assert_eq!(line.problem.as_deref(), Some("copies_too_few"));
        assert!(
            line.says
                .contains("Only this copy has ever been heard from, so if mini goes down")
        );
        assert_eq!(line.actor.as_deref(), Some("human-choice"));
        assert!(
            line.fix
                .unwrap()
                .starts_with("add a copy on another machine")
        );

        // Two live copies on one machine, or one that can't tell its machine, aren't two.
        let mut shared = d["copies"].clone();
        shared[1]["host"] = json!("h1");
        let line = red(shared.clone());
        assert_eq!(line.problem.as_deref(), Some("copies_one_machine"));
        assert!(line.says.ends_with(
            "mini and studio run on one machine, so if it goes down, the agent goes dark"
        ));
        shared[1]["host"] = Value::Null;
        let line = red(shared);
        assert_eq!(line.problem.as_deref(), Some("copies_one_machine"));
        assert!(
            line.says
                .contains("studio can't tell which machine it runs on"),
            "{}",
            line.says
        );
        assert!(line.fix.unwrap().contains("/etc/machine-id"));

        // This copy unheard, then another unreadable.
        let mut unheard = d["copies"].clone();
        unheard[0]["alive"] = json!(false);
        let line = red(unheard);
        assert_eq!(line.problem.as_deref(), Some("copy_not_heard"));
        assert!(line.fix.unwrap().contains("ouro-v2 up"));
        let line = red(json!([]));
        assert!(line.says.starts_with("this copy has written no note."));

        // Its notes fail: git's words and since when, whatever the last one still looks like.
        let own = |why: &str, running: bool| {
            let mut data = json!({"copies": d["copies"], "running": running});
            data["local_copies"] = json!([{"here": true, "note_problem": why, "failed_since_ms": 1_797_760_800_000_u64}]);
            copies_line_in(&data)
        };
        let line = own("can't publish its note: remote: not that ref", true);
        assert!(!line.ok);
        assert_eq!(line.problem.as_deref(), Some("copy_not_heard"));
        assert!(
            line.says.contains(
                "This copy can't publish its note since 2026-12-20T10:00:00Z: remote: not that ref. "
            ),
            "{}",
            line.says
        );
        let fix = line.fix.unwrap();
        assert!(fix.contains("refs/ouro/copies/*") && !fix.contains("ouro-v2 up"));
        let line = own("can't publish its note: remote: not that ref", false);
        assert_eq!(line.fix.as_deref(), Some("start it with `ouro-v2 up`"));
        let line = own("no key to read or write notes", true);
        assert!(line.fix.unwrap().contains("ouro vault unlock"));
        let line = own("can't fetch the other copies' notes: fatal: no", true);
        assert_eq!(line.problem.as_deref(), Some("notes_out_of_reach"));
        // It runs and gives no answer, so doctor takes its note for old.
        let mut old = d["copies"].clone();
        old[0]["alive"] = json!(false);
        let line = copies_line_in(&json!({"copies": old, "running": true, "answers": false}));
        assert!(
            line.says
                .contains("This copy's daemon runs but didn't answer")
        );
        let fix = line.fix.unwrap();
        assert!(fix.contains("ouro-v2 restart") && !fix.contains("ouro-v2 up"));
        let line = copies_line_in(&json!({"copies": [], "running": true, "answers": true}));
        assert!(!line.says.contains("didn't answer"));
        assert!(!line.fix.unwrap().contains("ouro-v2 up"));

        let line = red(json!([{"name": "x", "here": false, "unreadable": true, "seen_s_ago": 5}]));
        assert!(line.fix.unwrap().contains("ouro vault unlock"));
    }

    #[test]
    fn one_copy_is_red_however_it_comes_to_be_alone() {
        let line = copies_line(&json!({"off": "sync_off"}));
        assert!(!line.ok);
        assert_eq!(line.problem.as_deref(), Some("copies_too_few"));
        assert!(
            line.says
                .starts_with("`sync` is off in agent.json, so this agent runs as one copy")
        );
        assert_eq!(line.actor.as_deref(), Some("human-choice"));
        assert!(
            line.fix
                .unwrap()
                .starts_with("turn on `sync` with a git remote")
        );
        let line = copies_line(&json!({"off": "no_remote"}));
        assert!(!line.ok);
        assert_eq!(line.problem.as_deref(), Some("copy_not_heard"));
        assert!(line.says.contains("no remote"));
        let line = copies_line(&json!({"off": "no_machine_id"}));
        assert!(!line.ok && line.says.contains("machine.json"));
        let mut d = data();
        d["copies"] = json!({"off": "sync_off"});
        assert!(lines(&d).iter().any(|l| l.area == "copies" && !l.ok));

        // It comes after every red line that stops the agent.
        d["diagnostics"] = json!([{"severity": "error", "code": "agent_name_invalid",
            "message": "agent.json names no agent", "repair": "name it", "actor": "agent-runnable"}]);
        let all = lines(&d);
        let red: Vec<&str> = all
            .iter()
            .filter(|l| !l.ok)
            .map(|l| l.area.as_str())
            .collect();
        assert!(red.contains(&"bundle"), "{red:?}");
        assert_eq!(red.last(), Some(&"copies"), "{red:?}");
    }

    #[test]
    fn the_teams_bot_line_is_green_only_for_a_live_proving_holder_with_a_ready_standby() {
        let copy = |machine: &str, name: &str, here: bool, alive: bool, teams: Value| {
            json!({"machine": machine, "name": name, "here": here, "alive": alive,
                "seen_s_ago": 5, "teams": teams})
        };
        let word = |offers: &str, verdict: Value| json!({"bot": "b1", "offers": offers, "points_at": "a-mini", "verdict": verdict});
        let held = json!({"kind": "held", "holder": "mini", "holder_machine": "m-mini",
            "answers": true, "proves": true});
        let line = |copies: Value| teams_bot_line(&copies);
        assert_eq!(line(json!([{"name": "mini", "here": true}])), None);

        let all = json!([
            copy(
                "m-mini",
                "mini",
                false,
                true,
                word("a-mini", json!({"kind": "here"}))
            ),
            copy(
                "m-studio",
                "studio",
                true,
                true,
                word("a-studio", held.clone())
            ),
            copy(
                "m-attic",
                "attic",
                false,
                false,
                word("a-attic", held.clone())
            ),
        ]);
        let green = line(all.clone()).unwrap();
        assert!(green.ok, "{}", green.says);
        assert_eq!(
            green.says,
            "mini holds it; if it goes down, studio (here) could take Teams by hand (the copies \
             don't move the bot themselves yet); attic: not heard from"
        );
        let mut d = data();
        d["copies"] = all.clone();
        assert!(lines(&d).iter().any(|l| l.area == "teams bot" && l.ok));

        // Mini and studio each read the bot as their own: neither is shown as holding it.
        let mut split = all.clone();
        split[1]["teams"] = word("a-studio", json!({"kind": "here"}));
        split[1]["teams"]["points_at"] = json!("a-studio");
        let said = line(split.clone()).unwrap();
        assert!(!said.ok);
        assert_eq!(
            said.says,
            "studio (here) and mini read different addresses for the bot, so nobody can tell which \
             copy holds it"
        );
        // A third copy that read something that is no Teams address counts too.
        let mut invalid = all.clone();
        invalid[2]["alive"] = json!(true);
        invalid[2]["teams"] =
            json!({"bot": "b1", "offers": "a-attic", "verdict": {"kind": "invalid"}});
        let said = line(invalid).unwrap();
        assert!(
            !said.ok
                && said
                    .says
                    .starts_with("studio (here) and attic read different")
        );
        // A read that failed, a copy not heard from and another bot's copy say nothing about it.
        for (field, value) in [("unread", json!(true)), ("bot", json!("b2"))] {
            let mut other = split.clone();
            other[0]["teams"][field] = value;
            let says = line(other).unwrap().says;
            assert!(!says.contains("different addresses"), "{says}");
        }
        split[0]["alive"] = json!(false);
        let says = line(split).unwrap().says;
        assert!(!says.contains("different addresses"), "{says}");

        // The holder is found by its machine, not by a name another copy may share.
        let mut twins = all.clone();
        twins[2]["name"] = json!("mini");
        twins.as_array_mut().unwrap().swap(0, 2);
        assert!(line(twins).unwrap().ok);

        // A dead holder is never green, even when its address answers.
        let mut dead = all.clone();
        dead[0]["alive"] = json!(false);
        let red = line(dead).unwrap();
        assert!(!red.ok);
        assert_eq!(
            red.says,
            "mini holds it, but not heard from; its address still answers"
        );

        // A holder whose setup or registration no longer matches what was read isn't trusted.
        for (key, value) in [("offers", json!("a-new")), ("bot", json!("b2"))] {
            let mut moved = all.clone();
            moved[0]["teams"][key] = value;
            let red = line(moved).unwrap();
            assert!(!red.ok, "{key}");
            assert!(
                red.says.starts_with("the copies don't agree"),
                "{}",
                red.says
            );
        }
        let mut unknown = all.clone();
        unknown[1]["teams"]["verdict"]["holder_machine"] = json!("m-gone");
        assert!(
            line(unknown)
                .unwrap()
                .says
                .starts_with("the copies don't agree")
        );

        // A standby that can't read the bot, or reads another bot, isn't ready.
        for (key, value, why) in [
            ("unread", json!(true), "can't read the bot"),
            ("bot", json!("b2"), "set up for another bot"),
            (
                "why",
                json!("other_controller"),
                "another job there moves the bot",
            ),
        ] {
            let mut standby = all.clone();
            standby[1]["teams"][key] = value;
            if key == "bot" {
                standby[1]["teams"]["verdict"] = json!({"kind": "here"});
                standby[1]["here"] = json!(false);
                standby[0]["here"] = json!(true);
            }
            let red = line(standby).unwrap();
            assert!(!red.ok, "{key}");
            assert!(
                red.says.contains(&format!(
                    "{why}; attic: not heard from), so Teams goes dark"
                )),
                "{key}: {}",
                red.says
            );
            assert_eq!(red.actor.as_deref(), Some("human-choice"));
        }

        let lost = json!({"kind": "lost", "holder": "mini", "holder_machine": "m-mini",
            "looks": 4, "first": "studio", "first_machine": "m-studio"});
        let mut down = all.clone();
        down[1]["teams"]["verdict"] = lost;
        let red = line(down).unwrap();
        assert_eq!(
            red.says,
            "Teams is down: mini's address stopped answering (4 looks from studio (here)); \
             studio is first in line for a handoff"
        );
        assert_eq!(red.actor.as_deref(), Some("human-choice"));
        let fix = red.fix.unwrap();
        assert!(
            fix.contains("decide whether to point it at studio's address"),
            "{fix}"
        );
        assert!(!fix.contains("az bot update"), "{fix}");

        let doubted = json!({"kind": "doubted", "holder": "mini", "holder_machine": "m-mini",
            "looks": 4, "because": "reached", "by": "attic"});
        let mut partial = all.clone();
        partial[1]["teams"]["verdict"] = doubted;
        assert_eq!(
            line(partial).unwrap().says,
            "mini's address fails from studio (here), but attic reaches it"
        );

        for (kind, says) in [
            (
                "unreadable",
                "studio (here) can't read where the bot points",
            ),
            (
                "unclaimed",
                "the bot points at an address no copy of this bot offers",
            ),
            (
                "ambiguous",
                "the bot points at an address more than one copy offers",
            ),
        ] {
            let mut odd = all.clone();
            odd[1]["teams"]["verdict"] = json!({"kind": kind});
            let red = line(odd).unwrap();
            assert_eq!((red.ok, red.says.as_str()), (false, says));
        }

        let unset = json!({"why": "not_set_up", "verdict": {"kind": "off"}});
        let mini = copy("m-mini", "mini", true, true, unset.clone());
        assert!(line(json!([mini.clone()])).is_none());
        let studio = copy("m-studio", "studio", false, true, unset);
        let red = line(json!([mini, studio])).unwrap();
        assert!(red.says.starts_with("no copy is set up to take Teams"));
        assert_eq!(red.actor.as_deref(), Some("human-choice"));
    }

    #[test]
    fn a_refusal_is_visible_with_its_advice_without_a_red_alert() {
        let mut d = data();
        let counters = imessage_health::RuntimeCounters {
            refused_turns: 1,
            ..Default::default()
        };
        let mut diagnostics = json!(imessage_health::runtime_diagnostics(
            &counters,
            std::path::Path::new("test.ouro"),
            0,
            &Default::default(),
            &ouro_core::redact::SecretRedactor::new(),
        ));
        diagnostics.as_array_mut().unwrap().push(json!({
            "severity":"warning","code":"turn_failed_recently","message":"an outage","repair":"wait"
        }));
        d["diagnostics"] = diagnostics;
        let shown = lines(&d);
        let line = shown.iter().find(|l| l.says.contains("refused")).unwrap();
        let printed = row(line, line.area.len());
        assert!(line.ok && printed.contains("Don't send the same request again"));
        eprintln!("{printed}");
        assert!(shown.iter().any(|l| !l.ok && l.says == "an outage"));
    }

    #[test]
    fn late_imessages_are_not_all_green_and_wake_no_one() {
        let mut d = data();
        d["senses"] = json!([{"sense": "imessage", "ok": true, "says": "connected"}]);
        d["checks"] = json!([]);
        d["diagnostics"] = json!([]);
        assert_eq!(render("a", &lines(&d))[0], "a: all green");
        let counters = imessage_health::RuntimeCounters {
            texts: imessage_health::ArrivedTexts {
                total: 40,
                late: 3,
                longest_wait_ms: Some(660_000),
                last_late_ms: Some(0),
                ..Default::default()
            },
            ..Default::default()
        };
        d["diagnostics"] = json!(imessage_health::runtime_diagnostics(
            &counters,
            std::path::Path::new("test.ouro"),
            600_000,
            &Default::default(),
            &ouro_core::redact::SecretRedactor::new(),
        ));
        let shown = lines(&d);
        assert!(shown.iter().all(|l| l.ok), "late texts wake no one");
        let printed = render("a", &shown);
        assert_eq!(printed[0], "a: nothing red, 1 unproven");
        let late = printed.iter().find(|l| l.contains("arrivals")).unwrap();
        assert!(late.contains("unproven  3 of 40 iMessages"), "{late}");
        assert!(late.contains("the longest took 11 min"), "{late}");
        assert!(late.contains("one still stuck on its way doesn't show"));
    }

    #[test]
    fn with_no_copy_set_up_the_teams_bot_line_names_v1s_loaded_tunnel_job_and_the_order_to_move_off_it()
     {
        let copy = |name: &str, here: bool, alive: bool, controller: Option<&str>| {
            let mut teams = json!({"why": "not_set_up", "verdict": {"kind": "off"}});
            if let Some(c) = controller {
                teams["controller"] = json!(c);
            }
            json!({"machine": format!("m-{name}"), "name": name, "here": here, "alive": alive,
                "seen_s_ago": 5, "teams": teams})
        };
        let line = |copies: Value| teams_bot_line(&copies).unwrap();

        let v1 = line(json!([
            copy("mini", true, true, Some("v1")),
            copy("studio", false, true, Some("none")),
        ]));
        assert!(!v1.ok);
        assert_eq!(v1.actor.as_deref(), Some("human-choice"));
        assert_eq!(
            v1.says,
            "no copy is set up to take Teams; launchd on mini (here) has v1's Teams tunnel job \
             (`bot.ouro.teams-tunnel`) loaded. That shows v1 can point the bot from there, not \
             that the bot points there now or that Teams works (the `teams` line checks \
             sense-teams)"
        );
        let fix = v1.fix.unwrap();
        let at = |what: &str| fix.find(what).unwrap_or_else(|| panic!("{what}: {fix}"));
        assert!(
            fix.starts_with("leave v1's job (`bot.ouro.teams-tunnel`) as it is while you prepare"),
            "{fix}"
        );
        let steps = [
            "1) give the machine (mini (here)) a stable public address",
            "2) its operator writes `~/.ouro-cli/teams-endpoint/<agent>.json`",
            "this line then says whether the address reaches sense-teams",
            "the copy can't report ready while v1's job (`bot.ouro.teams-tunnel`) is loaded",
            "3) cut over in one sitting: point the bot at the stable address",
            "check a message arrives through it",
            "then retire v1's job",
            "after which the copy reports ready",
        ];
        for pair in steps.windows(2) {
            assert!(at(pair[0]) < at(pair[1]), "{pair:?}: {fix}");
        }
        // It promises no unbroken service.
        for gap in [
            "Messages sent while the bot is switched can be missed",
            "stopping the job first takes Teams down while the bot still points at its tunnel",
            "it may point the bot back at its own tunnel when it restarts",
        ] {
            assert!(fix.contains(gap), "{gap}: {fix}");
        }
        for never in ["az bot", "launchctl bootout", "unload"] {
            assert!(!fix.contains(never), "{never}: {fix}");
        }
        // A lone copy speaks only for a loaded tunnel job; otherwise its `teams` line is enough.
        let lone = |c: Value| teams_bot_line(&json!([c]));
        assert_eq!(
            lone(copy("mini", true, true, Some("v1"))).unwrap().fix,
            Some(fix)
        );
        for quiet in [
            copy("mini", true, true, None),
            copy("mini", true, true, Some("none")),
            copy("mini", true, true, Some("unknown")),
            copy("mini", false, false, Some("v1")),
        ] {
            assert_eq!(lone(quiet.clone()), None, "{quiet}");
        }
        let studio = copy("studio", false, true, Some("none"));

        // A dead copy's word is old news; with nothing else known, the line is as it was.
        let dead = line(json!([
            copy("mini", false, false, Some("v1")),
            studio.clone()
        ]));
        assert_eq!(
            dead.says,
            "no copy is set up to take Teams, so nobody can tell whether the bot's address works"
        );
        for absent in [None, Some("none")] {
            let plain = line(json!([copy("mini", true, true, absent), studio.clone()]));
            assert_eq!(plain.says, dead.says, "{absent:?}");
        }

        // launchd can't be asked: no claim either way.
        let unknown = line(json!([copy("mini", true, true, Some("unknown")), studio]));
        assert_eq!(
            unknown.says,
            "no copy is set up to take Teams, and launchd on mini (here) can't be asked whether \
             v1's Teams tunnel job runs there, so this can't tell what points the bot"
        );
        assert!(unknown.fix.unwrap().starts_with(
            "check `launchctl list` on mini (here) for `bot.ouro.teams-tunnel` before changing anything"
        ));
        let both = line(json!([
            copy("mini", true, true, Some("v1")),
            copy("studio", false, true, Some("unknown")),
        ]));
        assert!(
            both.says
                .ends_with("; launchd on studio can't be asked about such jobs"),
            "{}",
            both.says
        );

        let other = line(json!([copy("mini", true, true, Some("other"))]));
        assert!(other.says.contains(
            "has a job with `teams-tunnel` in its label loaded, which may point the bot"
        ));
        assert!(
            other
                .fix
                .unwrap()
                .starts_with("find out what that job does before changing anything")
        );
    }

    #[test]
    fn the_teams_bot_line_tells_a_copy_set_up_while_v1s_tunnel_job_is_loaded_where_its_move_stands()
    {
        let copy = |name: &str, here: bool, teams: Value| {
            json!({"machine": format!("m-{name}"), "name": name, "here": here, "alive": true,
                "seen_s_ago": 5, "teams": teams})
        };
        let mini = |proved: bool, verdict: &str| {
            let mut w = json!({"bot": "b1", "offers": "a-mini", "points_at": "a-tunnel",
                "why": "other_controller", "controller": "v1", "proved": proved,
                "verdict": {"kind": verdict}});
            if !proved {
                w["unproved"] = json!("address_unproved");
            }
            if verdict == "here" {
                w["points_at"] = json!("a-mini");
            }
            w
        };
        let line = |w: Value| teams_bot_line(&json!([copy("mini", true, w)])).unwrap();

        // The address isn't proved: fix it first, and touch nothing else.
        let first = line(mini(false, "unclaimed"));
        assert_eq!(first.actor.as_deref(), Some("human-choice"));
        assert_eq!(
            first.says,
            "mini (here) is set up for Teams while launchd there still has v1's Teams tunnel job \
             (`bot.ouro.teams-tunnel`) loaded, and its stable address isn't proved yet: it \
             doesn't reach its sense-teams"
        );
        assert!(first.fix.unwrap().starts_with("make mini (here)'s stable address reach its sense-teams first; leave v1's Teams tunnel job"));
        // Already on the unproved address, the bot isn't to be left there as if it were fine.
        let on_it = line(mini(false, "here"));
        assert!(
            on_it.says.ends_with("; the bot points at that address"),
            "{}",
            on_it.says
        );
        assert!(!on_it.fix.unwrap().contains("the bot where it points"));

        // Proved, with the bot on no copy: the cutover, and its gap.
        let ready = line(mini(true, "unclaimed"));
        assert!(ready.says.ends_with(
            "so mini (here) can't report ready until it is retired; the bot points at an address no copy offers"
        ));
        let fix = ready.fix.unwrap();
        assert!(fix.starts_with("cut over in one sitting: point the bot at mini (here)'s stable address, check a message arrives through it, then retire v1's Teams tunnel job"), "{fix}");
        assert!(
            fix.contains("Messages sent while the bot is switched can be missed"),
            "{fix}"
        );
        // Never the old advice that ignores the job.
        assert!(
            !fix.contains("decide whether the copies should watch Teams"),
            "{fix}"
        );

        // The bot points at the stable address, and the job is still loaded.
        let half = line(mini(true, "here"));
        assert!(half.says.starts_with("the bot points at mini (here)'s stable address, which reaches its sense-teams, but launchd there still has"));
        assert!(
            half.fix
                .unwrap()
                .starts_with("check a message arrives through the stable address, then retire")
        );

        // A copy elsewhere moving off its job is named while the bot is on no copy.
        let elsewhere = json!([
            copy(
                "studio",
                true,
                json!({"bot": "b1", "offers": "a-studio", "points_at": "a-tunnel",
                "proved": true, "controller": "none", "verdict": {"kind": "unclaimed"}})
            ),
            copy("mini", false, mini(true, "unclaimed")),
        ]);
        let named = teams_bot_line(&elsewhere).unwrap();
        assert!(
            named
                .says
                .starts_with("mini's stable address reaches its sense-teams"),
            "{}",
            named.says
        );

        // Once the job is retired, the copy is judged as any other: one copy behind one stable
        // address.
        let mut done = mini(true, "here");
        done["why"] = json!(null);
        done["controller"] = json!("none");
        let after = line(done);
        assert!(after.ok);
        assert_eq!(
            after.says,
            "mini (here) holds it and its address reaches its sense-teams; no other copy is set up \
             for this bot, so none can take Teams over if it goes down"
        );
    }

    #[test]
    fn the_teams_bot_line_pairs_a_tunnel_copy_only_with_its_own_bot_and_never_hides_what_the_view_read()
     {
        let copy = |name: &str, here: bool, teams: Value| {
            json!({"machine": format!("m-{name}"), "name": name, "here": here, "alive": true,
                "seen_s_ago": 5, "teams": teams})
        };
        // mini is moving off v1's tunnel job; its own note says the bot points at it.
        let mini = |bot: &str| {
            copy(
                "mini",
                false,
                json!({"bot": bot, "offers": "a-mini", "points_at": "a-mini", "proved": true,
                    "why": "other_controller", "controller": "v1", "verdict": {"kind": "here"}}),
            )
        };
        // studio, here, read the bot itself.
        let studio = |verdict: Value, points_at: &str| {
            copy(
                "studio",
                true,
                json!({"bot": "b1", "offers": "a-studio", "points_at": points_at,
                    "verdict": verdict}),
            )
        };
        let line = |copies: Value| teams_bot_line(&copies).unwrap();
        let moving = "mini's stable address reaches its sense-teams";

        // A tunnel copy set up for another bot is never offered as this bot's way out.
        let red = line(json!([
            studio(json!({"kind": "unclaimed"}), "a-tunnel"),
            mini("b2")
        ]));
        assert_eq!(
            red.says,
            "the bot points at an address no copy of this bot offers"
        );
        assert!(!red.fix.unwrap().contains("mini"));
        let held = json!({"kind": "held", "holder": "mini", "holder_machine": "m-mini",
            "answers": true, "proves": false});
        let other = line(json!([studio(held.clone(), "a-mini"), mini("b2")]));
        assert!(!other.says.contains(moving), "{}", other.says);
        assert!(!other.ok);

        // What studio read comes first; mini's own word that the bot is on it never hides it.
        for (kind, says) in [
            (
                "unreadable",
                "studio (here) can't read where the bot points",
            ),
            (
                "invalid",
                "the bot points at something that isn't a Teams address",
            ),
            (
                "ambiguous",
                "the bot points at an address more than one copy offers",
            ),
        ] {
            let shown = line(json!([studio(json!({"kind": kind}), "a-mini"), mini("b1")]));
            assert!(shown.says.starts_with(says), "{kind}: {}", shown.says);
            assert!(!shown.ok);
        }
        let attic = copy(
            "attic",
            false,
            json!({"bot": "b1", "offers": "a-attic", "points_at": "a-attic",
                "verdict": {"kind": "here"}}),
        );
        let elsewhere = json!({"kind": "held", "holder": "attic", "holder_machine": "m-attic",
            "answers": true, "proves": true});
        let attics = line(json!([studio(elsewhere, "a-attic"), mini("b1"), attic]));
        assert!(
            attics
                .says
                .starts_with("attic holds it and its address reaches its sense-teams, but launchd on mini has v1's"),
            "{}",
            attics.says
        );
        assert!(!attics.ok);

        // studio read the bot on mini's address, so mini's move is where it stands.
        let on_mini = line(json!([studio(held.clone(), "a-mini"), mini("b1")]));
        assert!(
            on_mini.says.starts_with(
                "the bot points at mini's stable address, which reaches its sense-teams"
            ),
            "{}",
            on_mini.says
        );
        // A setup that changed since studio's read, either way round, is a disagreement.
        let mut moved = mini("b1");
        moved["teams"]["offers"] = json!("a-new");
        let changed = line(json!([studio(held, "a-mini"), moved]));
        assert!(
            changed.says.starts_with("the copies don't agree"),
            "{}",
            changed.says
        );
        let stale = line(json!([
            studio(json!({"kind": "unclaimed"}), "a-mini"),
            mini("b1")
        ]));
        assert!(
            stale.says.starts_with("the copies don't agree"),
            "{}",
            stale.says
        );
    }

    #[test]
    fn what_a_lone_copy_cant_read_is_what_the_teams_bot_line_says() {
        let lone = |teams: Value| {
            json!([{"machine": "m-mini", "name": "mini", "here": true, "alive": true,
                "seen_s_ago": 5, "teams": teams}])
        };
        // It is set up and its address works, but where the bot points can't be read: no advice to
        // move the bot or retire a job rests on that, whatever launchd has loaded.
        for controller in ["none", "v1", "other", "unknown"] {
            let mut teams = json!({"bot": "b1", "offers": "a-mini", "proved": true,
                "unread": true, "controller": controller, "verdict": {"kind": "unreadable"}});
            match controller {
                "none" => {}
                "unknown" => teams["why"] = json!("controller_unknown"),
                _ => teams["why"] = json!("other_controller"),
            }
            let line = teams_bot_line(&lone(teams)).unwrap();
            assert!(!line.ok);
            assert_eq!(line.says, "mini (here) can't read where the bot points");
            let fix = line.fix.unwrap();
            assert!(fix.starts_with("check that `az bot show` works"), "{fix}");
            assert!(
                !fix.contains("retire") && !fix.contains("point the bot"),
                "{fix}"
            );
        }

        // Its setup file is there but refused: it isn't told to write one, and nothing is hidden.
        for controller in ["none", "v1"] {
            let line = teams_bot_line(&lone(json!({"why": "setup_refused",
                "controller": controller, "verdict": {"kind": "off"}})))
            .unwrap();
            assert!(!line.ok);
            assert!(
                line.says.starts_with(
                    "no copy is set up to take Teams: the setup file on mini (here) is there but refused"
                ),
                "{}",
                line.says
            );
            let fix = line.fix.unwrap();
            assert!(fix.contains("writable by nobody else"), "{fix}");
            assert!(!fix.contains("retire"), "{fix}");
            assert_eq!(
                fix.contains("leave any such job"),
                controller == "v1",
                "{fix}"
            );
        }

        // The one copy known wrote a note this machine can't read: the copies line says so, and
        // nothing is claimed about Teams.
        let mut d = data();
        d["copies"] = json!([{"machine": "m-x", "name": "another copy", "here": false,
            "unreadable": true, "seen_s_ago": 5}]);
        let all = lines(&d);
        assert!(all.iter().all(|l| l.area != "teams bot"));
        assert!(all.iter().any(|l| l.area == "copies" && !l.ok));
    }

    #[test]
    fn a_copy_whose_note_or_setup_cant_be_read_keeps_the_teams_bot_line_from_green() {
        let mini = |points_at: &str, kind: &str| {
            json!({"machine": "m-mini", "name": "mini", "here": true, "alive": true,
                "seen_s_ago": 5, "teams": {"bot": "b1", "offers": "a-mini", "proved": true,
                "controller": "none", "points_at": points_at, "verdict": {"kind": kind}}})
        };
        let holder = mini("a-mini", "here");
        let unread = json!({"machine": "m-x", "name": "another copy", "here": false,
            "unreadable": true, "seen_s_ago": 5});
        let line = |copies: Value| teams_bot_line(&copies).unwrap();
        assert!(line(json!([holder])).ok);

        // The unread copy may offer the same address, with or without a ready standby.
        let held = json!({"kind": "held", "holder": "mini", "holder_machine": "m-mini"});
        let mut standby = mini("a-mini", "held");
        standby["teams"]["verdict"] = held;
        standby["name"] = json!("studio");
        standby["machine"] = json!("m-studio");
        standby["here"] = json!(false);
        standby["teams"]["offers"] = json!("a-studio");
        assert!(line(json!([holder, standby])).ok);
        for copies in [json!([holder, unread]), json!([holder, standby, unread])] {
            let red = line(copies);
            assert!(!red.ok);
            assert!(
                red.says.contains("another copy's note can't be read"),
                "{}",
                red.says
            );
            assert!(red.fix.unwrap().contains("ouro vault unlock"));
        }

        // An address no known copy offers may be the unread copy's: no cutover is advised.
        let mut moving = mini("a-tunnel", "unclaimed");
        moving["teams"]["why"] = json!("other_controller");
        moving["teams"]["controller"] = json!("v1");
        assert!(line(json!([moving])).fix.unwrap().starts_with("cut over"));
        let held_back = line(json!([moving, unread]));
        assert!(
            held_back.says.ends_with("so it may be that copy's"),
            "{}",
            held_back.says
        );
        assert!(
            held_back
                .fix
                .unwrap()
                .starts_with("leave the bot where it points")
        );

        // Nor is a job retired while the unread copy may offer the address the bot is on.
        let mut on_it = moving.clone();
        on_it["teams"]["points_at"] = json!("a-mini");
        on_it["teams"]["verdict"] = json!({"kind": "here"});
        assert!(
            line(json!([on_it]))
                .fix
                .unwrap()
                .starts_with("check a message")
        );
        let unsure = line(json!([on_it, unread]));
        assert!(
            unsure.says.contains("another copy's note can't be read"),
            "{}",
            unsure.says
        );
        assert!(unsure.fix.unwrap().starts_with("retire no tunnel job yet"));

        // With v1's job loaded and no setup file, the unread note may hide a copy that is set up.
        let bare = json!({"machine": "m-mini", "name": "mini", "here": true, "alive": true,
            "teams": {"why": "not_set_up", "controller": "v1", "verdict": {"kind": "off"}}});
        assert!(
            line(json!([bare, unread]))
                .says
                .starts_with("no copy whose note can be read")
        );

        // A second copy with a refused setup was meant to be one: not a lone copy by choice.
        let refused = json!({"machine": "m-attic", "name": "attic", "here": false, "alive": true,
            "seen_s_ago": 5, "teams": {"why": "setup_refused", "verdict": {"kind": "off"}}});
        let red = line(json!([holder, refused]));
        assert!(!red.ok);
        assert!(
            red.says.contains("attic: its Teams setup is refused"),
            "{}",
            red.says
        );
    }

    #[test]
    fn a_tunnel_job_loaded_on_any_live_copy_is_never_left_out_of_the_teams_bot_line() {
        let copy = |name: &str, alive: bool, teams: Value| {
            json!({"machine": format!("m-{name}"), "name": name, "here": name == "studio",
                "alive": alive, "seen_s_ago": 5, "teams": teams})
        };
        let studio = |points_at: &str, verdict: Value| {
            json!({"bot": "b1", "offers": "a-studio", "proved": true, "controller": "none",
                "points_at": points_at, "verdict": verdict})
        };
        let bare = |controller: &str| json!({"why": "not_set_up", "controller": controller, "verdict": {"kind": "off"}});
        let line = |copies: Value| teams_bot_line(&copies).unwrap();
        let here = studio("a-studio", json!({"kind": "here"}));
        let unclaimed = studio("a-tunnel", json!({"kind": "unclaimed"}));
        let v1 = "launchd on mini has v1's Teams tunnel job (`bot.ouro.teams-tunnel`) loaded";

        // studio holds the bot, and mini's job may take it back.
        let held = line(json!([
            copy("studio", true, here.clone()),
            copy("mini", true, bare("v1"))
        ]));
        assert!(!held.ok);
        assert!(held.says.contains(v1), "{}", held.says);
        assert!(
            held.fix
                .unwrap()
                .contains("then retire v1's Teams tunnel job")
        );
        // A job known by its label alone may be the stable address's own tunnel.
        let other = line(json!([
            copy("studio", true, here.clone()),
            copy("mini", true, bare("other"))
        ]));
        assert!(!other.ok);
        assert!(
            other
                .fix
                .unwrap()
                .starts_with("find out what that job does first")
        );
        // A dead copy's job is old news.
        assert!(
            line(json!([
                copy("studio", true, here.clone()),
                copy("mini", false, bare("v1"))
            ]))
            .ok
        );
        // A standby still on its job has its setup file already: the job is what is left.
        let standby = json!({"bot": "b1", "offers": "a-mini", "points_at": "a-studio",
            "proved": true, "why": "other_controller", "controller": "v1",
            "verdict": {"kind": "held", "holder": "studio", "holder_machine": "m-studio"}});
        let left = line(json!([
            copy("studio", true, here.clone()),
            copy("mini", true, standby)
        ]));
        assert!(!left.ok);
        assert!(!left.fix.unwrap().contains("its operator writes"));

        // The bot is on no copy: over to the ready one, and only then the job.
        let over = line(json!([
            copy("studio", true, unclaimed.clone()),
            copy("mini", true, bare("v1"))
        ]));
        assert!(over.says.contains(v1), "{}", over.says);
        let fix = over.fix.unwrap();
        assert!(
            fix.starts_with("find out which bot that job moves first"),
            "{fix}"
        );
        assert!(fix.contains("cut over in one sitting: point the bot at studio (here)'s address, check a message arrives through it, then retire"), "{fix}");
        let mut unproved = unclaimed;
        unproved["why"] = json!("address_unproved");
        let wait = line(json!([
            copy("studio", true, unproved),
            copy("mini", true, bare("v1"))
        ]));
        let fix = wait.fix.unwrap();
        assert!(fix.starts_with("leave v1's Teams tunnel job"), "{fix}");
        assert!(
            fix.contains("studio (here): its address doesn't reach its sense-teams"),
            "{fix}"
        );

        // The only copy set up is down.
        let down = line(json!([
            copy("studio", false, here.clone()),
            copy("mini", true, bare("v1"))
        ]));
        assert!(down.fix.unwrap().contains(v1));

        // Another bot's job is that bot's: it is no reason for red here, and nobody is told to
        // retire it.
        let theirs = json!({"bot": "b2", "offers": "a-mini", "points_at": "a-tunnel",
            "proved": true, "why": "other_controller", "controller": "v1",
            "verdict": {"kind": "unclaimed"}});
        let apart = line(json!([
            copy("studio", true, here.clone()),
            copy("mini", true, theirs)
        ]));
        assert!(apart.ok, "{}", apart.says);
        assert!(
            apart.says.ends_with(
                "mini: set up for another bot, which the tunnel job loaded there is taken to move"
            ),
            "{}",
            apart.says
        );

        // A job is no reason to hide a note that can't be read, which may offer the same address.
        let unread = json!({"machine": "m-x", "name": "another copy", "here": false,
            "unreadable": true, "seen_s_ago": 5});
        let hidden = line(json!([
            copy("studio", true, here.clone()),
            copy("mini", true, bare("v1")),
            unread
        ]));
        assert!(
            hidden.says.contains("another copy's note can't be read"),
            "{}",
            hidden.says
        );
        assert!(!hidden.fix.unwrap().contains("retire"));

        // Where launchd can't be asked, a job may be loaded.
        let unasked = line(json!([
            copy("studio", true, here.clone()),
            copy("mini", true, bare("unknown"))
        ]));
        assert!(!unasked.ok);
        assert!(
            unasked.says.contains("launchd on mini can't be asked"),
            "{}",
            unasked.says
        );

        // A copy that took up the holder's own address since it looked.
        let twin = studio("a-studio", json!({"kind": "here"}));
        let two = line(json!([
            copy("studio", true, here),
            copy("attic", true, twin)
        ]));
        assert_eq!(
            two.says,
            "the bot points at an address more than one copy offers"
        );
    }

    #[test]
    fn the_teams_bot_line_says_when_a_copys_model_refuses_its_sign_in() {
        let copy = |name: &str, teams: Value| {
            json!({"machine": format!("m-{name}"), "name": name, "here": name == "mini",
                "alive": true, "seen_s_ago": 5, "teams": teams})
        };
        let refused = |points_at: &str, why: &str, controller: &str, kind: &str| {
            json!({"bot": "b1", "offers": "a-mini", "proved": true, "points_at": points_at,
                "why": why, "model_login_rejected": true, "controller": controller,
                "verdict": {"kind": kind}})
        };
        let line = |copies: Value| teams_bot_line(&copies).unwrap();
        let studio = copy(
            "studio",
            json!({"bot": "b1", "offers": "a-studio", "proved": true, "points_at": "a-mini",
                "controller": "none", "verdict": {"kind": "held", "holder": "mini",
                "holder_machine": "m-mini", "answers": true}}),
        );
        let holds = refused("a-mini", "sense_unhealthy", "none", "here");
        let red = line(json!([copy("mini", holds.clone()), studio.clone()]));
        assert!(!red.ok);
        assert!(
            red.says
                .starts_with("mini (here) holds it, but the model provider refuses its sign-in"),
            "{}",
            red.says
        );
        // A standby in that state has its setup file already, whether the holder works or is lost.
        let mut standby = holds.clone();
        standby["points_at"] = json!("a-studio");
        standby["verdict"] = json!({"kind": "held", "holder": "studio",
            "holder_machine": "m-studio", "answers": true});
        let mut holder = studio;
        holder["teams"]["points_at"] = json!("a-studio");
        holder["teams"]["verdict"] = json!({"kind": "here"});
        let waits = line(json!([copy("mini", standby.clone()), holder]));
        standby["verdict"] = json!({"kind": "lost", "holder": "studio",
            "holder_machine": "m-studio", "looks": 3});
        let mut dead = holder;
        dead["alive"] = json!(false);
        let lost = line(json!([copy("mini", standby.clone()), dead.clone()]));
        // Named by a look from before it was refused.
        standby["verdict"]["first"] = json!("mini");
        standby["verdict"]["first_machine"] = json!("m-mini");
        let stale = line(json!([copy("mini", standby), dead]));
        assert!(!stale.says.contains("is first in line"), "{}", stale.says);
        for down in [&lost, &stale] {
            assert!(down.says.starts_with("Teams is down"), "{}", down.says);
        }
        for red in [waits, lost, stale] {
            assert!(!red.ok);
            let fix = red.fix.unwrap();
            assert!(fix.starts_with("renew the model sign-in on mini"), "{fix}");
        }
        // Its sends or its link failing is another fault, and the first to fix.
        let mut both = holds;
        both["proved"] = json!(false);
        both["unproved"] = json!("sense_unhealthy");
        let red = line(json!([copy("mini", both)]));
        assert!(
            red.says.contains("isn't linked or can't send"),
            "{}",
            red.says
        );

        // Nobody is told to cut over to a copy that would answer nobody, or to finish such a move.
        for (points_at, kind) in [("a-tunnel", "unclaimed"), ("a-mini", "here")] {
            let moving = refused(points_at, "other_controller", "v1", kind);
            let red = line(json!([copy("mini", moving)]));
            assert!(!red.ok);
            assert!(
                red.says.contains("refuses its sign-in"),
                "{kind}: {}",
                red.says
            );
            let fix = red.fix.unwrap();
            assert!(fix.starts_with("renew the sign-in on mini (here)"), "{fix}");
            assert!(
                !fix.contains("retire") && !fix.contains("point the bot at"),
                "{fix}"
            );
        }
    }

    #[test]
    fn a_failed_turn_is_red_for_hours_and_then_only_mentioned() {
        let work = |hours: u64| {
            let mut d = data();
            d["diagnostics"] = json!([{"severity": "warning", "code": "turn_failed_recently",
                "message": "1 turn(s) failed in the last 24 h", "repair": "fix it",
                "actor": "agent-runnable"}]);
            let hour = 60 * 60 * 1_000;
            d["self_healing"] = json!({"checked_at_ms": 100 * hour,
                "failed_turns": {"latest_started_ms": (100 - hours) * hour}});
            lines(&d).into_iter().find(|l| l.area == "work").unwrap()
        };
        assert!(!work(2).ok);
        let old = work(13);
        assert!(old.ok);
        assert_eq!(old.says, "nothing stuck; 1 turn(s) failed in the last 24 h");
    }

    #[test]
    fn the_peers_line_is_red_when_one_is_dark_or_none_is_on_another_machine() {
        let with = |peers: Value| {
            let mut d = data();
            d["peers"] = json!({"peers": peers});
            lines(&d).into_iter().find(|l| l.area == "peers").unwrap()
        };
        let ok = with(json!([
            {"name": "Ouroboros", "host": "aris-mac-mini", "dark": false},
            {"name": "Butler", "host": "sanctuary", "dark": false},
        ]));
        assert!(ok.ok);
        assert_eq!(
            ok.says,
            "watching Ouroboros on aris-mac-mini, Butler on sanctuary"
        );

        let read = with(json!([
            {"name": "Ouroboros", "host": "aris-mac-mini", "dark": false,
             "doctor_read_ago_ms": 12 * 60_000, "doctor_error": null},
            {"name": "Butler", "host": "sanctuary", "dark": false,
             "doctor_read_ago_ms": null, "doctor_error": "ssh sanctuary: timed out"},
        ]));
        assert!(read.ok, "a machine this one can't ssh into is not red");
        assert_eq!(
            read.says,
            "watching Ouroboros on aris-mac-mini (its doctor read 12m ago), \
             Butler on sanctuary (its doctor not read: ssh sanctuary: timed out)"
        );

        let dark = with(json!([
            {"name": "Ouroboros", "host": "aris-mac-mini", "dark": true, "fix": "ssh in"},
            {"name": "Butler", "host": "sanctuary", "dark": false},
        ]));
        assert!(!dark.ok);
        assert!(dark.says.starts_with("dark: Ouroboros on aris-mac-mini;"));
        assert_eq!(dark.fix.as_deref(), Some("ssh in"));
        assert_eq!(dark.actor.as_deref(), Some("agent-runnable"));

        let cut_off = with(json!([
            {"name": "Ouroboros", "host": "aris-mac-mini", "dark": false, "link_broken": true,
             "fix": "check the proxy"},
        ]));
        assert!(!cut_off.ok);
        assert!(
            cut_off
                .says
                .starts_with("link broken: Ouroboros on aris-mac-mini; its daemon runs")
        );
        assert_eq!(cut_off.fix.as_deref(), Some("check the proxy"));
        assert_eq!(cut_off.problem.as_deref(), Some(PEER_DARK));

        let one = |elsewhere: Value, error: Value| {
            with(
                json!([{"name": "Slugger", "host": "127.0.0.1", "dark": false,
                "elsewhere": elsewhere, "error": error}]),
            )
        };
        let proxied = one(json!(true), json!(null));
        assert!(proxied.ok);
        assert_eq!(proxied.says, "watching Slugger");
        let local = one(json!(false), json!(null));
        assert!(!local.ok);
        assert!(local.says.contains("no agent on another machine notices"));
        let far = peers_line(&json!({"peers": [], "relay_only": 2}));
        assert!(far.ok);
        assert!(far.says.contains("2 reached only through the relay"));
        let silent = one(json!(null), json!("connection refused"));
        assert!(!silent.ok);
        assert_eq!(
            silent.says,
            "can't tell if any A2A peer is on another machine: Slugger didn't answer (connection refused)"
        );
        let old = one(json!(null), json!(null));
        assert!(!old.ok);
        assert!(
            old.says
                .ends_with("Slugger answered without a machine id to compare")
        );
        let mixed = with(json!([
            {"name": "Slugger", "host": "127.0.0.1", "dark": false, "elsewhere": true},
            {"name": "Butler", "host": "sanctuary", "dark": false, "error": "timed out"},
        ]));
        assert!(mixed.ok);
        assert_eq!(
            mixed.says,
            "watching Slugger; Butler on sanctuary didn't answer (timed out)"
        );
        let own_name = with(json!([
            {"name": "me", "host": "this-mac", "dark": false, "elsewhere": false},
        ]));
        assert!(!own_name.ok, "a tailnet name can be this machine's own");
        let proxy_dark = with(json!([{"name": "Slugger", "host": "127.0.0.1", "dark": true}]));
        assert!(proxy_dark.says.starts_with("dark: Slugger;"));
        assert!(
            with(json!([])).ok,
            "an agent with no peers yet is not a fleet on one machine"
        );
        assert!(
            !lines(&data()).iter().any(|l| l.area == "peers"),
            "no line without the A2A sense"
        );
    }
}
