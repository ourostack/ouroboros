use crate::error::{ArcError, Result};
use sha2::{Digest, Sha256};
use std::path::Path;

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub(crate) fn to_i64(v: u64, what: &'static str) -> Result<i64> {
    i64::try_from(v).map_err(|_| ArcError::Invalid {
        what,
        detail: format!("{v} does not fit in a signed 64-bit column"),
    })
}

pub(crate) fn from_i64(v: i64, table: &str, id: &str, column: &str) -> Result<u64> {
    u64::try_from(v).map_err(|_| ArcError::CorruptRow {
        table: table.into(),
        id: id.into(),
        detail: format!("negative value {v} in column `{column}`"),
    })
}

/// Rejects empty ids and anything that could escape a directory when exported.
pub(crate) fn validate_id(what: &'static str, id: &str) -> Result<()> {
    let bad = |detail: &str| ArcError::Invalid {
        what,
        detail: format!("`{id}`: {detail}"),
    };
    if id.is_empty() {
        return Err(bad("must not be empty"));
    }
    if id.contains('\\') || id.contains('\0') || id.chars().any(char::is_control) {
        return Err(bad("contains a backslash or control character"));
    }
    if id.starts_with('/') || id.ends_with('/') {
        return Err(bad("must be a relative path"));
    }
    if id.split('/').any(|c| c.is_empty() || c == "." || c == "..") {
        return Err(bad("contains an empty, `.` or `..` component"));
    }
    if id.starts_with('.') || id.contains("/.") {
        return Err(bad("components must not start with `.`"));
    }
    Ok(())
}

/// `YYYY-MM-DD` (UTC) for a millisecond epoch timestamp.
pub fn day_from_ms(ms: u64) -> String {
    let days = i64::try_from(ms / 86_400_000).unwrap_or(0);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

pub(crate) fn is_day(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            _ => c.is_ascii_digit(),
        })
}

pub(crate) fn write_atomic(bundle: &Path, path: &Path, bytes: &[u8]) -> Result<()> {
    use crate::error::io_err;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| io_err(parent, e))?;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.tmp-ouro"));
    std::fs::write(&tmp, bytes).map_err(|e| io_err(&tmp, e))?;
    let saving = crate::Saving::of(bundle, path);
    std::fs::rename(&tmp, path).map_err(|e| io_err(path, e))?;
    saving.made(bytes);
    Ok(())
}

pub(crate) fn pretty_json(value: &serde_json::Value) -> Result<String> {
    let mut s = serde_json::to_string_pretty(value)?;
    s.push('\n');
    Ok(s)
}
