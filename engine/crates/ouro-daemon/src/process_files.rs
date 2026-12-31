//! The daemon's own open-file allowance, never a machine or launchd setting.

use serde_json::Value;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use serde_json::json;

#[cfg(unix)]
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

#[cfg(unix)]
fn raised(mut limit: Rlimit) -> Rlimit {
    // Issue #5216, Ari 2026-12-29: 256 failed during a busy beat; 10,240 worked in
    // the isolated probe. This is headroom, not a measured upper bound on daemon use.
    let desired = limit.maximum.unwrap_or(10_240).min(10_240);
    if limit.current.is_some_and(|current| current < desired) {
        limit.current = Some(desired);
    }
    limit
}

/// Called by the foreground CLI entry point before it starts any daemon threads.
/// An unlimited or already higher soft limit stays; the hard limit is never changed.
pub fn raise_soft_limit() -> Result<(), String> {
    #[cfg(unix)]
    {
        let before = getrlimit(Resource::Nofile);
        let after = raised(before);
        if after != before {
            setrlimit(Resource::Nofile, after).map_err(|e| {
                format!(
                    "cannot raise the daemon's open-file soft limit from {:?} to {:?} \
                     (hard limit {:?}, unchanged): {e}",
                    before.current, after.current, before.maximum
                )
            })?;
        }
    }
    Ok(())
}

/// Taken in the process answering the live control request, not its CLI reader.
/// `null` limits mean unlimited. An unreadable count is not zero.
pub fn snapshot() -> Option<Value> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let limit = getrlimit(Resource::Nofile);
        let directory = if cfg!(target_os = "linux") {
            "/proc/self/fd"
        } else {
            "/dev/fd"
        };
        let count = std::fs::read_dir(directory).and_then(|mut entries| {
            let count = entries.try_fold(0_u64, |n, entry| entry.map(|_| n + 1))?;
            // The enumeration holds one descriptor of its own, closed when it returns.
            count.checked_sub(1).ok_or_else(|| {
                std::io::Error::other("descriptor directory did not include its reader")
            })
        });
        let mut data = json!({
            "pid": std::process::id(),
            "soft_limit": limit.current,
            "hard_limit": limit.maximum,
        });
        match count {
            Ok(open) => data["open"] = json!(open),
            Err(error) => {
                data["open"] = Value::Null;
                data["error"] = json!(format!("cannot count the daemon's open files: {error}"));
            }
        }
        Some(data)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn headroom_respects_the_hard_limit_and_never_lowers_an_existing_allowance() {
        for (current, maximum, expected) in [
            (Some(256), Some(512), Some(512)),
            (Some(256), Some(256), Some(256)),
            (Some(256), None, Some(10_240)),
            (Some(256), Some(20_000), Some(10_240)),
            (Some(20_000), Some(20_000), Some(20_000)),
            (None, None, None),
        ] {
            assert_eq!(
                raised(Rlimit { current, maximum }),
                Rlimit {
                    current: expected,
                    maximum
                }
            );
        }
    }
}
