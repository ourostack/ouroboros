//! The OCI container backend (`docker` or `podman`): `--network none`, a read-only root
//! filesystem, dropped capabilities, and bind mounts for exactly the declared allowlists.

use crate::exec::{self, ContainerHandle, Launch};
use crate::paths;
use crate::probe::{ContainerObservation, ContainerProbe};
use crate::spec::{
    BackendKind, CommandSpec, ContainerConfig, NetworkScope, SandboxError, SandboxSpec,
};
use ouro_core::exec::OutputOnceEnded;
use ouro_core::{CancelToken, OsRng, random_hex};
use std::path::Path;
use std::process::Command;

#[cfg(unix)]
fn writable_by(path: &Path, (uid, gid): (u32, u32)) -> bool {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    let mode = metadata.permissions().mode();
    let required = if uid == metadata.uid() {
        0o300
    } else if gid == metadata.gid() {
        0o030
    } else {
        0o003
    };
    mode & required == required
}

/// Where a host path appears inside the container. Unix paths are mounted at the same place;
/// a Windows `C:\a\b` becomes `/c/a/b` (the form Docker Desktop and Podman machines accept).
pub fn container_path(host: &Path) -> String {
    let text = host.to_string_lossy().replace('\\', "/");
    let bytes = text.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        return format!("/{drive}{}", &text[2..]);
    }
    text
}

/// The full argument vector for `<runtime> ...`; pure so tests can pin the isolation flags.
pub fn args(
    config: &ContainerConfig,
    spec: &SandboxSpec,
    cmd: &CommandSpec,
    name: &str,
    user: Option<(u32, u32)>,
) -> Result<Vec<String>, SandboxError> {
    if spec.network == NetworkScope::Loopback {
        return Err(SandboxError::Unavailable {
            missing: vec!["container: loopback-only network cannot be expressed".into()],
        });
    }
    #[cfg(unix)]
    if let (Some(temp), Some(user)) = (&spec.temp_dir, user)
        && !writable_by(temp, user)
    {
        return Err(SandboxError::InvalidSpec(format!(
            "session temp folder {} is not writable by the container user",
            temp.display()
        )));
    }
    let resolved = paths::resolve(spec)?;
    let mut a: Vec<String> = [
        "run",
        "--rm",
        "--init",
        "--name",
        name,
        "--read-only",
        "--cap-drop",
        "ALL",
        "--security-opt",
        "no-new-privileges",
        "--pids-limit",
        "512",
        "--tmpfs",
        "/tmp:rw,noexec,nodev,nosuid,size=64m",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    if spec.network != NetworkScope::Unrestricted {
        a.extend(["--network".into(), "none".into()]);
    }
    if let Some(bytes) = spec.limits.memory_bytes {
        a.extend(["--memory".into(), bytes.to_string()]);
    }
    if let Some((uid, gid)) = user {
        a.extend(["--user".into(), format!("{uid}:{gid}")]);
    }
    for p in &resolved.read {
        if !resolved.write.contains(p) {
            a.extend([
                "-v".into(),
                format!("{}:{}:ro", p.display(), container_path(p)),
            ]);
        }
    }
    for p in &resolved.write {
        a.extend([
            "-v".into(),
            format!("{}:{}:rw", p.display(), container_path(p)),
        ]);
    }
    a.extend(["-w".into(), container_path(&cmd.cwd)]);
    for (k, v) in &cmd.env {
        a.extend(["-e".into(), format!("{k}={v}")]);
    }
    if let Some(temp) = &spec.temp_dir {
        let temp = crate::canonical(temp)?;
        let mapped = container_path(&temp);
        a.extend(
            crate::temp_env(Path::new(&mapped), false)
                .into_iter()
                .flat_map(|(key, value)| ["-e".into(), format!("{key}={value}")]),
        );
    }
    a.push(config.image.clone());
    a.push(cmd.program.clone());
    a.extend(cmd.args.iter().cloned());
    Ok(a)
}

#[cfg(unix)]
fn owner_of(path: &Path) -> Option<(u32, u32)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| (m.uid(), m.gid()))
}

#[cfg(not(unix))]
fn owner_of(_path: &Path) -> Option<(u32, u32)> {
    None
}

pub fn prepare(
    config: &ContainerConfig,
    spec: &SandboxSpec,
    cmd: &CommandSpec,
) -> Result<Launch, SandboxError> {
    let name = cmd
        .container_name
        .clone()
        .unwrap_or_else(|| format!("ouro-{}", random_hex(&OsRng, 8)));
    let argv = args(config, spec, cmd, &name, owner_of(&cmd.cwd))?;
    let mut command = Command::new(config.runtime.binary());
    command.args(argv);
    Ok(Launch {
        command,
        #[cfg(windows)]
        windows_shell_source: None,
        backend: BackendKind::Container {
            runtime: config.runtime,
        },
        container: Some(ContainerHandle {
            runtime: config.runtime,
            name,
        }),
    })
}

fn succeeds(runtime: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(runtime).args(args).output_once_ended().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub struct RealContainerProbe;

impl ContainerProbe for RealContainerProbe {
    fn observe(&self, config: &ContainerConfig) -> ContainerObservation {
        let mut o = ContainerObservation::default();
        let runtime = config.runtime.binary();
        o.runtime_ready = succeeds(runtime, &["version", "--format", "{{.Server.Version}}"])
            .is_some_and(|v| !v.is_empty());
        if !o.runtime_ready {
            return o;
        }
        o.image_present = succeeds(
            runtime,
            &["image", "inspect", "--format", "ok", &config.image],
        )
        .is_some();
        if !o.image_present {
            return o;
        }
        let root = std::env::temp_dir().join(format!("ouro-canary-ctr-{}", random_hex(&OsRng, 8)));
        if std::fs::create_dir_all(&root).is_err() {
            o.detail = "container canary scratch directory failed".into();
            return o;
        }
        let spec = SandboxSpec::locked_down("canary")
            .writes(root.clone())
            .timeout_ms(60_000)
            .container(crate::spec::ContainerPolicy::Only(config.clone()));
        let mount = root.canonicalize().unwrap_or(root.clone());
        let script = format!(
            "touch /ouro-canary 2>/dev/null && echo ROOT_RW\n\
             touch '{m}/w' 2>/dev/null && echo BIND_OK\n\
             echo NETS:$(ls /sys/class/net 2>/dev/null | tr '\\n' ' ')\n\
             echo DONE",
            m = container_path(&mount)
        );
        let cmd = CommandSpec::new("sh", &["-c", &script], mount.clone());
        if let Ok(launch) = prepare(config, &spec, &cmd)
            && let Ok(out) = exec::run(launch, false, &spec.limits, &CancelToken::new(), None)
        {
            let has = |t: &str| out.stdout.lines().any(|l| l == t);
            o.rootfs_read_only = has("DONE") && !has("ROOT_RW") && has("BIND_OK");
            o.network_none = out
                .stdout
                .lines()
                .find_map(|l| l.strip_prefix("NETS:"))
                .is_some_and(|nets| nets.split_whitespace().all(|n| n == "lo"));
            if !has("DONE") {
                o.detail = format!("container canary did not finish: {}", out.stderr.trim());
            }
        }
        let _ = std::fs::remove_dir_all(&root);
        o
    }
}
