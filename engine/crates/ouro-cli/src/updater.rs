//! Native SHA-256-verified self-updater (`ouro-v2 update`) fetching `v2-*` GitHub Releases.
//!
//! Replaces the legacy Node v1 updater with a fail-closed Rust implementation:
//! - detects the current OS/arch release target (`aarch64-apple-darwin`, `x86_64-apple-darwin`,
//!   `aarch64-unknown-linux-gnu`, `x86_64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`),
//! - queries GitHub Releases over HTTPS for the latest `v2-*` release (or `--version <tag>`),
//! - verifies the downloaded archive against `SHA256SUMS.txt` in constant time (fail-closed!),
//! - stages extracted binaries (`ouro-v2` + `sense-*`) inside `--install-dir` and swaps them
//!   atomically with `.bak` rollback on error.

use crate::previous::{self, Hold};
use ouro_core::redact::SecretRedactor;
use ouro_core::{Clock, OsRng, SystemClock, random_hex};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{OnceLock, mpsc};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

#[cfg(test)]
#[path = "build_code.rs"]
mod code;
#[path = "build_source.rs"]
mod source;

#[path = "release_priority.rs"]
pub(crate) mod priority;

// 60 s: worker for #4858 12-29, over a comparison page's 40 s through `gh` on a busy Mac;
// guess, not measured beyond that Mac.
const GH_LIMIT: Duration = Duration::from_secs(60);
pub const DEFAULT_REPO: &str = "ourostack/ouroboros";
pub(crate) const NOT_INSTALLED: &str = "not_installed";
const MAX_API_BYTES: usize = 4 * 1024 * 1024;
/// How a page of a long GitHub comparison is asked for, before its number.
const PAGE: &str = "?per_page=100&page=";
const MAX_API_REDIRECTS: usize = 5;
// 4 KiB: agent on issue 4272 12-27, room for any one line `gh` prints when it fails; guess, not
// measured.
const MAX_GH_LINE_BYTES: u64 = 4 * 1024;
const MAX_CHECKSUMS_BYTES: usize = 256 * 1024;
const MAX_ARCHIVE_BYTES: usize = 256 * 1024 * 1024;
const CHECKSUMS_ASSET_NAME: &str = "SHA256SUMS.txt";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseTarget {
    pub triple: &'static str,
    pub archive_ext: &'static str,
    pub exe_suffix: &'static str,
}

impl ReleaseTarget {
    pub fn archive_name(&self, tag: &str) -> String {
        format!("ouro-v2-{tag}-{}.{}", self.triple, self.archive_ext)
    }

    pub fn main_binary_name(&self) -> String {
        format!("ouro-v2{}", self.exe_suffix)
    }
}

/// The native file to replace; release archives keep their shipping name.
pub(crate) fn installed_binary_name(executable: &Path, exe_suffix: &str) -> String {
    let ouro = format!("ouro{exe_suffix}");
    if executable
        .file_name()
        .is_some_and(|name| name == ouro.as_str())
    {
        ouro
    } else {
        format!("ouro-v2{exe_suffix}")
    }
}

fn current_executable() -> Result<PathBuf, String> {
    // Resolve compatibility links once; on Linux our inode follows self-replacement renames.
    static EXECUTABLE: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    EXECUTABLE
        .get_or_init(|| {
            let executable = std::env::current_exe()
                .map_err(|e| format!("cannot locate the running native binary: {e}"))?;
            executable
                .canonicalize()
                .map_err(|e| format!("cannot resolve the running native binary: {e}"))
        })
        .clone()
}

pub(crate) fn current_main_binary() -> Result<String, String> {
    current_executable()
        .map(|executable| installed_binary_name(&executable, std::env::consts::EXE_SUFFIX))
}

fn verify_native_destination(dir: &Path, main: &str) -> Result<(), String> {
    if main != format!("ouro{}", std::env::consts::EXE_SUFFIX) {
        return Ok(());
    }
    let path = dir.join(main);
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot inspect {}: {e}", path.display())),
        Ok(_) if ouro_daemon::installation::Record::read(&path).is_some() => Ok(()),
        Ok(_) => Err("the destination ouro is not a verified native v2 binary; leave v1 and unrelated programs in place and update the native ouro-v2 install instead".into()),
    }
}

/// Maps `(std::env::consts::OS, std::env::consts::ARCH)` to the published GitHub Release target.
pub fn detect_target(os: &str, arch: &str) -> Result<ReleaseTarget, String> {
    match (os, arch) {
        ("macos", "aarch64") => Ok(ReleaseTarget {
            triple: "aarch64-apple-darwin",
            archive_ext: "tar.gz",
            exe_suffix: "",
        }),
        ("macos", "x86_64") => Ok(ReleaseTarget {
            triple: "x86_64-apple-darwin",
            archive_ext: "tar.gz",
            exe_suffix: "",
        }),
        ("linux", "aarch64") => Ok(ReleaseTarget {
            triple: "aarch64-unknown-linux-gnu",
            archive_ext: "tar.gz",
            exe_suffix: "",
        }),
        ("linux", "x86_64") => Ok(ReleaseTarget {
            triple: "x86_64-unknown-linux-gnu",
            archive_ext: "tar.gz",
            exe_suffix: "",
        }),
        ("windows", "x86_64") => Ok(ReleaseTarget {
            triple: "x86_64-pc-windows-msvc",
            archive_ext: "zip",
            exe_suffix: ".exe",
        }),
        _ => Err(format!(
            "unsupported platform `{os}/{arch}`; supported targets are aarch64-apple-darwin, x86_64-apple-darwin, aarch64-unknown-linux-gnu, x86_64-unknown-linux-gnu, x86_64-pc-windows-msvc"
        )),
    }
}

pub fn current_target() -> Result<ReleaseTarget, String> {
    detect_target(std::env::consts::OS, std::env::consts::ARCH)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreIdent {
    Numeric(u64),
    Alpha(String),
}

impl Ord for PreIdent {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => a.cmp(b),
            (Self::Numeric(_), Self::Alpha(_)) => Ordering::Less,
            (Self::Alpha(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::Alpha(a), Self::Alpha(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreIdent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    prerelease: Vec<PreIdent>,
}

impl Ord for ParsedVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        let core =
            (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch));
        if core != Ordering::Equal {
            return core;
        }
        match (self.prerelease.is_empty(), other.prerelease.is_empty()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                for (a, b) in self.prerelease.iter().zip(other.prerelease.iter()) {
                    let ord = a.cmp(b);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                self.prerelease.len().cmp(&other.prerelease.len())
            }
        }
    }
}

impl PartialOrd for ParsedVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn parse_prerelease(pre: &str) -> Option<Vec<PreIdent>> {
    if pre.is_empty() {
        return None;
    }
    let mut prerelease = Vec::new();
    for part in pre.split('.') {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return None;
        }
        if part.bytes().all(|b| b.is_ascii_digit()) {
            let n = part.parse::<u64>().ok()?;
            prerelease.push(PreIdent::Numeric(n));
        } else {
            prerelease.push(PreIdent::Alpha(part.to_ascii_lowercase()));
        }
    }
    Some(prerelease)
}

/// Parses full SemVer 2.0.0 tags (`v2-0.1.0`, `v2-0.1.0-alpha.12`, `0.1.0`, `v0.2.0-rc.1+meta`)
/// as well as short `v2-<prerelease>.<N>` release tags (`v2-alpha.6`, `v2-beta.1`, `v2-rc.1`),
/// normalizing short `v2-<prerelease>.<N>` tags to `0.0.0-<prerelease>` so they order cleanly
/// before `v2-0.1.0` while unversioned labels such as `v2-dryrun` remain `None`.
pub fn parse_version(raw: &str) -> Option<ParsedVersion> {
    let trimmed = raw.trim();
    let (has_v2_prefix, stripped) = if let Some(s) = trimmed
        .strip_prefix("v2-")
        .or_else(|| trimmed.strip_prefix("V2-"))
    {
        (true, s)
    } else if let Some(s) = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
    {
        (false, s)
    } else {
        (false, trimmed)
    };
    let without_build = stripped.split('+').next().unwrap_or(stripped);
    let (core_str, pre_str) = match without_build.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (without_build, None),
    };
    let mut nums = core_str.split('.');
    if let (Some(major), Some(minor), Some(patch), None) = (
        nums.next().and_then(|s| s.parse::<u64>().ok()),
        nums.next().and_then(|s| s.parse::<u64>().ok()),
        nums.next().and_then(|s| s.parse::<u64>().ok()),
        nums.next(),
    ) {
        let prerelease = match pre_str {
            Some(pre) => parse_prerelease(pre)?,
            None => Vec::new(),
        };
        return Some(ParsedVersion {
            major,
            minor,
            patch,
            prerelease,
        });
    }

    if has_v2_prefix {
        let prerelease = parse_prerelease(without_build)?;
        let starts_with_alpha = matches!(
            prerelease.first(),
            Some(PreIdent::Alpha(s)) if s.bytes().all(|b| b.is_ascii_alphabetic())
        );
        let has_numeric_tail = prerelease.len() >= 2
            && prerelease[1..]
                .iter()
                .any(|p| matches!(p, PreIdent::Numeric(_)));
        if starts_with_alpha && has_numeric_tail {
            return Some(ParsedVersion {
                major: 0,
                minor: 0,
                patch: 0,
                prerelease,
            });
        }
    }

    None
}

pub fn compare_versions(a: &str, b: &str) -> Option<Ordering> {
    Some(parse_version(a)?.cmp(&parse_version(b)?))
}

/// Returns `true` when `candidate` is strictly newer than `current` (or `current` is an
/// unversioned dev/dryrun label while `candidate` is a valid release version).
pub fn is_newer(current: &str, candidate: &str) -> bool {
    match (parse_version(current), parse_version(candidate)) {
        (Some(cur), Some(cand)) => cand > cur,
        (None, Some(_)) => current.trim() != candidate.trim(),
        _ => false,
    }
}

pub fn validate_repo(repo: &str) -> Result<(), String> {
    let Some((owner, name)) = repo.split_once('/') else {
        return Err(format!(
            "invalid `--repo` `{repo}`; expected `<owner>/<repo>` (for example `{DEFAULT_REPO}`)"
        ));
    };
    let valid_part = |s: &str| {
        !s.is_empty()
            && !s.contains("..")
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if !valid_part(owner) || !valid_part(name) || name.contains('/') {
        return Err(format!(
            "invalid `--repo` `{repo}`; expected `<owner>/<repo>` with safe identifier characters"
        ));
    }
    Ok(())
}

fn is_commit(name: &str) -> bool {
    name.len() == 40 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A release by its `v2-*` tag, or by its commit, as for `ouro`'s own.
fn validate_release(name: &str) -> Result<(), String> {
    if is_commit(name) {
        return Ok(());
    }
    validate_tag(name)
}

pub fn validate_tag(tag: &str) -> Result<(), String> {
    if tag.is_empty()
        || !tag.starts_with("v2-")
        || tag.contains("..")
        || !tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "invalid `--version` tag `{tag}`; expected a `v2-*` release tag (e.g. `v2-0.1.0`)"
        ));
    }
    Ok(())
}

pub fn validate_https_url(url: &str) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err(format!(
            "refusing non-HTTPS release URL `{url}`; updates require HTTPS"
        ));
    }
    Ok(())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn verify_sha256(bytes: &[u8], expected_hex: &str) -> Result<String, String> {
    let expected = expected_hex.trim().to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "invalid expected SHA-256 digest `{expected_hex}` (must be 64 hex characters)"
        ));
    }
    let actual = sha256_hex(bytes);
    if !ct_eq(actual.as_bytes(), expected.as_bytes()) {
        return Err(format!(
            "SHA-256 checksum mismatch (expected {expected}, actual {actual}); update aborted"
        ));
    }
    Ok(actual)
}

/// Parses GNU `sha256sum`-compatible `SHA256SUMS.txt` and extracts the 64-hex digest for
/// `asset_name`. Fails closed if missing, malformed, or duplicated with conflicting hashes.
pub fn parse_sha256sums(text: &str, asset_name: &str) -> Result<String, String> {
    let mut found: Option<String> = None;
    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let (Some(hash), Some(raw_file)) = (parts.next(), parts.next()) else {
            return Err(format!(
                "{CHECKSUMS_ASSET_NAME}:{}: malformed checksum entry",
                idx + 1
            ));
        };
        if parts.next().is_some()
            || hash.len() != 64
            || !hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(format!(
                "{CHECKSUMS_ASSET_NAME}:{}: invalid SHA-256 entry",
                idx + 1
            ));
        }
        let file = raw_file
            .strip_prefix('*')
            .unwrap_or(raw_file)
            .strip_prefix("./")
            .unwrap_or(raw_file.strip_prefix('*').unwrap_or(raw_file));
        if file == asset_name {
            let lower = hash.to_ascii_lowercase();
            if let Some(prev) = &found
                && prev != &lower
            {
                return Err(format!(
                    "{CHECKSUMS_ASSET_NAME}: conflicting SHA-256 digests for `{asset_name}`"
                ));
            }
            found = Some(lower);
        }
    }
    found.ok_or_else(|| {
        format!("{CHECKSUMS_ASSET_NAME} does not contain a checksum for `{asset_name}`")
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub download_url: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseMeta {
    pub tag_name: String,
    pub published_at: Option<jiff::Timestamp>,
    pub prerelease: bool,
    pub assets: Vec<ReleaseAsset>,
}

fn parse_release_object(obj: &Value) -> Option<ReleaseMeta> {
    if obj.get("draft").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    let tag_name = obj
        .get("tag_name")
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if !tag_name.starts_with("v2-") {
        return None;
    }
    let prerelease = obj
        .get("prerelease")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let assets = obj
        .get("assets")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|a| {
                    let name = a.get("name").and_then(Value::as_str)?.to_string();
                    let download_url = a
                        .get("browser_download_url")
                        .and_then(Value::as_str)?
                        .to_string();
                    Some(ReleaseAsset { name, download_url })
                })
                .collect()
        })
        .unwrap_or_default();
    Some(ReleaseMeta {
        tag_name,
        published_at: obj["published_at"].as_str().and_then(|s| s.parse().ok()),
        prerelease,
        assets,
    })
}

/// Reads the published release of `tag` from GitHub's answer about it.
fn published_release(payload: &Value, tag: &str) -> Result<ReleaseMeta, String> {
    parse_release_object(payload)
        .filter(|release| release.tag_name == tag)
        .ok_or_else(|| format!("release `{tag}` was not found"))
}

pub fn select_assets(
    release: &ReleaseMeta,
    target: ReleaseTarget,
) -> Result<(ReleaseAsset, ReleaseAsset), String> {
    let want_archive = target.archive_name(&release.tag_name);
    let archive = release
        .assets
        .iter()
        .find(|a| a.name == want_archive)
        .cloned()
        .ok_or_else(|| {
            format!(
                "release `{}` has no asset `{want_archive}` for target `{}`",
                release.tag_name, target.triple
            )
        })?;
    let checksums = release
        .assets
        .iter()
        .find(|a| a.name == CHECKSUMS_ASSET_NAME)
        .cloned()
        .ok_or_else(|| {
            format!(
                "release `{}` is missing `{CHECKSUMS_ASSET_NAME}`; refusing unverified install",
                release.tag_name
            )
        })?;
    validate_https_url(&archive.download_url)?;
    validate_https_url(&checksums.download_url)?;
    Ok((archive, checksums))
}

fn resolve_github_token_from<F>(get_var: F) -> Option<Zeroizing<String>>
where
    F: Fn(&str) -> Option<String>,
{
    ["GITHUB_TOKEN", "GH_TOKEN"].iter().find_map(|key| {
        get_var(key)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(Zeroizing::new)
    })
}

fn env_github_token() -> Option<Zeroizing<String>> {
    resolve_github_token_from(|key| std::env::var(key).ok())
}

fn extract_url_origin(url: &str) -> Option<&str> {
    let scheme_len = if url.starts_with("https://") {
        "https://".len()
    } else if url.starts_with("http://") {
        "http://".len()
    } else {
        return None;
    };
    let rest = &url[scheme_len..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    Some(&url[..scheme_len + authority_end])
}

pub fn is_github_api_host(url: &str) -> bool {
    extract_url_origin(url).is_some_and(|origin| {
        origin.eq_ignore_ascii_case("https://api.github.com")
            || origin.eq_ignore_ascii_case("https://api.github.com:443")
    })
}

/// How `get_json`'s error ends when GitHub answered that the thing asked for isn't there.
const NOT_THERE: &str = "(HTTP 404)";

/// Injectable network transport so updater logic is 100% unit-testable with zero network calls.
pub trait ReleaseTransport {
    fn get_json(&self, url: &str) -> Result<Value, String>;
    fn get_bytes(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String>;
    /// git's own list of `repo`'s `v2-*` tags.
    fn tag_list(&self, repo: &str) -> Result<Vec<u8>, String> {
        self.get_bytes(&tag_list_url(repo), MAX_API_BYTES)
    }
}

/// A release's archive, with the address it came from.
pub(crate) type Archive = (String, Vec<u8>);

/// `inner`, with an archive [`fetch_archive`] downloaded ahead. The update checks it against the
/// release's checksums like any other, and one that fails is downloaded again at the next try.
pub(crate) struct Fetched<'a> {
    inner: &'a dyn ReleaseTransport,
    archive: std::cell::RefCell<Option<Archive>>,
}

impl<'a> Fetched<'a> {
    pub(crate) fn new(inner: &'a dyn ReleaseTransport, archive: Option<Archive>) -> Self {
        Self {
            inner,
            archive: archive.into(),
        }
    }
}

impl ReleaseTransport for Fetched<'_> {
    fn get_json(&self, url: &str) -> Result<Value, String> {
        self.inner.get_json(url)
    }
    fn get_bytes(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        match self.archive.borrow_mut().take_if(|(from, _)| from == url) {
            Some((_, bytes)) => Ok(bytes),
            None => self.inner.get_bytes(url, max_bytes),
        }
    }
    fn tag_list(&self, repo: &str) -> Result<Vec<u8>, String> {
        self.inner.tag_list(repo)
    }
}

/// Downloads `tag`'s archive for `target`, for [`Fetched`].
pub(crate) fn fetch_archive(
    transport: &dyn ReleaseTransport,
    tag: &str,
    target: ReleaseTarget,
) -> Result<Archive, String> {
    let release = tagged_release(transport, DEFAULT_REPO, tag)?.ok_or(NO_RELEASES)?;
    let (archive, _) = select_assets(&release, target)?;
    let bytes = transport.get_bytes(&archive.download_url, MAX_ARCHIVE_BYTES)?;
    Ok((archive.download_url.clone(), bytes))
}

fn tag_list_url(repo: &str) -> String {
    format!("https://github.com/{repo}.git/git-upload-pack")
}

/// What the tags of `ouro-v2`'s releases start with. Asked for every ref instead, git also lists
/// all pull requests: 606 KB against 12 KB (measured 2026-12-31), too much to read every minute.
const V2_TAGS: &str = "refs/tags/v2-";

/// git's request, by protocol version 2, for the refs that start with any of `prefixes`.
fn list_refs<'a>(prefixes: impl IntoIterator<Item = &'a str>) -> Vec<u8> {
    let mut request = String::from("0014command=ls-refs\n0001");
    for prefix in prefixes {
        let line = format!("ref-prefix {prefix}\n");
        request += &format!("{:04x}{line}", line.len() + 4);
    }
    (request + "0000").into_bytes()
}

/// Why `gh` gave no answer.
#[derive(Debug)]
struct GhFailure {
    why: String,
    /// How to sign in, when `gh` isn't here or isn't signed in. A token set in a shell wouldn't
    /// reach an automatic update; this does.
    advice: &'static str,
}

impl GhFailure {
    fn other(why: String) -> Self {
        Self { why, advice: "" }
    }

    fn not_started(e: &std::io::Error) -> Self {
        if e.kind() == std::io::ErrorKind::NotFound {
            return Self {
                why: "`gh` isn't installed".into(),
                advice: "; to sign in, install `gh`, then run `gh auth login`",
            };
        }
        Self::other(format!("`gh` couldn't start: {e}"))
    }

    /// `line` is the first one `gh` printed on stderr. It exits with 4 when it has no sign-in, and
    /// GitHub answers 401 to one it no longer accepts.
    fn exited(status: ExitStatus, line: &str) -> Self {
        let mut why = format!("`gh` failed ({status})");
        if !line.is_empty() {
            why += &format!(": {}", SecretRedactor::new().redact(line));
        }
        let signed_out = status.code() == Some(4) || line.contains("(HTTP 401)");
        Self {
            why,
            advice: if signed_out {
                "; to sign in, run `gh auth login`"
            } else {
                ""
            },
        }
    }
}

pub struct HttpsReleaseTransport {
    agent: ureq::Agent,
    api_agent: ureq::Agent,
    user_agent: String,
    github_token: Option<Zeroizing<String>>,
    gh_wait: Duration,
    #[cfg(test)]
    allow_http_in_tests: bool,
    #[cfg(test)]
    api_origin_override: Option<String>,
}

impl HttpsReleaseTransport {
    pub fn new(current_version: &str) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(60))
            .timeout_write(Duration::from_secs(15))
            .build();
        let api_agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(60))
            .timeout_write(Duration::from_secs(15))
            .redirects(0)
            .build();
        Self {
            agent,
            api_agent,
            user_agent: format!("ouro-v2/{current_version}"),
            github_token: env_github_token(),
            gh_wait: GH_LIMIT,
            #[cfg(test)]
            allow_http_in_tests: false,
            #[cfg(test)]
            api_origin_override: None,
        }
    }

    pub fn with_github_token(mut self, token: Option<String>) -> Self {
        self.github_token = token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .map(Zeroizing::new);
        self
    }

    fn validate_url(&self, url: &str) -> Result<(), String> {
        #[cfg(test)]
        if self.allow_http_in_tests && url.starts_with("http://") {
            return Ok(());
        }
        validate_https_url(url)
    }

    fn should_attach_github_token(&self, url: &str) -> bool {
        #[cfg(test)]
        if let Some(origin) = &self.api_origin_override {
            return extract_url_origin(url).is_some_and(|o| o.eq_ignore_ascii_case(origin));
        }
        is_github_api_host(url)
    }

    fn read_capped(reader: impl Read, max_bytes: usize) -> Result<Vec<u8>, String> {
        let mut buf = Vec::new();
        reader
            .take((max_bytes as u64) + 1)
            .read_to_end(&mut buf)
            .map_err(|e| format!("failed reading HTTP response body: {e}"))?;
        if buf.len() > max_bytes {
            return Err(format!(
                "download exceeded safety limit of {max_bytes} bytes"
            ));
        }
        Ok(buf)
    }

    // Keep credentials with gh. Only delegate the original official metadata request,
    // never a redirect, a custom repository or an asset download. `None` when gh wasn't asked.
    fn gh_release(&self, url: &str) -> Option<Result<Value, GhFailure>> {
        if self.github_token.is_some() || !self.should_attach_github_token(url) {
            return None;
        }
        let path = url.strip_prefix(extract_url_origin(url)?)?;
        let suffix = path.strip_prefix(&format!("/repos/{DEFAULT_REPO}"))?;
        if let Some(range) = suffix.strip_prefix("/compare/") {
            let (from, to) = range.split_once("...")?;
            if !is_commit(from) {
                return None;
            }
            let tag = match to.split_once(PAGE) {
                Some((tag, page)) => {
                    page.parse::<u32>().ok()?;
                    tag
                }
                None => to,
            };
            validate_release(tag).ok()?;
        } else if suffix != "/git/matching-refs/tags/v2-" {
            validate_tag(suffix.strip_prefix("/releases/tags/")?).ok()?;
        }
        Some(Self::gh_metadata(path, self.gh_wait))
    }

    fn gh_metadata(path: &str, limit: Duration) -> Result<Value, GhFailure> {
        let mut gh = Command::new("gh");
        gh.args(["api", "--hostname", "github.com", path])
            .env("PATH", ouro_core::exec::tool_path())
            .env_remove("GH_HOST")
            .env_remove("GITHUB_TOKEN")
            .env_remove("GH_TOKEN")
            // Its request log would come before the reason on stderr.
            .env_remove("GH_DEBUG")
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1");
        ouro_core::exec::find_program(&mut gh);
        Self::gh_json(gh, limit)
    }

    fn gh_json(mut gh: Command, limit: Duration) -> Result<Value, GhFailure> {
        let mut child = gh
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| GhFailure::not_started(&e))?;
        let answer = Self::gh_answer(&mut child, limit);
        if answer.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        answer
    }

    fn gh_answer(child: &mut Child, limit: Duration) -> Result<Value, GhFailure> {
        let unread =
            |e: std::io::Error| GhFailure::other(format!("`gh` ran but couldn't be read: {e}"));
        let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
            return Err(GhFailure::other("`gh` ran with no output to read".into()));
        };
        // Drain both while gh runs so a full pipe can't stall it. Bound the process and the
        // reads: a descendant might keep a pipe open after gh exits.
        let (tell, first_line) = mpsc::channel();
        std::thread::Builder::new()
            .spawn(move || {
                let mut stderr = BufReader::new(stderr);
                let _ = tell.send(Self::first_line(&mut stderr));
                let _ = std::io::copy(&mut stderr, &mut std::io::sink());
            })
            .map_err(unread)?;
        let body = std::thread::Builder::new()
            .spawn(move || Self::read_capped(stdout, MAX_API_BYTES))
            .map_err(unread)?;
        let started = Instant::now();
        let mut exited = None;
        while started.elapsed() < limit {
            exited = child.try_wait().map_err(unread)?;
            if exited.is_some() && body.is_finished() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let answer = body.is_finished().then(|| {
            let body = body
                .join()
                .unwrap_or_else(|_| Err("reading it stopped".into()))?;
            serde_json::from_slice::<Value>(&body).map_err(|e| e.to_string())
        });
        match (exited, answer) {
            // `gh` fails on a 404 too, and prints GitHub's answer.
            (Some(status), Some(Ok(answer))) if status.success() || answer["status"] == "404" => {
                Ok(answer)
            }
            (Some(status), _) if !status.success() => {
                let left = limit.saturating_sub(started.elapsed());
                let line = first_line.recv_timeout(left).unwrap_or_default();
                Err(GhFailure::exited(status, &line))
            }
            (Some(_), Some(Err(e))) => Err(GhFailure::other(format!(
                "`gh` gave an answer that can't be used: {e}"
            ))),
            _ => Err(GhFailure::other(format!(
                "`gh` didn't answer within {limit:?}"
            ))),
        }
    }

    /// The first line that isn't blank, or nothing.
    fn first_line(from: &mut impl BufRead) -> String {
        let mut line = Vec::new();
        while line.trim_ascii().is_empty() {
            line.clear();
            let read = from
                .by_ref()
                .take(MAX_GH_LINE_BYTES)
                .read_until(b'\n', &mut line);
            if !matches!(read, Ok(1..)) {
                break;
            }
        }
        String::from_utf8_lossy(&line).trim().to_string()
    }

    /// Asks GitHub itself, with the token when there is one.
    fn ask_github(&self, url: &str) -> Result<Value, String> {
        let mut current = url.to_string();
        for hop in 0..=MAX_API_REDIRECTS {
            self.validate_url(&current)?;
            let mut req = self
                .api_agent
                .get(&current)
                .set("User-Agent", &self.user_agent)
                .set("Accept", "application/vnd.github+json");
            if let Some(token) = &self.github_token
                && self.should_attach_github_token(&current)
            {
                req = req.set("Authorization", &format!("Bearer {}", token.as_str()));
            }
            let resp = match req.call() {
                Ok(r) => r,
                Err(ureq::Error::Status(404, _)) => return Err(missing(&current)),
                Err(ureq::Error::Status(status @ (403 | 429), resp)) => {
                    return Err(refused(
                        status,
                        resp,
                        &current,
                        self.github_token.is_some(),
                        (SystemClock.now_ms() / 1000) as i64,
                    ));
                }
                Err(e) => {
                    return Err(format!(
                        "GitHub Releases request failed for `{current}`: {e}"
                    ));
                }
            };
            let status = resp.status();
            if (300..400).contains(&status) {
                let Some(location) = resp.header("location") else {
                    return Err(format!(
                        "HTTP {status} redirect without Location header for `{current}`"
                    ));
                };
                if hop >= MAX_API_REDIRECTS {
                    return Err(format!(
                        "too many redirects (exceeded limit of {MAX_API_REDIRECTS}) for `{url}`"
                    ));
                }
                let loc = location.trim();
                current = if loc.starts_with('/') {
                    let origin = extract_url_origin(&current)
                        .ok_or_else(|| format!("cannot resolve redirect origin for `{current}`"))?;
                    format!("{origin}{loc}")
                } else {
                    loc.to_string()
                };
                continue;
            }
            let bytes = Self::read_capped(resp.into_reader(), MAX_API_BYTES)?;
            return serde_json::from_slice(&bytes)
                .map_err(|e| format!("invalid JSON from `{current}`: {e}"));
        }
        Err(format!(
            "too many redirects (exceeded limit of {MAX_API_REDIRECTS}) for `{url}`"
        ))
    }
}

fn missing(url: &str) -> String {
    format!("GitHub has nothing at `{url}` {NOT_THERE}")
}

impl ReleaseTransport for HttpsReleaseTransport {
    fn get_json(&self, url: &str) -> Result<Value, String> {
        match self.gh_release(url) {
            Some(Ok(answer)) if answer["status"] == "404" => Err(missing(url)),
            Some(Ok(answer)) => Ok(answer),
            None => self.ask_github(url),
            // The refusal stays first and a 404 stays last: callers look for each there.
            Some(Err(GhFailure { why, advice })) => self.ask_github(url).map_err(|e| {
                if e.ends_with(NOT_THERE) {
                    return e;
                }
                format!("{e}. No sign-in was used, because {why}{advice}")
            }),
        }
    }

    fn get_bytes(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        self.validate_url(url)?;
        let resp = self
            .agent
            .get(url)
            .set("User-Agent", &self.user_agent)
            .call()
            .map_err(|e| format!("download failed for `{url}`: {e}"))?;
        Self::read_capped(resp.into_reader(), max_bytes)
    }

    fn tag_list(&self, repo: &str) -> Result<Vec<u8>, String> {
        self.ask_for_tags(&tag_list_url(repo), &list_refs([V2_TAGS]))
    }
}

impl HttpsReleaseTransport {
    fn ask_for_tags(&self, url: &str, request: &[u8]) -> Result<Vec<u8>, String> {
        self.validate_url(url)?;
        let resp = self
            .agent
            .post(url)
            .set("User-Agent", &self.user_agent)
            .set("Git-Protocol", "version=2")
            .set("Content-Type", "application/x-git-upload-pack-request")
            .set("Accept", "application/x-git-upload-pack-result")
            .send_bytes(request)
            .map_err(|e| format!("could not read the tags at `{url}`: {e}"))?;
        Self::read_capped(resp.into_reader(), MAX_API_BYTES)
    }
}

/// How a problem starts when GitHub refused only because too much was asked.
pub(crate) const RATE_LIMITED: &str = "GitHub's rate limit";
/// Part of that problem when nobody was signed in, which signing in gets past.
pub(crate) const ANONYMOUS: &str = "for requests from here that aren't signed in";

/// Why GitHub refused a release lookup, and when it answers again if it said so.
fn refused(status: u16, resp: ureq::Response, url: &str, signed_in: bool, now: i64) -> String {
    let number = |name: &str| resp.header(name)?.trim().parse::<i64>().ok();
    let resets = number("retry-after")
        .map(|wait| now.saturating_add(wait))
        .or_else(|| {
            (number("x-ratelimit-remaining") == Some(0))
                .then(|| number("x-ratelimit-reset"))
                .flatten()
        });
    let limited = status == 429
        || resets.is_some()
        || HttpsReleaseTransport::read_capped(resp.into_reader(), MAX_API_BYTES).is_ok_and(
            |body| {
                String::from_utf8_lossy(&body)
                    .to_lowercase()
                    .contains("rate limit")
            },
        );
    if !limited {
        return format!(
            "GitHub Releases API returned HTTP {status} for `{url}` (insufficient permissions)"
        );
    }
    let who = if signed_in {
        "for this GitHub sign-in"
    } else {
        ANONYMOUS
    };
    let when = match resets {
        Some(at) => {
            // Rounded up, so trying at the minute it names is never too early.
            let minute = at.max(now).saturating_add(59) / 60;
            format!(
                "it resets at {:02}:{:02} UTC, in {} min",
                minute / 60 % 24,
                minute % 60,
                (minute * 60 - now + 59) / 60
            )
        }
        None => "GitHub didn't say when it resets; it is usually within the hour".into(),
    };
    format!("{RATE_LIMITED} {who} is used up (HTTP {status}); {when}")
}

#[derive(Debug, Clone)]
pub struct UpdateOptions {
    pub current_version: String,
    pub repo: String,
    pub requested_version: Option<String>,
    pub check_only: bool,
    pub install_dir: Option<PathBuf>,
    pub target: ReleaseTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckReport {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub target: String,
    pub repo: String,
    pub asset: String,
    pub download_url: String,
    pub sha256: String,
}

impl CheckReport {
    pub fn to_json(&self) -> Value {
        json!({
            "current_version": self.current_version,
            "latest_version": self.latest_version,
            "update_available": self.update_available,
            "target": self.target,
            "repo": self.repo,
            "asset": self.asset,
            "download_url": self.download_url,
            "sha256": self.sha256,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct InstallReport {
    pub current_version: String,
    pub latest_version: String,
    pub updated: bool,
    pub target: String,
    pub repo: String,
    pub asset: String,
    pub sha256: String,
    pub install_dir: PathBuf,
    pub installed_binaries: Vec<String>,
    /// Set when this went back to an older release, so automatic updates wait.
    pub(crate) held: Result<Option<Hold>, String>,
}

impl InstallReport {
    pub fn to_json(&self) -> Value {
        json!({
            "current_version": self.current_version,
            "latest_version": self.latest_version,
            "updated": self.updated,
            "verified": true,
            "target": self.target,
            "repo": self.repo,
            "asset": self.asset,
            "sha256": self.sha256,
            "install_dir": self.install_dir.to_string_lossy(),
            "installed_binaries": self.installed_binaries,
        })
    }
}

/// A first install of the release the running program was unpacked with, made when GitHub couldn't
/// be asked for the newest one.
#[derive(Debug, Clone, PartialEq)]
pub struct UnpackedInstall {
    pub version: String,
    pub from: PathBuf,
    pub install_dir: PathBuf,
    /// The main program's file name there.
    pub main: String,
    pub installed_binaries: Vec<String>,
    /// Why GitHub couldn't be asked.
    pub lookup_problem: String,
}

impl UnpackedInstall {
    pub fn to_json(&self) -> Value {
        json!({
            "current_version": NOT_INSTALLED,
            "installed_version": self.version,
            "updated": true,
            // Its files were copied as they are, not checked against the published checksums.
            "verified": false,
            "installed_from": self.from.to_string_lossy(),
            "install_dir": self.install_dir.to_string_lossy(),
            "installed_binaries": self.installed_binaries,
            "lookup_problem": self.lookup_problem,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum UpdateResult {
    Check(CheckReport),
    Installed(InstallReport),
    InstalledUnpacked(UnpackedInstall),
    UpToDate(CheckReport),
}

fn validate_archive_member(raw: &str) -> Result<(), String> {
    let member = raw.trim_end_matches(['\r', '\n']);
    if member.is_empty() {
        return Ok(());
    }
    if member.contains('\0')
        || member.starts_with('/')
        || member.starts_with('\\')
        || member.as_bytes().get(1) == Some(&b':')
    {
        return Err(format!("unsafe absolute archive member `{member}`"));
    }
    let normalized = member.replace('\\', "/");
    for comp in Path::new(&normalized).components() {
        if matches!(
            comp,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(format!("unsafe archive member path traversal `{member}`"));
        }
    }
    Ok(())
}

fn tar_executable() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(sys_root) = std::env::var_os("SystemRoot") {
            let bsdtar = PathBuf::from(sys_root).join("System32").join("tar.exe");
            if bsdtar.is_file() {
                return bsdtar;
            }
        }
        PathBuf::from("tar.exe")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("tar")
    }
}

fn extract_tar_gz(archive_path: &Path, staging_dir: &Path) -> Result<(), String> {
    let tar = tar_executable();
    let list_out = Command::new(&tar)
        .arg("-tzf")
        .arg(archive_path)
        .output()
        .map_err(|e| format!("failed to inspect release archive with tar: {e}"))?;
    if !list_out.status.success() {
        return Err(format!(
            "release archive inspection failed: {}",
            String::from_utf8_lossy(&list_out.stderr).trim()
        ));
    }
    let listing = String::from_utf8_lossy(&list_out.stdout);
    for line in listing.lines() {
        validate_archive_member(line)?;
    }

    let extract_out = Command::new(&tar)
        .arg("-xzf")
        .arg(archive_path)
        .arg("-C")
        .arg(staging_dir)
        .output()
        .map_err(|e| format!("failed to extract release archive with tar: {e}"))?;
    if !extract_out.status.success() {
        return Err(format!(
            "release archive extraction failed: {}",
            String::from_utf8_lossy(&extract_out.stderr).trim()
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn ps_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn extract_zip(archive_path: &Path, staging_dir: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        let arch_q = ps_single_quote(&archive_path.to_string_lossy());
        let dest_q = ps_single_quote(&staging_dir.to_string_lossy());
        let list_script = format!(
            "$ErrorActionPreference = 'Stop'; \
             Add-Type -AssemblyName System.IO.Compression.FileSystem; \
             $z = [System.IO.Compression.ZipFile]::OpenRead({arch_q}); \
             try {{ foreach ($e in $z.Entries) {{ Write-Output $e.FullName }} }} finally {{ $z.Dispose() }}"
        );
        let list_out = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &list_script])
            .output()
            .map_err(|e| format!("failed to inspect zip archive via powershell: {e}"))?;
        if !list_out.status.success() {
            return Err(format!(
                "zip archive inspection failed: {}",
                String::from_utf8_lossy(&list_out.stderr).trim()
            ));
        }
        for line in String::from_utf8_lossy(&list_out.stdout).lines() {
            validate_archive_member(line)?;
        }

        let extract_script = format!(
            "$ErrorActionPreference = 'Stop'; \
             Add-Type -AssemblyName System.IO.Compression.FileSystem; \
             [System.IO.Compression.ZipFile]::ExtractToDirectory({arch_q}, {dest_q})"
        );
        let ext_out = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &extract_script])
            .output()
            .map_err(|e| format!("failed to extract zip archive via powershell: {e}"))?;
        if !ext_out.status.success() {
            return Err(format!(
                "zip archive extraction failed: {}",
                String::from_utf8_lossy(&ext_out.stderr).trim()
            ));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = (archive_path, staging_dir);
        Err("zip archive extraction is only used on Windows targets".into())
    }
}

fn is_installable_binary_name(name: &str, exe_suffix: &str) -> bool {
    let Some(base) = name.strip_suffix(exe_suffix) else {
        return false;
    };
    if base.is_empty()
        || !base
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return false;
    }
    base == "ouro-v2" || base.starts_with("sense-")
}

fn collect_staged_binaries(
    dir: &Path,
    depth: usize,
    exe_suffix: &str,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), String> {
    if depth > 2 {
        return Ok(());
    }
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("cannot read staging dir `{}`: {e}", dir.display()))?
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .collect();
    entries.sort();

    for path in entries {
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("cannot inspect staged entry `{}`: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing symlink `{}` inside release archive",
                path.display()
            ));
        }
        if meta.is_dir() {
            collect_staged_binaries(&path, depth + 1, exe_suffix, out)?;
        } else if meta.is_file()
            && let Some(name) = path.file_name().and_then(|n| n.to_str())
            && is_installable_binary_name(name, exe_suffix)
        {
            if meta.len() == 0 {
                return Err(format!("extracted binary `{name}` is empty"));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                    .map_err(|e| format!("cannot chmod `{name}`: {e}"))?;
            }
            if out.iter().any(|(existing, _)| existing == name) {
                return Err(format!("duplicate binary `{name}` inside release archive"));
            }
            out.push((name.to_string(), path));
        }
    }
    Ok(())
}

struct StagingDirGuard(PathBuf);

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Empties the folder a build is kept in. A file Windows won't delete, because a daemon still runs
/// it, moves out to `install_dir` instead.
fn clear(kept: &Path, install_dir: &Path) {
    for entry in std::fs::read_dir(kept).into_iter().flatten().flatten() {
        if std::fs::remove_file(entry.path()).is_err() {
            let aside = format!(
                ".{}.{}.bak",
                entry.file_name().to_string_lossy(),
                random_hex(&OsRng, 16)
            );
            let _ = std::fs::rename(entry.path(), install_dir.join(aside));
        }
    }
}

/// Removes a folder on drop if it is empty, so an install that fails leaves none behind.
struct EmptyDirGuard(PathBuf);

impl Drop for EmptyDirGuard {
    fn drop(&mut self) {
        // Refuses a folder that holds a kept build.
        let _ = std::fs::remove_dir(&self.0);
    }
}

/// Leaves the installed file at `target` also at `backup`, ready for the new one to replace it.
///
/// macOS looks up a running program's permissions through the path of its file. Moving that file
/// takes the path with it, so jobs still running from the old build would lose theirs (#4140). On
/// macOS the backup is therefore a copy, and the old file stays put until the new one replaces it.
fn set_aside(target: &Path, backup: &Path) -> std::io::Result<()> {
    if cfg!(target_os = "macos") && std::fs::symlink_metadata(target)?.is_file() {
        return std::fs::copy(target, backup).map(drop).inspect_err(|_| {
            let _ = std::fs::remove_file(backup);
        });
    }
    std::fs::rename(target, backup)
}

struct SwappedBinary {
    target: PathBuf,
    backup: PathBuf,
    had_existing: bool,
}

fn rollback_swapped(swapped: &[SwappedBinary]) -> Vec<String> {
    let mut issues = Vec::new();
    for entry in swapped.iter().rev() {
        if entry.had_existing {
            let _ = std::fs::remove_file(&entry.target);
            if let Err(e) = std::fs::rename(&entry.backup, &entry.target) {
                issues.push(format!(
                    "failed to restore `{}` from `{}`: {e}",
                    entry.target.display(),
                    entry.backup.display()
                ));
            }
        } else if let Err(e) = std::fs::remove_file(&entry.target)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            issues.push(format!(
                "failed to remove newly placed `{}`: {e}",
                entry.target.display()
            ));
        }
    }
    issues
}

/// Swaps the staged binaries in, all or none. With `keep`, the build they replace goes to
/// [`previous::folder`] for `ouro-v2 rollback`, unless it is the same build.
///
/// Uses transaction-specific backups so a rollback never destroys a previous installation's backups.
pub fn install_binaries_atomically(
    install_dir: &Path,
    staged_binaries: &[(String, PathBuf)],
    keep: bool,
) -> Result<Vec<String>, String> {
    use ouro_daemon::installation::Record;
    if staged_binaries.is_empty() {
        return Err("no binaries staged for installation".into());
    }
    let main = staged_binaries
        .iter()
        .find(|(name, _)| {
            name == &format!("ouro{}", std::env::consts::EXE_SUFFIX)
                || name == &format!("ouro-v2{}", std::env::consts::EXE_SUFFIX)
        })
        .map(|(name, _)| name.clone())
        .unwrap_or_else(|| format!("ouro-v2{}", std::env::consts::EXE_SUFFIX));
    let staged_main = staged_binaries.iter().find(|(name, _)| *name == main);
    let new = staged_main.and_then(|(_, staged)| Record::read(staged));
    let old = Record::read(&install_dir.join(&main));
    let again = matches!((&old, &new), (Some(old), Some(new)) if previous::same_build(old, new));
    let kept = previous::folder(install_dir);
    let keep = keep && !again && install_dir.join(&main).is_file();
    // Only a folder this install makes: one that was already there stays.
    let _made = (keep && !kept.exists()).then(|| EmptyDirGuard(kept.clone()));
    if keep {
        // Made before anything is swapped, so a folder that can't be made changes nothing.
        std::fs::create_dir_all(&kept).map_err(|e| format!("{}: {e}", kept.display()))?;
    }
    let mut swapped: Vec<SwappedBinary> = Vec::with_capacity(staged_binaries.len());
    let transaction = random_hex(&OsRng, 16);

    for (name, staged_path) in staged_binaries {
        let target = install_dir.join(name);
        let backup = install_dir.join(format!(".{name}.{transaction}.bak"));

        if let Ok(meta) = std::fs::symlink_metadata(&target)
            && meta.is_dir()
        {
            let rb = rollback_swapped(&swapped);
            return Err(format!(
                "cannot replace `{}`: destination is a directory{}",
                target.display(),
                if rb.is_empty() {
                    String::new()
                } else {
                    format!(" (rollback issues: {})", rb.join("; "))
                }
            ));
        }

        let had_existing = std::fs::symlink_metadata(&target).is_ok();
        if had_existing && let Err(e) = set_aside(&target, &backup) {
            let rb = rollback_swapped(&swapped);
            return Err(format!(
                "cannot set aside existing `{}` as backup `{}`: {e}{}",
                target.display(),
                backup.display(),
                if rb.is_empty() {
                    String::new()
                } else {
                    format!(" (rollback issues: {})", rb.join("; "))
                }
            ));
        }

        if let Err(e) = std::fs::rename(staged_path, &target) {
            let mut rb = rollback_swapped(&swapped);
            if had_existing && let Err(err) = std::fs::rename(&backup, &target) {
                rb.push(format!("failed to restore `{}`: {err}", backup.display()));
            }
            return Err(format!(
                "cannot atomically rename staged binary into `{}`: {e}{}",
                target.display(),
                if rb.is_empty() {
                    String::new()
                } else {
                    format!(" (rollback issues: {})", rb.join("; "))
                }
            ));
        }

        swapped.push(SwappedBinary {
            target,
            backup,
            had_existing,
        });
    }

    if keep {
        // One file missing would make a mixed build, so it is all or nothing.
        clear(&kept, install_dir);
        let mut moved: Vec<(PathBuf, &Path)> = Vec::new();
        for entry in swapped.iter().filter(|entry| entry.had_existing) {
            let to = kept.join(entry.target.file_name().unwrap_or_default());
            let Err(e) = std::fs::rename(&entry.backup, &to) else {
                moved.push((to, &entry.backup));
                continue;
            };
            // These are the only copies of the replaced build, so it goes back.
            let mut rb: Vec<String> = moved
                .iter()
                .filter_map(|(at, backup)| {
                    let e = std::fs::rename(at, backup).err()?;
                    Some(format!("failed to restore `{}`: {e}", at.display()))
                })
                .collect();
            rb.extend(rollback_swapped(&swapped));
            return Err(format!(
                "cannot keep the build being replaced in {}: {e}. {}; delete that folder, then try again",
                kept.display(),
                if rb.is_empty() {
                    "Nothing was installed".into()
                } else {
                    format!("Rollback issues: {}", rb.join("; "))
                }
            ));
        }
    }

    // On Windows a running executable may stay locked until process exit.
    for entry in &swapped {
        if entry.had_existing {
            let _ = std::fs::remove_file(&entry.backup);
        }
    }

    Ok(staged_binaries.iter().map(|(n, _)| n.clone()).collect())
}

pub fn default_install_dir() -> Result<PathBuf, String> {
    let exe = current_executable()?;
    exe.parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "cannot determine install directory from current executable path".into())
}

/// The origin to build from, once this clean checkout is at `commit`.
fn verify_checkout(commit: &str) -> Result<String, String> {
    let root = source::git(Path::new("."), &["rev-parse", "--show-toplevel"])
        .ok_or("run this from the source checkout")?;
    let engine = Path::new(root.trim_end()).join("engine");
    let url =
        source::upstream(&engine).ok_or("origin must point to github.com/ourostack/ouroboros")?;
    if source::git(&engine, &["rev-parse", "--verify", "HEAD"]).is_none_or(|s| s.trim() != commit)
        || source::dirty(&engine) != Some(false)
    {
        return Err(format!(
            "this checkout does not match clean build {commit:.12}"
        ));
    }
    Ok(url)
}

// The private checkout and output must be fresh before Cargo reads even the first manifest.
fn snapshot_inputs(engine: &Path, commit: &str) -> Result<Vec<u8>, String> {
    if source::git(engine, &["rev-parse", "--verify", "HEAD"]).is_none_or(|s| s.trim() != commit)
        || source::dirty(engine) != Some(false)
    {
        return Err("the isolated checkout does not match the commit being installed".into());
    }
    let mut args = vec!["ls-files", "-z", "--"];
    args.extend_from_slice(source::INPUTS);
    let names = source::git(engine, &args)
        .filter(|s| !s.is_empty())
        .ok_or("cannot list build inputs")?;
    let mut digest = Sha256::new();
    for name in names.split_terminator('\0') {
        let path = engine.join(name);
        let meta = path.symlink_metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() {
            return Err(format!("unexpected build input: {name}"));
        }
        digest.update(name.as_bytes());
        digest.update(meta.len().to_le_bytes());
        let time = meta
            .modified()
            .map_err(|e| e.to_string())?
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?;
        digest.update(time.as_nanos().to_le_bytes());
        digest.update(std::fs::read(path).map_err(|e| e.to_string())?);
    }
    Ok(digest.finalize().to_vec())
}

fn stage_main_binary(
    release: &Path,
    stage: &Path,
    name: &str,
    commit: &str,
) -> Result<ouro_daemon::installation::Record, String> {
    let meta = release.symlink_metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.len() == 0 {
        return Err("expected a nonempty regular file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return Err("the build output is not executable".into());
        }
    }
    let expected = sha256_hex(&std::fs::read(release).map_err(|e| e.to_string())?);
    std::fs::copy(release, stage).map_err(|e| e.to_string())?;
    verify_sha256(&std::fs::read(stage).map_err(|e| e.to_string())?, &expected)?;
    let candidate = ouro_daemon::installation::Record::read_binary(stage, name)
        .ok_or("missing or incorrect build record")?;
    if candidate.commit != commit
        || candidate.on_main != Some(true)
        || candidate.dirty != Some(false)
        || candidate.tag.is_some()
    {
        return Err(format!(
            "expected a clean build of {commit:.12} on origin/main"
        ));
    }
    Ok(candidate)
}

/// Builds and installs the commit this binary was built from when origin/main contains it, however
/// far main has moved on; the info's `commits_behind_main` says how far.
/// Only the snapshot's output can be installed. The caller's build cache may predate its stamp.
pub(crate) fn install_main(dir: &Path) -> Result<(Vec<String>, Value), String> {
    let main_destination = current_main_binary()?;
    verify_native_destination(dir, &main_destination)?;
    let build = ouro_daemon::installation::current();
    let commit = ouro_core::build::commit();
    if build["dirty"] != false {
        return Err(format!("{commit:.12} was not built from a clean checkout"));
    }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let url = verify_checkout(commit)?;
    let snapshot = tempfile::tempdir().map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(snapshot.path(), std::fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
    }
    source::git(
        snapshot.path(),
        &[
            "clone",
            "--quiet",
            "--filter=blob:none",
            "--no-checkout",
            "--no-tags",
            "--branch=main",
            "--",
            &url,
            ".",
        ],
    )
    .ok_or("could not clone origin/main for an isolated build")?;
    let main = "refs/remotes/origin/main";
    source::git(
        snapshot.path(),
        &["merge-base", "--is-ancestor", commit, main],
    )
    .ok_or_else(|| format!("{commit:.12} is not on origin/main"))?;
    source::git(
        snapshot.path(),
        &["checkout", "--quiet", "--detach", commit],
    )
    .ok_or_else(|| format!("could not check out {commit:.12} for an isolated build"))?;
    let engine = snapshot.path().join("engine");
    let inputs = snapshot_inputs(&engine, commit)?;
    // Even the caller's embedded inventory may have come from a stale build cache.
    let inventory = std::fs::read_to_string(engine.join("crates/ouro-core/release-binaries.txt"))
        .map_err(|e| format!("cannot read the release list: {e}"))?;
    let names: Vec<_> = inventory.split_ascii_whitespace().collect();
    for (index, name) in names.iter().enumerate() {
        if !is_installable_binary_name(name, "") || names[..index].contains(name) {
            return Err(format!("invalid or duplicate release binary `{name}`"));
        }
    }
    let main_moved = || {
        // Main may have moved during the build. Offline, the count from the clone still holds.
        let _ = source::git(&engine, &["fetch", "--quiet", "--no-tags", "origin"]);
        source::git(
            &engine,
            &["rev-list", "--count", &format!("{commit}..{main}")],
        )
        .and_then(|n| n.trim().parse::<u64>().ok())
        .ok_or("could not count the commits since this build")
    };
    let holds = |name: &&str| {
        let path = dir.join(if *name == "ouro-v2" {
            main_destination.clone()
        } else {
            format!("{name}{}", std::env::consts::EXE_SUFFIX)
        });
        ouro_daemon::installation::Record::read_binary(&path, name)
            .is_some_and(|b| b.commit == commit && b.dirty == Some(false) && b.tag.is_none())
    };
    if names.iter().all(holds) {
        let mut info = build;
        info["commits_behind_main"] = main_moved()?.into();
        return Ok((Vec::new(), info));
    }
    let output = snapshot.path().join("target");
    let mut cargo = Command::new("cargo");
    cargo
        .current_dir(&engine)
        .args(["build", "--release", "--locked"]);
    for &name in &names {
        cargo.args(["--bin", name]);
    }
    let result = cargo
        .arg("--target-dir")
        .arg(&output)
        .env("CARGO_TARGET_DIR", &output)
        .env("CARGO_BUILD_BUILD_DIR", &output)
        .env_remove("OURO_V2_VERSION")
        .output()
        .map_err(|e| format!("could not start Cargo: {e}"))?;
    if !result.status.success() {
        return Err(format!(
            "isolated `cargo build --release --locked` failed ({})",
            result.status
        ));
    }
    let staging = tempfile::tempdir_in(dir).map_err(|e| e.to_string())?;
    let mut binaries = Vec::new();
    let mut info = None;
    for name in names {
        let binary = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        let stage = staging.path().join(&binary);
        let candidate =
            stage_main_binary(&output.join("release").join(&binary), &stage, name, commit)
                .map_err(|e| format!("cannot verify `{binary}`: {e}"))?;
        if name == "ouro-v2" {
            info = Some(candidate.info());
        }
        binaries.push((
            if name == "ouro-v2" {
                main_destination.clone()
            } else {
                binary
            },
            stage,
        ));
    }
    let mut info = info.ok_or("the release list does not include ouro-v2")?;
    if snapshot_inputs(&engine, commit)? != inputs {
        return Err("the isolated build does not match its pre-compile snapshot".into());
    }
    info["commits_behind_main"] = main_moved()?.into();
    verify_native_destination(dir, &main_destination)?;
    Ok((install_binaries_atomically(dir, &binaries, true)?, info))
}

const UNVERIFIED: &str = "installed release unverified; automatic update refused. Check the release and choose an explicit --version";

/// Plain doctor asks only for metadata. Never fetch assets or retry through the installer's
/// longer HTTP path. A failed lookup is not evidence that an older release is current.
pub(crate) fn release_for_doctor() -> Option<ReleaseMeta> {
    // 10 s: Copilot 2026-12-27, one budget so unpublished tags don't multiply Doctor's wait;
    // derived from the updater's timeout at the time (#3918), not measured for Doctor.
    const DOCTOR_GH_BUDGET: Duration = Duration::from_secs(10);
    let start = Instant::now();
    latest_from_api(DEFAULT_REPO, |path| {
        let answer = DOCTOR_GH_BUDGET
            .checked_sub(start.elapsed())
            .and_then(|left| HttpsReleaseTransport::gh_metadata(path, left).ok())
            .ok_or_else(|| "couldn't check GitHub releases".to_string())?;
        if answer["status"] == "404" {
            return Err(missing(path));
        }
        Ok(answer)
    })
    .ok()
    .flatten()
}

/// The tags among git `refs` that name a v2 version, newest version first. GitHub's release list
/// can't say which release is newest: it follows the date of each release's commit, so a release
/// published today can come after a hundred older ones.
pub(crate) fn newest_first<'a>(refs: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut tags: Vec<(ParsedVersion, &str)> = refs
        .filter_map(|r| r.strip_prefix("refs/tags/"))
        .filter(|tag| validate_tag(tag).is_ok())
        .filter_map(|tag| Some((parse_version(tag)?, tag)))
        .collect();
    tags.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(Ordering::Equal));
    tags.into_iter().map(|(_, tag)| tag).collect()
}

const NO_RELEASES: &str = "no published `v2-*` GitHub Releases found";

fn latest_from_api(
    repo: &str,
    get: impl Fn(&str) -> Result<Value, String>,
) -> Result<Option<ReleaseMeta>, String> {
    let api = format!("/repos/{repo}");
    let refs = get(&format!("{api}/git/matching-refs/tags/v2-"))?;
    let refs = refs.as_array().into_iter().flatten();
    let tags = newest_first(refs.filter_map(|r| r["ref"].as_str()));
    newest_published(&tags, |tag| {
        match get(&format!("{api}/releases/tags/{tag}")) {
            Ok(json) => Ok(published_release(&json, tag).ok()),
            Err(e) if e.ends_with(NOT_THERE) => Ok(None),
            Err(e) => Err(e),
        }
    })
}

/// The newest published `v2-*` release, from GitHub's API or, when that can't say, from the files
/// GitHub serves without counting requests.
fn latest_release(transport: &dyn ReleaseTransport, repo: &str) -> Result<ReleaseMeta, String> {
    let listed = latest_from_api(repo, |path| {
        transport.get_json(&format!("https://api.github.com{path}"))
    });
    match listed {
        Ok(found) => found.ok_or_else(|| NO_RELEASES.into()),
        Err(refused) => newest_tagged_release(transport, repo, |_| true)
            .and_then(|found| found.ok_or_else(|| NO_RELEASES.into()))
            .map_err(|e| format!("{refused}; its tag list didn't help either: {e}")),
    }
}

/// The release of the first of `tags`, newest first, or of the next one down while a tag's release
/// isn't published yet. A release that couldn't be read is an error, so an older one is never taken
/// for the newest.
fn newest_published(
    tags: &[&str],
    release: impl Fn(&str) -> Result<Option<ReleaseMeta>, String>,
) -> Result<Option<ReleaseMeta>, String> {
    for tag in tags {
        if let Some(release) = release(tag)? {
            return Ok(Some(release));
        }
    }
    Ok(None)
}

/// The release GitHub's API has for `tag`, or the one its files show when the API won't answer.
fn release_for(
    transport: &dyn ReleaseTransport,
    repo: &str,
    tag: &str,
) -> Result<ReleaseMeta, String> {
    let url = format!("https://api.github.com/repos/{repo}/releases/tags/{tag}");
    match transport.get_json(&url) {
        Ok(json) => published_release(&json, tag),
        Err(e) if e.ends_with(NOT_THERE) => Err(e),
        Err(refused) => match tagged_release(transport, repo, tag) {
            Ok(Some(release)) => Ok(release),
            Ok(None) => Err(refused),
            Err(e) => Err(format!("{refused}; its files didn't help either: {e}")),
        },
    }
}

/// git's answer to [`list_refs`]. git ends it with `0000`, so one without that was cut short or is
/// an error.
fn whole_list(answer: &[u8]) -> Result<String, String> {
    let list = String::from_utf8_lossy(answer);
    if !list.ends_with("0000") {
        return Err("GitHub's tag list was incomplete".into());
    }
    Ok(list.into_owned())
}

// 1,000 numbers: butler-sanctuary for #5664 12-31, how far past the installed `ouro` a look sees.
// About 11 releases came out an hour on 12-30 and one can skip ten numbers, so a Mac that slept for
// days still sees them all; asked for by the hundred, the answer stays a few KB, where all 3,700
// tags are about 250; guess, not measured.
const OURO_HUNDREDS_AHEAD: u64 = 10;

/// A release of `ouro` itself, by its version and the commit it was built from.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OuroRelease {
    pub version: String,
    pub commit: String,
}

/// The installed `ouro` release: what its tag starts with, and its number.
fn ouro_tag(installed: &str) -> Result<(String, u64), String> {
    let numbered = installed
        .rsplit_once('.')
        .and_then(|(line, n)| Some((format!("refs/tags/v{line}."), n.parse().ok()?)));
    numbered.ok_or_else(|| format!("`ouro` {installed} has no release number"))
}

/// What the tags of the releases from number `n` on start with, a hundred numbers to each.
fn ouro_tags(line: &str, n: u64) -> Vec<String> {
    match n / 100 {
        0 => vec![line.to_owned()],
        first => (first..=first.saturating_add(OURO_HUNDREDS_AHEAD))
            .map(|hundred| format!("{line}{hundred}"))
            .collect(),
    }
}

/// The commit `ouro` number `n` was built from, and the releases after it, oldest first, from git's
/// answer about [`ouro_tags`].
fn newer_ouro_in(answer: &[u8], line: &str, n: u64) -> Result<(String, Vec<OuroRelease>), String> {
    let list = whole_list(answer)?;
    let commits: BTreeMap<u64, &str> = list
        .lines()
        .filter_map(|found| {
            let (commit, tag) = found.split_once(' ')?;
            Some((tag.strip_prefix(line)?.parse().ok()?, commit.get(4..)?))
        })
        .collect();
    let installed = commits
        .get(&n)
        .ok_or("the installed `ouro` has no release tag")?;
    let version = line.trim_start_matches("refs/tags/v");
    let newer = commits.range(n.saturating_add(1)..);
    let newer = newer.map(|(n, commit)| OuroRelease {
        version: format!("{version}{n}"),
        commit: (*commit).to_owned(),
    });
    Ok(((*installed).to_owned(), newer.collect()))
}

/// [`newer_ouro_in`] by the list every `git fetch` reads, so neither npm nor GitHub's API is asked.
pub(crate) fn newer_ouro(installed: &str) -> Result<(String, Vec<OuroRelease>), String> {
    let (line, n) = ouro_tag(installed)?;
    let request = list_refs(ouro_tags(&line, n).iter().map(String::as_str));
    let transport = HttpsReleaseTransport::new(crate::cli_version());
    let answer = transport.ask_for_tags(&tag_list_url(DEFAULT_REPO), &request)?;
    newer_ouro_in(&answer, &line, n)
}

/// The newest published `v2-*` release that `wanted` accepts, by the list every `git fetch` reads.
/// GitHub gives anyone 60 API requests an hour per internet address, shared by every program behind
/// it; this list and release files are outside that count and need no sign-in.
fn newest_tagged_release(
    transport: &dyn ReleaseTransport,
    repo: &str,
    wanted: impl Fn(&str) -> bool,
) -> Result<Option<ReleaseMeta>, String> {
    let list = whole_list(&transport.tag_list(repo)?)?;
    let mut tags = newest_first(
        list.lines()
            .filter_map(|line| line.split_once(' ').map(|(_, name)| name)),
    );
    tags.retain(|tag| wanted(tag));
    newest_published(&tags, |tag| tagged_release(transport, repo, tag))
}

/// The newest published release, when it is newer than `installed` and has files for `target`. It
/// asks GitHub's API nothing, so it can be asked every minute. A build without a release's version
/// never updates by itself.
pub(crate) fn newer_release(
    transport: &dyn ReleaseTransport,
    installed: Option<&str>,
    target: ReleaseTarget,
) -> Result<Option<String>, String> {
    let Some(installed) = installed.filter(|tag| parse_version(tag).is_some()) else {
        return Ok(None);
    };
    let newer = |tag: &str| is_newer(installed, tag);
    let Some(release) = newest_tagged_release(transport, DEFAULT_REPO, newer)? else {
        return Ok(None);
    };
    select_assets(&release, target)?;
    Ok(Some(release.tag_name))
}

/// `tag`'s release, by the addresses GitHub gives its files. `None` when it has no published
/// checksums, so a tag without a release is passed over; any other failure ends the look.
fn tagged_release(
    transport: &dyn ReleaseTransport,
    repo: &str,
    tag: &str,
) -> Result<Option<ReleaseMeta>, String> {
    let file = |name: String| ReleaseAsset {
        download_url: format!("https://github.com/{repo}/releases/download/{tag}/{name}"),
        name,
    };
    let checksums = file(CHECKSUMS_ASSET_NAME.into());
    let sums = match transport.get_bytes(&checksums.download_url, MAX_CHECKSUMS_BYTES) {
        Ok(sums) => String::from_utf8(sums)
            .map_err(|_| format!("{CHECKSUMS_ASSET_NAME} is not valid UTF-8"))?,
        Err(e) if e.contains(": status code 404") => return Ok(None),
        Err(e) => return Err(e),
    };
    // Every published file has a line there, so a target the release lacks is still noticed.
    let mut assets: Vec<ReleaseAsset> = sums
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .map(|name| file(name.trim_start_matches('*').trim_start_matches("./").into()))
        .collect();
    assets.push(checksums);
    Ok(Some(ReleaseMeta {
        tag_name: tag.into(),
        published_at: None,
        prerelease: parse_version(tag).is_some_and(|v| !v.prerelease.is_empty()),
        assets,
    }))
}

/// A first install must not overwrite a partial installation or a file that appeared while it ran.
/// Only an explicit tag authorizes that replacement.
fn require_fresh(install_dir: &Path, staged: &[(String, PathBuf)]) -> Result<(), String> {
    for (name, _) in staged {
        if !matches!(install_dir.join(name).symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(format!(
                "cannot verify a fresh destination for {name}; check the installed files before choosing --version"
            ));
        }
    }
    Ok(())
}

fn staging_dir(install_dir: &Path) -> Result<StagingDirGuard, String> {
    // Stage inside `install_dir` so final `rename` is guaranteed same-filesystem atomic.
    let dir = install_dir.join(format!(
        ".ouro-v2-update-staging-{}-{}",
        std::process::id(),
        random_hex(&OsRng, 8)
    ));
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("cannot create staging directory `{}`: {e}", dir.display()))?;
    Ok(StagingDirGuard(dir))
}

/// The one release that every program in `from` belongs to. `None` if one is missing or from
/// another build.
fn unpacked_release(from: &Path, target: ReleaseTarget) -> Option<String> {
    use ouro_daemon::installation::Record;
    let mut release: Option<(String, String)> = None;
    for name in ouro_core::build::release_binaries() {
        let path = from.join(format!("{name}{}", target.exe_suffix));
        if !path.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let record = Record::read_binary(&path, name)?;
        let this = (
            record.tag.filter(|tag| validate_tag(tag).is_ok())?,
            record.commit,
        );
        if release.get_or_insert_with(|| this.clone()) != &this {
            return None;
        }
    }
    release.map(|(tag, _)| tag)
}

/// Names the release's main program after the file it replaces. Reading a build needs the shipping
/// name, so this comes after every check of what was staged.
fn name_main(staged: &mut [(String, PathBuf)], shipped: &str, destination: &str) {
    for (name, _) in staged {
        if name == shipped {
            *name = destination.to_owned();
        }
    }
}

fn install_unpacked(
    from: &Path,
    version: String,
    install_dir: &Path,
    main_destination: &str,
    target: ReleaseTarget,
    lookup_problem: String,
) -> Result<UpdateResult, String> {
    let staging = staging_dir(install_dir)?;
    for name in ouro_core::build::release_binaries() {
        let name = format!("{name}{}", target.exe_suffix);
        // The bytes alone: a copy would keep a browser's quarantine mark, which stops a sense
        // from starting. A release this downloads has none either.
        std::fs::read(from.join(&name))
            .and_then(|bytes| std::fs::write(staging.0.join(&name), bytes))
            .map_err(|e| format!("cannot copy {name} from {}: {e}", from.display()))?;
    }
    let mut staged = Vec::new();
    collect_staged_binaries(&staging.0, 0, target.exe_suffix, &mut staged)?;
    if unpacked_release(&staging.0, target).as_ref() != Some(&version) {
        return Err(format!(
            "the release in {} changed while it was being copied, so nothing was installed",
            from.display()
        ));
    }
    name_main(&mut staged, &target.main_binary_name(), main_destination);
    require_fresh(install_dir, &staged)?;
    Ok(UpdateResult::InstalledUnpacked(UnpackedInstall {
        version,
        from: from.to_owned(),
        install_dir: install_dir.to_owned(),
        main: main_destination.to_owned(),
        installed_binaries: install_binaries_atomically(install_dir, &staged, true)?,
        lookup_problem,
    }))
}

/// Checks for (and optionally downloads, SHA-256-verifies, and atomically installs) an `ouro-v2`
/// release from GitHub Releases using `transport`.
pub fn run_update(
    opts: &UpdateOptions,
    transport: &dyn ReleaseTransport,
) -> Result<UpdateResult, String> {
    run_update_beside(opts, transport, default_install_dir().ok().as_deref(), None)
}

/// [`run_update`] for a release allowed to interrupt turns: only `pinned`'s tag, built from its
/// commit, since another release was never checked for that.
pub(crate) fn run_pinned_update(
    opts: &UpdateOptions,
    transport: &dyn ReleaseTransport,
    pinned: Option<(&str, &str)>,
) -> Result<UpdateResult, String> {
    run_update_beside(
        opts,
        transport,
        default_install_dir().ok().as_deref(),
        pinned,
    )
}

/// [`run_update`], with the folder the running program is in and the only release and commit it may install, if those are settled.
fn run_update_beside(
    opts: &UpdateOptions,
    transport: &dyn ReleaseTransport,
    beside: Option<&Path>,
    pinned: Option<(&str, &str)>,
) -> Result<UpdateResult, String> {
    validate_repo(&opts.repo)?;
    let main_destination = current_main_binary()?;
    if let Some(tag) = &opts.requested_version {
        validate_tag(tag)?;
    }

    let default_dir = opts.install_dir.is_none();
    let install_dir = match &opts.install_dir {
        Some(dir) => Some(dir.clone()),
        None if opts.check_only => None,
        None => Some(default_install_dir()?),
    };
    // What the destination holds now, whichever CLI put it there.
    let installed = || {
        let Some(dir) = &install_dir else {
            return Some(opts.current_version.clone());
        };
        let path = dir.join(&main_destination);
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(if default_dir {
                opts.current_version.clone()
            } else {
                NOT_INSTALLED.to_owned()
            }),
            Ok(meta) if meta.is_file() => ouro_daemon::installation::Record::read(&path)
                .and_then(|record| record.tag)
                .filter(|tag| parse_version(tag).is_some()),
            _ => None,
        }
    };
    let current = installed();
    if let Some(dir) = &install_dir {
        verify_native_destination(dir, &main_destination)?;
    }
    if current.is_none() && !opts.check_only && opts.requested_version.is_none() {
        return Err(UNVERIFIED.into());
    }
    let current_version = current.as_deref().unwrap_or("unverified");

    // A first install has a release at hand already: the one this program came in.
    let unpacked_instead = |problem: String| {
        if opts.requested_version.is_none()
            && pinned.is_none()
            && let Some(dir) = &install_dir
            && current_version == NOT_INSTALLED
            && !opts.check_only
            && opts.repo == DEFAULT_REPO
            && let Some(from) = beside
            && let Some(version) = unpacked_release(from, opts.target)
        {
            return install_unpacked(from, version, dir, &main_destination, opts.target, problem);
        }
        Err(problem)
    };

    let release = match &opts.requested_version {
        Some(tag) => release_for(transport, &opts.repo, tag)?,
        None => match latest_release(transport, &opts.repo) {
            Ok(release) => release,
            Err(problem) => return unpacked_instead(problem),
        },
    };
    if pinned.is_some_and(|(tag, _)| tag != release.tag_name) {
        return Err("the waiting release changed; its priority is checked at the next look".into());
    }
    let (archive_asset, checksums_asset) = match select_assets(&release, opts.target) {
        Ok(assets) => assets,
        Err(problem) => return unpacked_instead(problem),
    };

    let sums_bytes = match transport.get_bytes(&checksums_asset.download_url, MAX_CHECKSUMS_BYTES) {
        Ok(bytes) => bytes,
        Err(problem) => return unpacked_instead(problem),
    };
    let sums_text = String::from_utf8(sums_bytes)
        .map_err(|_| format!("{CHECKSUMS_ASSET_NAME} is not valid UTF-8"))?;
    let expected_sha256 = parse_sha256sums(&sums_text, &archive_asset.name)?;

    let update_available = match &opts.requested_version {
        Some(_) => {
            compare_versions(current_version, &release.tag_name) != Some(Ordering::Equal)
                && current_version.trim() != release.tag_name.trim()
        }
        None if current_version == NOT_INSTALLED => parse_version(&release.tag_name).is_some(),
        None => current.is_some() && is_newer(current_version, &release.tag_name),
    };
    if current_version == NOT_INSTALLED && !update_available {
        return Err(
            "no versioned release to install automatically; choose an explicit --version".into(),
        );
    }

    let mut check_report = CheckReport {
        current_version: current_version.to_owned(),
        latest_version: release.tag_name.clone(),
        update_available,
        target: opts.target.triple.to_string(),
        repo: opts.repo.clone(),
        asset: archive_asset.name.clone(),
        download_url: archive_asset.download_url.clone(),
        sha256: expected_sha256.clone(),
    };

    let install_dir = match &install_dir {
        Some(dir) if !opts.check_only => dir.clone(),
        _ => return Ok(UpdateResult::Check(check_report)),
    };

    if !update_available && opts.requested_version.is_none() {
        return Ok(UpdateResult::UpToDate(check_report));
    }

    let archive_bytes = match transport.get_bytes(&archive_asset.download_url, MAX_ARCHIVE_BYTES) {
        Ok(bytes) => bytes,
        Err(problem) => return unpacked_instead(problem),
    };
    let verified_sha256 = verify_sha256(&archive_bytes, &expected_sha256)?;

    let staging = staging_dir(&install_dir)?;
    let staging_dir = &staging.0;

    let archive_file = staging_dir.join(&archive_asset.name);
    std::fs::write(&archive_file, &archive_bytes)
        .map_err(|e| format!("cannot write staged archive: {e}"))?;

    let extract_dir = staging_dir.join("extracted");
    match opts.target.archive_ext {
        "tar.gz" => {
            std::fs::create_dir_all(&extract_dir)
                .map_err(|e| format!("cannot create extraction directory: {e}"))?;
            extract_tar_gz(&archive_file, &extract_dir)?;
        }
        "zip" => extract_zip(&archive_file, &extract_dir)?,
        other => return Err(format!("unsupported archive format `{other}`")),
    }

    let mut staged_binaries = Vec::new();
    collect_staged_binaries(
        &extract_dir,
        0,
        opts.target.exe_suffix,
        &mut staged_binaries,
    )?;
    let main_bin = opts.target.main_binary_name();
    if !staged_binaries.iter().any(|(name, _)| name == &main_bin) {
        return Err(format!(
            "release archive `{}` did not contain `{main_bin}`",
            archive_asset.name
        ));
    }
    if let Some((_, commit)) = pinned {
        for (name, path) in &staged_binaries {
            let binary = name.strip_suffix(opts.target.exe_suffix).unwrap_or(name);
            if !ouro_daemon::installation::Record::read_binary(path, binary)
                .is_some_and(|record| record.commit == commit)
            {
                return Err(format!(
                    "{name} is not the build whose priority was checked; nothing was installed"
                ));
            }
        }
    }
    name_main(&mut staged_binaries, &main_bin, &main_destination);

    // Another install may have finished during the download; an older answer never replaces it.
    let now = installed();
    if opts.requested_version.is_none() && now != current {
        let now = now.ok_or(UNVERIFIED)?;
        if previous::hold(&install_dir, SystemClock.now_ms()).is_some() {
            return Err(format!(
                "someone went back to {now} during the download, so nothing was changed"
            ));
        }
        if !is_newer(&now, &release.tag_name) {
            check_report.current_version = now;
            check_report.update_available = false;
            return Ok(UpdateResult::UpToDate(check_report));
        }
    }

    if current_version == NOT_INSTALLED && opts.requested_version.is_none() {
        require_fresh(&install_dir, &staged_binaries)?;
    }
    // Even an explicit version must not replace a v1 shim that appeared during the download.
    verify_native_destination(&install_dir, &main_destination)?;
    let installed_binaries = install_binaries_atomically(&install_dir, &staged_binaries, true)?;
    let held = previous::hold_if_older_named(
        &install_dir,
        current.as_deref(),
        Some(&release.tag_name),
        SystemClock.now_ms(),
        &main_destination,
    );

    Ok(UpdateResult::Installed(InstallReport {
        current_version: current_version.to_owned(),
        latest_version: release.tag_name,
        updated: true,
        target: opts.target.triple.to_string(),
        repo: opts.repo.clone(),
        asset: archive_asset.name,
        sha256: verified_sha256,
        install_dir,
        installed_binaries,
        held,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn release_bytes(tag: &str) -> Vec<u8> {
        let sha = "1".repeat(40);
        format!("\x1eouro-v2-build:{sha}|{sha}|true|false|{tag}|{sha}|{sha}|\x1e").into_bytes()
    }

    /// On Unix only a child opens the copy for writing. Otherwise a parallel test's fork can
    /// inherit the writer until exec, and Linux refuses to run the copy (ETXTBSY).
    fn copy_this_program(to: &Path) {
        let this = std::env::current_exe().unwrap();
        #[cfg(unix)]
        {
            let copied = Command::new("/bin/cp").arg(&this).arg(to).status().unwrap();
            assert!(
                copied.success(),
                "copying to {} failed: {copied}",
                to.display()
            );
        }
        #[cfg(not(unix))]
        std::fs::copy(&this, to).unwrap();
    }

    #[test]
    fn either_native_update_name_replaces_and_rolls_back_only_itself() {
        const CHILD: &str = "OURO_EITHER_NAME_UPDATE_FIXTURE";
        const SELF: &str = "OURO_EITHER_NAME_SELF_REPLACEMENT";
        if let Ok(expected) = std::env::var(CHILD) {
            assert_eq!(current_main_binary().unwrap(), expected);
            let target = current_target().unwrap();
            let manual = crate::auto_update::line(
                true,
                crate::launchd_check::UpdateJob::Missing,
                None,
                &crate::auto_update::State::default(),
                None,
            );
            let command = expected.strip_suffix(target.exe_suffix).unwrap();
            assert!(
                manual.says.contains(&format!("`{command} update`")),
                "{}",
                manual.says
            );
            let temporary = tempfile::tempdir().unwrap();
            let executable = std::env::current_exe().unwrap();
            let native_dir = default_install_dir().unwrap();
            assert_eq!(
                native_dir,
                executable.canonicalize().unwrap().parent().unwrap()
            );
            let self_replacement = std::env::var_os(SELF).is_some();
            let dir = if self_replacement {
                native_dir.as_path()
            } else {
                temporary.path()
            };
            let destination = dir.join(&expected);
            let old = if self_replacement {
                std::fs::read(&executable).unwrap()
            } else {
                release_bytes("v2-2.0.1")
            };
            let new = release_bytes("v2-2.0.2");
            if !self_replacement {
                std::fs::write(&destination, &old).unwrap();
            }
            let other = if expected == target.main_binary_name() {
                format!("ouro{}", target.exe_suffix)
            } else {
                target.main_binary_name()
            };
            let neighbour = dir.join(other);
            std::fs::write(&neighbour, b"unrelated neighbouring program").unwrap();
            let tag = "v2-2.0.2";
            let archive_name = target.archive_name(tag);
            let archive = build_mock_archive(
                target,
                tag,
                &[("ouro-v2", &new), ("sense-mail", b"new sense")],
            );
            let sums_url = "https://example.invalid/SHA256SUMS.txt";
            let asset_url = "https://example.invalid/archive";
            let release = json!({
                "tag_name": tag, "draft": false, "prerelease": false,
                "assets": [
                    {"name": archive_name, "browser_download_url": asset_url},
                    {"name": CHECKSUMS_ASSET_NAME, "browser_download_url": sums_url}
                ]
            });
            let transport = MockTransport {
                json_map: {
                    let mut releases = published(std::slice::from_ref(&release));
                    releases.insert(
                        format!("https://api.github.com/repos/{DEFAULT_REPO}/releases/tags/{tag}"),
                        release.clone(),
                    );
                    releases
                },
                bytes_map: BTreeMap::from([
                    (
                        sums_url.into(),
                        format!("{}  {archive_name}\n", sha256_hex(&archive)).into_bytes(),
                    ),
                    (asset_url.into(), archive),
                ]),
            };
            // A first install from the unpacked release goes in under the running name too.
            let unpacked = temporary.path().join("unpacked");
            std::fs::create_dir(&unpacked).unwrap();
            let sha = "1".repeat(40);
            for name in ouro_core::build::release_binaries() {
                let sense = match name {
                    "ouro-v2" => String::new(),
                    sense => format!("{sense}:"),
                };
                std::fs::write(
                    unpacked.join(format!("{name}{}", target.exe_suffix)),
                    format!(
                        "\x1eouro-v2-build:{sense}{sha}|{sha}|true|false|{tag}|{sha}|{sha}|\x1e"
                    ),
                )
                .unwrap();
            }
            let first = temporary.path().join("first");
            let fresh = UpdateOptions {
                current_version: tag.into(),
                repo: DEFAULT_REPO.into(),
                requested_version: None,
                check_only: false,
                install_dir: Some(first.clone()),
                target,
            };
            let refusing = RunsOut(std::cell::Cell::new(0));
            let UpdateResult::InstalledUnpacked(done) =
                run_update_beside(&fresh, &refusing, Some(&unpacked), None).unwrap()
            else {
                panic!("the unpacked release should be installed");
            };
            assert_eq!(done.main, expected);
            assert_eq!(
                std::fs::read(first.join(&expected)).unwrap(),
                std::fs::read(unpacked.join(target.main_binary_name())).unwrap()
            );
            assert_eq!(
                first.join(target.main_binary_name()).exists(),
                expected == target.main_binary_name()
            );

            let mut opts = UpdateOptions {
                current_version: "v2-2.0.1".into(),
                repo: DEFAULT_REPO.into(),
                requested_version: self_replacement.then(|| tag.to_owned()),
                check_only: true,
                install_dir: Some(dir.to_path_buf()),
                target,
            };
            let UpdateResult::Check(check) = run_update(&opts, &transport).unwrap() else {
                panic!("expected check");
            };
            if !self_replacement {
                assert_eq!(check.current_version, "v2-2.0.1");
            }
            assert!(check.update_available);
            assert_eq!(std::fs::read(&destination).unwrap(), old);
            opts.check_only = false;
            let UpdateResult::Installed(installed) = run_update(&opts, &transport).unwrap() else {
                panic!("expected install");
            };
            assert!(installed.installed_binaries.contains(&expected));
            assert_eq!(std::fs::read(&destination).unwrap(), new);
            assert_eq!(
                std::fs::read(&neighbour).unwrap(),
                b"unrelated neighbouring program"
            );
            assert_eq!(
                std::fs::read(previous::folder(dir).join(&expected)).unwrap(),
                old
            );
            assert_eq!(current_main_binary().unwrap(), expected);
            assert_eq!(default_install_dir().unwrap(), native_dir);
            if !self_replacement {
                assert_eq!(
                    previous::kept(dir).unwrap().tag.as_deref(),
                    Some("v2-2.0.1")
                );
            }
            previous::put_back(dir, true).unwrap();
            assert_eq!(std::fs::read(&destination).unwrap(), old);
            assert_eq!(current_main_binary().unwrap(), expected);
            if self_replacement {
                assert!(
                    previous::hold_if_older(dir, Some("v2-2.0.2"), Some("v2-2.0.1"), 1000)
                        .unwrap()
                        .is_some()
                );
            }
            previous::put_back(dir, true).unwrap();
            assert_eq!(std::fs::read(&destination).unwrap(), new);
            assert_eq!(
                std::fs::read(&neighbour).unwrap(),
                b"unrelated neighbouring program"
            );
            if expected == format!("ouro{}", target.exe_suffix) {
                std::fs::write(&destination, b"v1 shim or unrelated program").unwrap();
                opts.requested_version = Some(tag.into());
                let mut transport = transport;
                transport.json_map.insert(
                    format!("https://api.github.com/repos/{DEFAULT_REPO}/releases/tags/{tag}"),
                    release,
                );
                assert!(
                    run_update(&opts, &transport)
                        .unwrap_err()
                        .contains("not a verified native v2")
                );
                assert_eq!(
                    std::fs::read(&destination).unwrap(),
                    b"v1 shim or unrelated program"
                );
                std::fs::write(&destination, &old).unwrap();
                let racing = Racing(
                    &transport,
                    destination.clone(),
                    b"new unrelated program".to_vec(),
                );
                assert!(
                    run_update(&opts, &racing)
                        .unwrap_err()
                        .contains("not a verified native v2")
                );
                assert_eq!(
                    std::fs::read(&destination).unwrap(),
                    b"new unrelated program"
                );
            }
            return;
        }
        for (name, self_replacement) in [
            ("ouro", false),
            ("ouro-v2", false),
            ("ouro", true),
            ("ouro-v2", true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let filename = format!("{name}{}", std::env::consts::EXE_SUFFIX);
            let executable = dir.path().join(&filename);
            copy_this_program(&executable);
            let mut child = Command::new(&executable);
            child
                .args([
                    "--exact",
                    "updater::tests::either_native_update_name_replaces_and_rolls_back_only_itself",
                    "--nocapture",
                ])
                .env(CHILD, &filename);
            if self_replacement {
                child.env(SELF, "true");
            }
            let output = child.output().unwrap();
            assert!(
                output.status.success(),
                "{filename}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let native = dir.path().join("native");
            let links = dir.path().join("links");
            std::fs::create_dir(&native).unwrap();
            std::fs::create_dir(&links).unwrap();
            let executable = native.join("ouro-v2");
            copy_this_program(&executable);
            let link = links.join("ouro");
            std::os::unix::fs::symlink(&executable, &link).unwrap();
            let output = Command::new(&link)
                .args([
                    "--exact",
                    "updater::tests::either_native_update_name_replaces_and_rolls_back_only_itself",
                ])
                .env(CHILD, "ouro-v2")
                .env(SELF, "true")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(std::fs::read_link(&link).unwrap(), executable);
        }
    }

    struct MockTransport {
        json_map: BTreeMap<String, Value>,
        bytes_map: BTreeMap<String, Vec<u8>>,
    }

    /// Another install writes its binary while this one downloads.
    struct Racing<'a>(&'a MockTransport, PathBuf, Vec<u8>);

    impl ReleaseTransport for Racing<'_> {
        fn get_json(&self, url: &str) -> Result<Value, String> {
            self.0.get_json(url)
        }

        fn get_bytes(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
            std::fs::write(&self.1, &self.2).unwrap();
            self.0.get_bytes(url, max_bytes)
        }
    }

    impl ReleaseTransport for MockTransport {
        fn get_json(&self, url: &str) -> Result<Value, String> {
            self.json_map
                .get(url)
                .cloned()
                .ok_or_else(|| format!("nothing at {url} {NOT_THERE}"))
        }

        fn get_bytes(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
            let data = self
                .bytes_map
                .get(url)
                .cloned()
                .ok_or_else(|| format!("no such file in test: {url}: status code 404"))?;
            if data.len() > max_bytes {
                return Err("exceeded max_bytes".into());
            }
            Ok(data)
        }
    }

    fn build_mock_archive(target: ReleaseTarget, tag: &str, binaries: &[(&str, &[u8])]) -> Vec<u8> {
        let tmp = tempfile::tempdir().unwrap();
        let stem = format!("ouro-v2-{tag}-{}", target.triple);
        let payload_dir = tmp.path().join(&stem);
        std::fs::create_dir_all(&payload_dir).unwrap();
        for (name, bytes) in binaries {
            let file = payload_dir.join(format!("{name}{}", target.exe_suffix));
            std::fs::write(&file, bytes).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let archive_path = tmp.path().join(target.archive_name(tag));
        if target.archive_ext == "tar.gz" {
            let status = Command::new(tar_executable())
                .arg("-czf")
                .arg(&archive_path)
                .arg("-C")
                .arg(tmp.path())
                .arg(&stem)
                .status()
                .unwrap();
            assert!(status.success(), "tar -czf failed");
        } else {
            #[cfg(windows)]
            {
                let src_q = ps_single_quote(&tmp.path().join(&stem).to_string_lossy());
                let dst_q = ps_single_quote(&archive_path.to_string_lossy());
                let script = format!(
                    "$ErrorActionPreference = 'Stop'; \
                     Add-Type -AssemblyName System.IO.Compression.FileSystem; \
                     [System.IO.Compression.ZipFile]::CreateFromDirectory({src_q}, {dst_q}, [System.IO.Compression.CompressionLevel]::Fastest, $true)"
                );
                let status = Command::new("powershell")
                    .args(["-NoProfile", "-NonInteractive", "-Command", &script])
                    .status()
                    .unwrap();
                assert!(status.success(), "powershell CreateFromDirectory failed");
            }
            #[cfg(not(windows))]
            {
                panic!("zip creation test helper is only invoked on windows targets");
            }
        }
        std::fs::read(&archive_path).unwrap()
    }

    /// GitHub, when its limit runs out after it has listed the tags.
    struct RunsOut(std::cell::Cell<u32>);
    impl ReleaseTransport for RunsOut {
        fn get_json(&self, url: &str) -> Result<Value, String> {
            self.0.set(self.0.get() + 1);
            if url.ends_with("tags/v2-") {
                return Ok(json!([
                    {"ref": "refs/tags/v2-alpha.6"},
                    {"ref": "refs/tags/v2-alpha.7"}
                ]));
            }
            Err(format!("{RATE_LIMITED} is used up"))
        }
        fn get_bytes(&self, _: &str, _: usize) -> Result<Vec<u8>, String> {
            Err("connection reset".into())
        }
    }

    #[test]
    fn a_first_install_uses_the_unpacked_release_when_github_cant_be_asked() {
        let target = current_target().unwrap();
        let sha = "1".repeat(40);
        let stamp = |name: &str, tag: &str| {
            let name = match name {
                "ouro-v2" => String::new(),
                sense => format!("{sense}:"),
            };
            format!("\x1eouro-v2-build:{name}{sha}|{sha}|true|false|{tag}|{sha}|{sha}|\x1e")
        };
        let dir = tempfile::tempdir().unwrap();
        let unpacked = dir.path().join("unpacked");
        std::fs::create_dir(&unpacked).unwrap();
        let file = |name: &str| unpacked.join(format!("{name}{}", target.exe_suffix));
        for name in ouro_core::build::release_binaries() {
            std::fs::write(file(name), stamp(name, "v2-alpha.7")).unwrap();
        }
        std::fs::write(unpacked.join("README.md"), "notes").unwrap();
        let refusing = RunsOut(std::cell::Cell::new(0));
        let bin = dir.path().join("bin");
        let mut opts = UpdateOptions {
            current_version: "v2-alpha.7".into(),
            repo: DEFAULT_REPO.into(),
            requested_version: None,
            check_only: false,
            install_dir: Some(bin.clone()),
            target,
        };
        let run = |opts: &UpdateOptions| run_update_beside(opts, &refusing, Some(&unpacked), None);

        // Neither a chosen version, another repository nor a check gets what is at hand.
        opts.requested_version = Some("v2-alpha.8".into());
        assert!(run(&opts).is_err());
        opts.requested_version = None;
        opts.repo = "someone/else".into();
        assert!(run(&opts).is_err());
        opts.repo = DEFAULT_REPO.into();
        opts.check_only = true;
        assert!(run(&opts).is_err());
        opts.check_only = false;
        // Nor does an update that may only install the release it named.
        let named = Some(("v2-alpha.7", ""));
        assert!(run_update_beside(&opts, &refusing, Some(&unpacked), named).is_err());

        // Nor does a folder with a program missing or from another release.
        let mail = file("sense-mail");
        std::fs::remove_file(&mail).unwrap();
        assert!(run(&opts).unwrap_err().starts_with(RATE_LIMITED));
        std::fs::write(&mail, stamp("sense-mail", "v2-alpha.6")).unwrap();
        assert!(run(&opts).is_err());
        assert!(!bin.exists());
        std::fs::write(&mail, stamp("sense-mail", "v2-alpha.7")).unwrap();

        // Half an installation is left as it is.
        std::fs::create_dir(&bin).unwrap();
        let theirs = bin.join(format!("sense-mail{}", target.exe_suffix));
        std::fs::write(&theirs, "theirs").unwrap();
        assert!(run(&opts).unwrap_err().contains("sense-mail"));
        assert_eq!(std::fs::read_dir(&bin).unwrap().count(), 1);
        std::fs::remove_file(&theirs).unwrap();

        let UpdateResult::InstalledUnpacked(done) = run(&opts).unwrap() else {
            panic!("the unpacked release should be installed");
        };
        assert_eq!(done.version, "v2-alpha.7");
        assert_eq!(done.from, unpacked);
        assert!(done.lookup_problem.starts_with(RATE_LIMITED));
        for name in ouro_core::build::release_binaries() {
            let installed = bin.join(format!("{name}{}", target.exe_suffix));
            assert_eq!(
                std::fs::read(&installed).unwrap(),
                std::fs::read(file(name)).unwrap()
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = installed.metadata().unwrap().permissions().mode();
                assert_ne!(mode & 0o111, 0, "{name} must be executable");
            }
        }
        assert_eq!(
            std::fs::read_dir(&bin).unwrap().count(),
            done.installed_binaries.len()
        );
        // An install that is there already isn't a first one.
        assert!(run(&opts).is_err());

        // A newer release that is found and then can't be downloaded doesn't stop a first install.
        let mut files = tagged_files(&["v2-alpha.8"], "v2-alpha.8", b"");
        files.retain(|url, _| !url.ends_with(&target.archive_name("v2-alpha.8")));
        let cut_off = Refusing {
            files,
            down: true,
            asked: Default::default(),
        };
        opts.install_dir = Some(dir.path().join("other"));
        let UpdateResult::InstalledUnpacked(done) =
            run_update_beside(&opts, &cut_off, Some(&unpacked), None).unwrap()
        else {
            panic!("the unpacked release should be installed");
        };
        assert_eq!(done.version, "v2-alpha.7");
        assert!(done.lookup_problem.ends_with("status code 503"));
    }

    #[test]
    fn a_refused_lookup_says_when_github_answers_again() {
        let says = |status: u16, headers: &str, body: &str, signed_in: bool| {
            let raw = format!("HTTP/1.1 {status} No\r\n{headers}\r\n{body}");
            // The clock reads 02:35:10 UTC.
            refused(
                status,
                raw.parse().unwrap(),
                "https://api.github.com/x",
                signed_in,
                1_798_425_310,
            )
        };
        let used_up = "x-ratelimit-remaining: 0\r\nx-ratelimit-reset: 1798426801\r\n";
        let anonymous = says(403, used_up, "", false);
        assert!(anonymous.contains(ANONYMOUS), "{anonymous}");
        assert!(
            anonymous.ends_with("it resets at 03:01 UTC, in 26 min"),
            "{anonymous}"
        );
        assert!(!says(403, used_up, "", true).contains(ANONYMOUS));
        let wait = says(429, "retry-after: 60\r\n", "", true);
        assert!(wait.ends_with("it resets at 02:37 UTC, in 2 min"), "{wait}");
        let unsaid = says(403, "", "API rate limit exceeded", false);
        assert!(unsaid.contains("within the hour"), "{unsaid}");
        let denied = says(
            403,
            "x-ratelimit-remaining: 41\r\nx-ratelimit-reset: 1798426801\r\n",
            "no",
            true,
        );
        assert!(!denied.starts_with(RATE_LIMITED), "{denied}");
    }

    #[test]
    fn target_detection_covers_all_five_release_platforms_and_rejects_unknown() {
        assert_eq!(
            detect_target("macos", "aarch64").unwrap().triple,
            "aarch64-apple-darwin"
        );
        assert_eq!(
            detect_target("macos", "x86_64").unwrap().triple,
            "x86_64-apple-darwin"
        );
        assert_eq!(
            detect_target("linux", "aarch64").unwrap().triple,
            "aarch64-unknown-linux-gnu"
        );
        assert_eq!(
            detect_target("linux", "x86_64").unwrap().triple,
            "x86_64-unknown-linux-gnu"
        );
        let win = detect_target("windows", "x86_64").unwrap();
        assert_eq!(win.triple, "x86_64-pc-windows-msvc");
        assert_eq!(win.archive_ext, "zip");
        assert_eq!(win.exe_suffix, ".exe");
        assert!(detect_target("freebsd", "riscv64").is_err());
    }

    #[test]
    fn whatever_a_build_is_made_from_releases_itself() {
        let workflow = include_str!("../../../../.github/workflows/rust-v2-release.yml");
        let (push, _) = workflow.split_once("workflow_dispatch:").unwrap();
        for input in source::INPUTS {
            let path = match input.strip_prefix("../") {
                Some(at_root) => at_root.to_owned(),
                None => format!("engine/{input}"),
            };
            let path = path.split("/config").next().unwrap();
            assert!(
                push.contains(&format!("- \"{path}\""))
                    || push.contains(&format!("- \"{path}/**\"")),
                "a merge that changes only {path} would never be released"
            );
        }
    }

    #[test]
    fn a_mac_on_the_last_alpha_moves_to_2_0_0_and_on_from_there() {
        assert!(is_newer("v2-alpha.120", "v2-2.0.0"));
        assert!(is_newer("v2-2.0.0", "v2-2.0.1"));
        assert!(is_newer("v2-2.0.9", "v2-2.0.10"));
        assert!(!is_newer("v2-2.0.0", "v2-alpha.121"));
    }

    #[test]
    fn semver_and_alpha_prerelease_comparison_orders_correctly() {
        // Full SemVer 2.0.0 tags
        assert!(is_newer("v2-0.1.0-alpha.1", "v2-0.1.0-alpha.2"));
        assert!(is_newer("v2-0.1.0-alpha.2", "v2-0.1.0-alpha.10"));
        assert!(is_newer("v2-0.1.0-alpha.10", "v2-0.1.0-beta.1"));
        assert!(is_newer("v2-0.1.0-beta.1", "v2-0.1.0-rc.1"));
        assert!(is_newer("v2-0.1.0-rc.1", "v2-0.1.0"));
        assert!(is_newer("0.1.0", "v2-0.2.0-alpha.1"));
        assert!(!is_newer("0.1.0", "v2-0.1.0"));
        assert!(!is_newer("v2-0.2.0", "v2-0.1.9"));
        assert_eq!(compare_versions("v2-0.1.0", "0.1.0"), Some(Ordering::Equal));

        // Short `v2-<prerelease>.<N>` tags (e.g. live `v2-alpha.6` -> `v2-alpha.7` releases)
        assert_eq!(
            compare_versions("v2-alpha.6", "v2-alpha.7"),
            Some(Ordering::Less)
        );
        assert!(is_newer("v2-alpha.6", "v2-alpha.7"));
        assert!(!is_newer("v2-alpha.7", "v2-alpha.6"));
        assert_eq!(
            compare_versions("v2-alpha.9", "v2-alpha.10"),
            Some(Ordering::Less)
        );
        assert!(is_newer("v2-alpha.9", "v2-alpha.10"));
        assert_eq!(
            compare_versions("v2-alpha.7", "v2-alpha.7"),
            Some(Ordering::Equal)
        );
        assert!(!is_newer("v2-alpha.7", "v2-alpha.7"));
        assert_eq!(
            compare_versions("v2-alpha.7", "v2-beta.1"),
            Some(Ordering::Less)
        );
        assert!(is_newer("v2-alpha.7", "v2-beta.1"));
        assert!(is_newer("v2-beta.1", "v2-rc.1"));
        assert!(is_newer("v2-rc.1", "v2-0.1.0"));
        assert_eq!(
            compare_versions("v2-alpha.7", "v2-0.1.0"),
            Some(Ordering::Less)
        );
        assert!(is_newer("v2-alpha.7", "v2-0.1.0"));
        assert!(is_newer("v2-alpha.7", "v2-0.1.0-alpha.1"));

        // Unversioned labels remain `None` so dryrun/dev builds still see real releases as newer.
        assert_eq!(parse_version("v2-dryrun"), None);
        assert_eq!(parse_version("v2-foo.bar"), None);
        assert_eq!(parse_version("v2-alpha."), None);
        assert!(is_newer("v2-dryrun", "v2-alpha.7"));

        // Short prereleases go by number, and a full version is above them all.
        let refs = [
            "refs/tags/v2-alpha.6",
            "refs/tags/v2-alpha.10",
            "refs/tags/v2-dryrun",
            "refs/tags/v2-0.1.0",
            "refs/tags/v2-rc.1",
            "refs/tags/v2-alpha.7",
        ];
        assert_eq!(
            newest_first(refs.into_iter()),
            [
                "v2-0.1.0",
                "v2-rc.1",
                "v2-alpha.10",
                "v2-alpha.7",
                "v2-alpha.6"
            ]
        );
    }

    /// What GitHub serves outside its API: every tag in git's own list, and the files of the one
    /// published release.
    fn tagged_files(tags: &[&str], published: &str, archive: &[u8]) -> BTreeMap<String, Vec<u8>> {
        let sha = "1".repeat(40);
        let mut refs = String::new();
        for tag in tags {
            refs += &format!("0041{sha} refs/tags/{tag}\n");
        }
        refs += "0000";
        let site = format!("https://github.com/{DEFAULT_REPO}");
        let files = format!("{site}/releases/download/{published}");
        let name = current_target().unwrap().archive_name(published);
        let sums = format!("{}  {name}\n", sha256_hex(archive));
        BTreeMap::from([
            (tag_list_url(DEFAULT_REPO), refs.into_bytes()),
            (format!("{files}/{CHECKSUMS_ASSET_NAME}"), sums.into_bytes()),
            (format!("{files}/{name}"), archive.to_vec()),
        ])
    }

    /// The API refuses every request, as it does once this internet address has used its 60 an
    /// hour, and a missing file is a 404 unless `down`.
    struct Refusing {
        files: BTreeMap<String, Vec<u8>>,
        down: bool,
        asked: std::cell::RefCell<Vec<String>>,
    }

    impl ReleaseTransport for Refusing {
        fn get_json(&self, url: &str) -> Result<Value, String> {
            Err(format!("HTTP 403 for `{url}`"))
        }

        fn get_bytes(&self, url: &str, _: usize) -> Result<Vec<u8>, String> {
            self.asked.borrow_mut().push(url.into());
            let status = if self.down { 503 } else { 404 };
            self.files
                .get(url)
                .cloned()
                .ok_or_else(|| format!("download failed for `{url}`: {url}: status code {status}"))
        }
    }

    #[test]
    fn a_look_reads_only_the_tags_and_the_files_of_newer_ones() {
        let target = current_target().unwrap();
        let look = |tags: &[&str], installed: Option<&str>| {
            let github = Refusing {
                files: tagged_files(tags, "v2-2.0.10", b"archive"),
                down: false,
                asked: Default::default(),
            };
            let found = newer_release(&github, installed, target);
            (found, github.asked.into_inner())
        };
        // 2.0.11 is tagged and its files aren't up yet.
        let tags = ["v2-2.0.9", "v2-2.0.11", "v2-2.0.10"];
        let (found, asked) = look(&tags, Some("v2-2.0.9"));
        assert_eq!(found, Ok(Some("v2-2.0.10".into())));
        assert_eq!(asked.len(), 3, "{asked:?}");
        let (found, asked) = look(&tags[..1], Some("v2-2.0.9"));
        assert_eq!((found, asked.len()), (Ok(None), 1));
        assert_eq!(look(&tags, None), (Ok(None), vec![]));

        let mut files = tagged_files(&tags, "v2-2.0.10", b"archive");
        let list = files.get_mut(&tag_list_url(DEFAULT_REPO)).unwrap();
        list.truncate(90);
        let cut = Refusing {
            files,
            down: false,
            asked: Default::default(),
        };
        let err = newer_release(&cut, Some("v2-2.0.9"), target).unwrap_err();
        assert!(err.contains("incomplete"), "{err}");
    }

    #[test]
    fn git_answers_the_tag_request_with_only_the_v2_tags() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().to_path_buf();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(["-c", "user.name=a", "-c", "user.email=a@example.invalid"])
                .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "a"]);
        for tag in ["v1-9.0.0", "v2-2.0.9", "v2-2.0.10"] {
            git(&["tag", tag]);
        }
        for n in [3699, 3700, 3728, 3755, 4900] {
            git(&["commit", "-q", "--allow-empty", "-m", "b"]);
            git(&["tag", &format!("v0.1.0-alpha.{n}")]);
        }

        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let url = format!("http://{}/git-upload-pack", server.server_addr());
        let served = repo.clone();
        let answers = std::thread::spawn(move || {
            for _ in 0..2 {
                let mut req = server.recv().unwrap();
                let protocol = req
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Git-Protocol"))
                    .map(|h| h.value.to_string())
                    .unwrap_or_default();
                let mut child = Command::new("git")
                    .args(["upload-pack", "--stateless-rpc"])
                    .arg(&served)
                    .env("GIT_PROTOCOL", protocol)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
                std::io::copy(req.as_reader(), &mut child.stdin.take().unwrap()).unwrap();
                let out = child.wait_with_output().unwrap();
                req.respond(tiny_http::Response::from_data(out.stdout))
                    .unwrap();
            }
        });
        let mut transport = HttpsReleaseTransport::new("v2-2.0.9").with_github_token(None);
        transport.allow_http_in_tests = true;
        let list = transport.ask_for_tags(&url, &list_refs([V2_TAGS])).unwrap();
        let (line, n) = ouro_tag("0.1.0-alpha.3700").unwrap();
        let tags = ouro_tags(&line, n);
        let request = list_refs(tags.iter().map(String::as_str));
        let ouro = transport.ask_for_tags(&url, &request).unwrap();
        answers.join().unwrap();
        assert!(!String::from_utf8_lossy(&list).contains("v1-"));

        let mut files = tagged_files(&["v2-2.0.10"], "v2-2.0.10", b"archive");
        files.insert(tag_list_url(DEFAULT_REPO), list);
        let github = Refusing {
            files,
            down: false,
            asked: Default::default(),
        };
        let found = newer_release(&github, Some("v2-2.0.9"), current_target().unwrap());
        assert_eq!(found, Ok(Some("v2-2.0.10".into())));

        // `ouro`'s own releases, asked for by the hundred: 4900 is further ahead than a look sees.
        let commit = |tag: &str| {
            let out = Command::new("git")
                .args(["rev-parse", tag])
                .current_dir(&repo)
                .output()
                .unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        let newer = [3728, 3755].map(|n| OuroRelease {
            version: format!("0.1.0-alpha.{n}"),
            commit: commit(&format!("v0.1.0-alpha.{n}")),
        });
        assert_eq!(
            newer_ouro_in(&ouro, &line, n),
            Ok((commit("v0.1.0-alpha.3700"), newer.to_vec()))
        );
        assert!(newer_ouro_in(&ouro, &line, 3701).is_err());
        assert!(newer_ouro_in(&ouro[..90], &line, n).is_err());
    }

    #[test]
    #[ignore = "asks GitHub"]
    fn github_lists_the_v2_tags_to_someone_who_is_not_signed_in() {
        let transport = HttpsReleaseTransport::new("v2-2.0.0").with_github_token(None);
        let list = transport.tag_list(DEFAULT_REPO).unwrap();
        assert!(list.len() < 100_000, "{} bytes", list.len());
        let found = newer_release(&transport, Some("v2-2.0.0"), current_target().unwrap());
        assert!(found.unwrap().is_some());
    }

    #[test]
    fn a_release_is_found_and_installed_while_the_api_refuses() {
        let target = current_target().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join(target.main_binary_name());
        let tag = "v2-2.0.10";
        let new = release_bytes(tag);
        let archive = build_mock_archive(target, tag, &[("ouro-v2", &new)]);
        // 2.0.11 is tagged with no published release.
        let tags = ["v2-2.0.9", "v2-2.0.11", tag, "v2-dryrun"];
        let mut github = Refusing {
            files: tagged_files(&tags, tag, &archive),
            down: false,
            asked: Default::default(),
        };
        let mut opts = UpdateOptions {
            current_version: "v2-2.0.9".into(),
            repo: DEFAULT_REPO.into(),
            requested_version: None,
            check_only: false,
            install_dir: Some(dir.path().to_path_buf()),
            target,
        };
        for asked_for in [None, Some(tag.to_string())] {
            std::fs::write(&bin, release_bytes("v2-2.0.9")).unwrap();
            opts.requested_version = asked_for;
            run_update(&opts, &github).unwrap();
            assert_eq!(std::fs::read(&bin).unwrap(), new);
        }

        // A tag nobody released keeps GitHub's own answer.
        opts.requested_version = Some("v2-2.0.11".into());
        let err = run_update(&opts, &github).unwrap_err();
        assert!(err.starts_with("HTTP 403 for"), "{err}");
        assert!(!err.contains("either"), "{err}");

        // Finding no release doesn't hide why the API couldn't be asked.
        opts.requested_version = None;
        let bare = Refusing {
            files: tagged_files(&["v2-2.0.11"], tag, &archive),
            down: false,
            asked: Default::default(),
        };
        let err = run_update(&opts, &bare).unwrap_err();
        assert!(err.starts_with("HTTP 403 for"), "{err}");
        assert!(err.ends_with(NO_RELEASES), "{err}");

        // A network that fails isn't a missing release: it ends the look at the first file.
        github.down = true;
        github.asked.borrow_mut().clear();
        let err = run_update(&opts, &github).unwrap_err();
        assert!(err.starts_with("HTTP 403 for"), "{err}");
        assert!(err.ends_with("status code 503"), "{err}");
        assert_eq!(github.asked.borrow().len(), 2);
    }

    /// What GitHub answers about these releases: every tag's name, and each release under its tag.
    fn published(releases: &[Value]) -> BTreeMap<String, Value> {
        let api = format!("https://api.github.com/repos/{DEFAULT_REPO}");
        let tag = |r: &Value| r["tag_name"].as_str().unwrap().to_string();
        let refs: Vec<Value> = releases
            .iter()
            .map(|r| json!({"ref": format!("refs/tags/{}", tag(r))}))
            .collect();
        let mut map: BTreeMap<String, Value> = releases
            .iter()
            .map(|r| (format!("{api}/releases/tags/{}", tag(r)), r.clone()))
            .collect();
        map.insert(format!("{api}/git/matching-refs/tags/v2-"), json!(refs));
        map
    }

    /// GitHub lists releases by their commit's date, so the first page can hold an older v2
    /// release and miss the newest one. That is how installs stayed on 2.0.20 with 2.0.23 out.
    #[test]
    fn run_update_finds_the_newest_v2_release_that_the_first_page_misses() {
        struct Offline<'a>(&'a MockTransport, &'a str);
        impl ReleaseTransport for Offline<'_> {
            fn get_json(&self, url: &str) -> Result<Value, String> {
                match url.ends_with(self.1) {
                    true => Err("connection reset".into()),
                    false => self.0.get_json(url),
                }
            }
            fn get_bytes(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
                self.0.get_bytes(url, max_bytes)
            }
        }

        let target = current_target().unwrap();
        let api = format!("https://api.github.com/repos/{DEFAULT_REPO}");
        let mut bytes_map = BTreeMap::new();
        let mut release = |tag: &str| {
            let asset = target.archive_name(tag);
            let sums = format!("https://example.invalid/{tag}/{CHECKSUMS_ASSET_NAME}");
            let text = format!("{}  {asset}\n", "0".repeat(64));
            bytes_map.insert(sums.clone(), text.into_bytes());
            json!({"tag_name": tag, "assets": [
                {"name": asset, "browser_download_url": "https://example.invalid/a"},
                {"name": CHECKSUMS_ASSET_NAME, "browser_download_url": sums}
            ]})
        };
        let (older, newer) = (release("v2-2.0.20"), release("v2-2.0.23"));
        let mut json_map = published(&[newer, older.clone()]);
        json_map.insert(
            format!("{api}/releases?per_page=50"),
            json!([{"tag_name": "v0.1.0-alpha.2437", "assets": []}, older]),
        );
        // 2.0.24 is tagged and its release isn't published yet.
        json_map
            .get_mut(&format!("{api}/git/matching-refs/tags/v2-"))
            .and_then(Value::as_array_mut)
            .unwrap()
            .push(json!({"ref": "refs/tags/v2-2.0.24"}));
        let transport = MockTransport {
            json_map,
            bytes_map,
        };
        let check = UpdateOptions {
            current_version: "v2-2.0.20".into(),
            repo: DEFAULT_REPO.into(),
            requested_version: None,
            check_only: true,
            install_dir: None,
            target,
        };
        let UpdateResult::Check(rep) = run_update(&check, &transport).unwrap() else {
            panic!("expected Check result");
        };
        assert_eq!(rep.latest_version, "v2-2.0.23");
        assert!(rep.update_available);

        let moved = run_pinned_update(&check, &transport, Some(("v2-2.0.20", ""))).unwrap_err();
        assert!(moved.contains("waiting release changed"), "{moved}");
        assert!(run_pinned_update(&check, &transport, Some(("v2-2.0.23", ""))).is_ok());

        // A release that can't be read now isn't one that isn't there.
        let err = run_update(&check, &Offline(&transport, "tags/v2-2.0.23")).unwrap_err();
        assert!(err.starts_with("connection reset; its tag"), "{err}");
    }

    #[test]
    fn a_limit_that_runs_out_between_requests_is_not_called_a_missing_release() {
        let transport = RunsOut(std::cell::Cell::new(0));
        let problem = latest_release(&transport, DEFAULT_REPO).unwrap_err();
        assert!(problem.starts_with(RATE_LIMITED), "{problem}");
        assert_eq!(transport.0.get(), 2, "it asks no more once refused");
    }

    #[test]
    fn priority_is_bound_to_the_downloaded_build_even_when_a_tag_is_reused() {
        let target = current_target().unwrap();
        let tag = "v2-2.0.99";
        let asset = target.archive_name(tag);
        let archive_url = "https://example.invalid/priority/archive";
        let sums_url = "https://example.invalid/priority/sums";
        let archive = build_mock_archive(target, tag, &[("ouro-v2", &release_bytes(tag))]);
        let transport = MockTransport {
            json_map: published(&[json!({"tag_name": tag, "assets": [
                {"name": asset, "browser_download_url": archive_url},
                {"name": CHECKSUMS_ASSET_NAME, "browser_download_url": sums_url}
            ]})]),
            bytes_map: BTreeMap::from([
                (archive_url.into(), archive.clone()),
                (
                    sums_url.into(),
                    format!("{}  {asset}\n", sha256_hex(&archive)).into_bytes(),
                ),
            ]),
        };
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join(target.main_binary_name());
        let before = release_bytes("v2-2.0.1");
        std::fs::write(&main, &before).unwrap();
        let opts = UpdateOptions {
            current_version: "v2-2.0.1".into(),
            repo: DEFAULT_REPO.into(),
            requested_version: None,
            check_only: false,
            install_dir: Some(dir.path().into()),
            target,
        };
        // The same tag now serves a valid-checksum build from another commit.
        let evaluated = "2".repeat(40);
        let error = run_pinned_update(&opts, &transport, Some((tag, &evaluated))).unwrap_err();
        assert!(
            error.contains("not the build whose priority was checked"),
            "{error}"
        );
        assert_eq!(std::fs::read(&main).unwrap(), before);
        assert!(!previous::folder(dir.path()).exists());

        let unchanged = "1".repeat(40);
        let installed = run_pinned_update(&opts, &transport, Some((tag, &unchanged))).unwrap();
        assert!(matches!(installed, UpdateResult::Installed(_)));
        assert_eq!(std::fs::read(&main).unwrap(), release_bytes(tag));
        eprintln!(
            "::notice title=Priority candidate proof::same-tag different-commit valid-checksum archive refused without changing the install; unchanged priority build installed"
        );
    }

    /// The job downloads a release when it sees it and installs it half a minute later.
    #[test]
    fn an_archive_downloaded_ahead_is_checked_and_not_downloaded_again() {
        struct Counts(MockTransport, std::cell::Cell<usize>);
        impl ReleaseTransport for Counts {
            fn get_json(&self, url: &str) -> Result<Value, String> {
                self.0.get_json(url)
            }
            fn get_bytes(&self, url: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
                self.1.set(
                    self.1.get() + usize::from(url.ends_with(".tar.gz") || url.ends_with(".zip")),
                );
                self.0.get_bytes(url, max_bytes)
            }
        }
        let target = current_target().unwrap();
        let tag = "v2-2.0.99";
        let asset = target.archive_name(tag);
        let at = |name: &str| {
            format!("https://github.com/{DEFAULT_REPO}/releases/download/{tag}/{name}")
        };
        let archive = build_mock_archive(target, tag, &[("ouro-v2", &release_bytes(tag))]);
        let sums = format!("{}  {asset}\n", sha256_hex(&archive));
        let github = Counts(
            MockTransport {
                json_map: published(&[json!({"tag_name": tag, "assets": [
                    {"name": asset, "browser_download_url": at(&asset)},
                    {"name": CHECKSUMS_ASSET_NAME, "browser_download_url": at(CHECKSUMS_ASSET_NAME)}
                ]})]),
                bytes_map: BTreeMap::from([
                    (at(&asset), archive),
                    (at(CHECKSUMS_ASSET_NAME), sums.into_bytes()),
                ]),
            },
            std::cell::Cell::default(),
        );
        for (damaged, downloads) in [(false, 1), (true, 2)] {
            github.1.set(0);
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(
                dir.path().join(target.main_binary_name()),
                release_bytes("v2-2.0.1"),
            )
            .unwrap();
            let opts = UpdateOptions {
                current_version: "v2-2.0.1".into(),
                repo: DEFAULT_REPO.into(),
                requested_version: None,
                check_only: false,
                install_dir: Some(dir.path().into()),
                target,
            };
            let mut ahead = fetch_archive(&github, tag, target).unwrap();
            if damaged {
                ahead.1.pop();
            }
            let transport = Fetched::new(&github, Some(ahead));
            let first = run_pinned_update(&opts, &transport, None);
            assert_eq!(first.is_err(), damaged);
            if damaged {
                // The next try downloads it again.
                run_pinned_update(&opts, &transport, None).unwrap();
            }
            assert_eq!(github.1.get(), downloads, "{damaged}");
            let installed = std::fs::read(dir.path().join(target.main_binary_name())).unwrap();
            assert_eq!(installed, release_bytes(tag));
        }
    }

    #[test]
    fn run_update_detects_short_v2_alpha_upgrade_and_up_to_date() {
        let target = current_target().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let tag = "v2-alpha.7";
        let asset_name = target.archive_name(tag);
        let archive_bytes = build_mock_archive(
            target,
            tag,
            &[
                ("ouro-v2", b"#!/bin/sh\necho alpha7\n"),
                ("sense-mail", b"fixture"),
            ],
        );
        let good_sha = sha256_hex(&archive_bytes);
        let sums = format!("{good_sha}  {asset_name}\n");

        let asset_url = format!("https://example.invalid/releases/{tag}/{asset_name}");
        let sums_url = format!("https://example.invalid/releases/{tag}/{CHECKSUMS_ASSET_NAME}");
        let releases = [
            json!({"tag_name": "v2-alpha.6", "prerelease": true, "assets": []}),
            json!({
                "tag_name": tag,
                "draft": false,
                "prerelease": true,
                "assets": [
                    {"name": asset_name, "browser_download_url": asset_url},
                    {"name": CHECKSUMS_ASSET_NAME, "browser_download_url": sums_url}
                ]
            }),
        ];

        let json_map = published(&releases);
        let mut bytes_map = BTreeMap::new();
        bytes_map.insert(sums_url, sums.as_bytes().to_vec());
        bytes_map.insert(asset_url, archive_bytes);
        let transport = MockTransport {
            json_map,
            bytes_map,
        };

        let check = run_update(
            &UpdateOptions {
                current_version: "v2-alpha.6".into(),
                repo: DEFAULT_REPO.into(),
                requested_version: None,
                check_only: true,
                install_dir: None,
                target,
            },
            &transport,
        )
        .unwrap();
        let UpdateResult::Check(rep) = check else {
            panic!("expected Check result");
        };
        assert_eq!(rep.latest_version, "v2-alpha.7");
        assert!(rep.update_available);

        // The CLI is already on the latest release, but the chosen directory has no binary.
        let empty = dir.path().join("fresh bin");
        let mut fresh = UpdateOptions {
            current_version: tag.into(),
            repo: DEFAULT_REPO.into(),
            requested_version: None,
            check_only: true,
            install_dir: Some(empty.clone()),
            target,
        };
        let UpdateResult::Check(check) = run_update(&fresh, &transport).unwrap() else {
            panic!("expected an install offer");
        };
        assert_eq!(check.current_version, "not_installed");
        assert!(check.update_available);
        assert!(!empty.exists(), "--check must not create the directory");
        std::fs::create_dir(&empty).unwrap();
        fresh.check_only = false;
        let UpdateResult::Installed(first) = run_update(&fresh, &transport).unwrap() else {
            panic!("an empty destination must receive the verified release");
        };
        assert_eq!(first.current_version, "not_installed");
        assert_eq!(
            std::fs::read(empty.join(target.main_binary_name())).unwrap(),
            b"#!/bin/sh\necho alpha7\n"
        );
        std::fs::remove_file(empty.join(target.main_binary_name())).unwrap();
        let sense = empty.join(format!("sense-mail{}", target.exe_suffix));
        std::fs::write(&sense, b"already installed").unwrap();
        assert!(
            run_update(&fresh, &transport)
                .unwrap_err()
                .contains("sense-mail")
        );
        assert_eq!(std::fs::read(&sense).unwrap(), b"already installed");
        assert!(!empty.join(target.main_binary_name()).exists());

        let path = dir.path().join(target.main_binary_name());
        std::fs::write(&path, release_bytes(tag)).unwrap();
        let same = run_update(
            &UpdateOptions {
                current_version: "v2-alpha.7".into(),
                repo: DEFAULT_REPO.into(),
                requested_version: None,
                check_only: false,
                install_dir: Some(dir.path().to_owned()),
                target,
            },
            &transport,
        )
        .unwrap();
        let UpdateResult::UpToDate(rep) = same else {
            panic!("expected UpToDate result");
        };
        assert_eq!(rep.latest_version, "v2-alpha.7");
        assert!(!rep.update_available);

        let mut local = UpdateOptions {
            current_version: "0.1.0".into(),
            repo: DEFAULT_REPO.into(),
            requested_version: None,
            check_only: false,
            install_dir: Some(dir.path().to_owned()),
            target,
        };
        let UpdateResult::UpToDate(kept) = run_update(&local, &transport).unwrap() else {
            panic!("the installed version wins even when the caller is a local build");
        };
        assert_eq!(kept.current_version, tag);
        let newer = release_bytes("v2-alpha.8");
        std::fs::write(&path, &newer).unwrap();
        local.current_version = "v2-alpha.6".into();
        let UpdateResult::UpToDate(found) = run_update(&local, &transport).unwrap() else {
            panic!("the older caller must not replace a newer shared release");
        };
        assert_eq!(found.current_version, "v2-alpha.8");
        assert_eq!(std::fs::read(&path).unwrap(), newer);
        std::fs::write(&path, b"unknown build").unwrap();
        assert!(
            run_update(&local, &transport)
                .unwrap_err()
                .contains("unverified")
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"unknown build");
        std::fs::write(&path, &newer).unwrap();
        local.requested_version = Some(kept.latest_version);
        assert!(matches!(
            run_update(&local, &transport).unwrap(),
            UpdateResult::Installed(_)
        ));
        assert_eq!(
            std::fs::read(dir.path().join(target.main_binary_name())).unwrap(),
            b"#!/bin/sh\necho alpha7\n"
        );
    }

    #[test]
    fn check_only_and_verified_atomic_install_and_tamper_rejection() {
        let target = current_target().unwrap();
        let tag = "v2-0.2.0-alpha.2";
        let asset_name = target.archive_name(tag);
        let archive_bytes = build_mock_archive(
            target,
            tag,
            &[
                ("ouro-v2", b"#!/bin/sh\necho new-ouro-v2\n"),
                ("sense-mail", b"#!/bin/sh\necho new-sense-mail\n"),
            ],
        );
        let good_sha = sha256_hex(&archive_bytes);
        let sums = format!("{good_sha}  {asset_name}\n");

        let asset_url = format!("https://example.invalid/releases/{tag}/{asset_name}");
        let sums_url = format!("https://example.invalid/releases/{tag}/{CHECKSUMS_ASSET_NAME}");
        let releases = [
            json!({"tag_name": "v2-0.1.0-alpha.1", "prerelease": true, "assets": []}),
            json!({
                "tag_name": tag,
                "draft": false,
                "prerelease": true,
                "assets": [
                    {"name": asset_name, "browser_download_url": asset_url},
                    {"name": CHECKSUMS_ASSET_NAME, "browser_download_url": sums_url}
                ]
            }),
        ];

        let json_map = published(&releases);
        let mut bytes_map = BTreeMap::new();
        bytes_map.insert(sums_url.clone(), sums.as_bytes().to_vec());
        bytes_map.insert(asset_url.clone(), archive_bytes.clone());
        let transport = MockTransport {
            json_map: json_map.clone(),
            bytes_map: bytes_map.clone(),
        };

        // 1. --check reports update metadata without mutating disk.
        let install_dir = tempfile::tempdir().unwrap();
        let main_bin_path = install_dir.path().join(target.main_binary_name());
        let old = release_bytes("v2-0.1.0-alpha.1");
        std::fs::write(&main_bin_path, &old).unwrap();

        let check = run_update(
            &UpdateOptions {
                current_version: "v2-0.1.0-alpha.1".into(),
                repo: DEFAULT_REPO.into(),
                requested_version: None,
                check_only: true,
                install_dir: Some(install_dir.path().to_path_buf()),
                target,
            },
            &transport,
        )
        .unwrap();
        let UpdateResult::Check(rep) = check else {
            panic!("expected Check result");
        };
        assert_eq!(rep.latest_version, tag);
        assert!(rep.update_available);
        assert_eq!(rep.sha256, good_sha);
        assert_eq!(std::fs::read(&main_bin_path).unwrap(), old);

        // 2. Tampered archive is rejected fail-closed BEFORE touching install_dir!
        let mut tampered = archive_bytes.clone();
        *tampered.last_mut().unwrap() ^= 0xFF;
        let mut bad_bytes_map = bytes_map;
        bad_bytes_map.insert(asset_url.clone(), tampered);
        let bad_transport = MockTransport {
            json_map,
            bytes_map: bad_bytes_map,
        };
        let err = run_update(
            &UpdateOptions {
                current_version: "v2-0.1.0-alpha.1".into(),
                repo: DEFAULT_REPO.into(),
                requested_version: None,
                check_only: false,
                install_dir: Some(install_dir.path().to_path_buf()),
                target,
            },
            &bad_transport,
        )
        .unwrap_err();
        assert!(err.contains("SHA-256 checksum mismatch"), "{err}");
        assert_eq!(std::fs::read(&main_bin_path).unwrap(), old);
        assert!(
            !install_dir
                .path()
                .join(format!("sense-mail{}", target.exe_suffix))
                .exists()
        );

        // A newer install that lands during the download stays.
        let newer = release_bytes("v2-99.0.0");
        let racing = Racing(&transport, main_bin_path.clone(), newer.clone());
        let raced = run_update(
            &UpdateOptions {
                current_version: "v2-0.1.0-alpha.1".into(),
                repo: DEFAULT_REPO.into(),
                requested_version: None,
                check_only: false,
                install_dir: Some(install_dir.path().to_path_buf()),
                target,
            },
            &racing,
        )
        .unwrap();
        let UpdateResult::UpToDate(rep) = raced else {
            panic!("expected UpToDate result");
        };
        assert_eq!(rep.current_version, "v2-99.0.0");
        assert_eq!(std::fs::read(&main_bin_path).unwrap(), newer);
        std::fs::write(&main_bin_path, &old).unwrap();

        // So does an older one that someone goes back to during the download.
        let kept = previous::folder(install_dir.path());
        std::fs::create_dir_all(&kept).unwrap();
        let hold = json!({"from": "v2-0.1.0-alpha.1", "until_ms": u64::MAX});
        std::fs::write(kept.join("hold.json"), hold.to_string()).unwrap();
        let earlier = release_bytes("v2-0.0.9");
        let why = run_update(
            &UpdateOptions {
                current_version: "v2-0.1.0-alpha.1".into(),
                repo: DEFAULT_REPO.into(),
                requested_version: None,
                check_only: false,
                install_dir: Some(install_dir.path().to_path_buf()),
                target,
            },
            &Racing(&transport, main_bin_path.clone(), earlier.clone()),
        )
        .unwrap_err();
        assert!(why.contains("went back to v2-0.0.9"), "{why}");
        assert_eq!(std::fs::read(&main_bin_path).unwrap(), earlier);
        std::fs::remove_dir_all(&kept).unwrap();
        std::fs::write(&main_bin_path, &old).unwrap();

        // 3. Verified archive swaps binaries atomically into install_dir.
        let installed = run_update(
            &UpdateOptions {
                current_version: "v2-0.1.0-alpha.1".into(),
                repo: DEFAULT_REPO.into(),
                requested_version: None,
                check_only: false,
                install_dir: Some(install_dir.path().to_path_buf()),
                target,
            },
            &transport,
        )
        .unwrap();
        let UpdateResult::Installed(ins) = installed else {
            panic!("expected Installed result");
        };
        assert_eq!(ins.latest_version, tag);
        assert_eq!(ins.sha256, good_sha);
        assert_eq!(
            std::fs::read(&main_bin_path).unwrap(),
            b"#!/bin/sh\necho new-ouro-v2\n"
        );
        assert_eq!(
            std::fs::read(
                install_dir
                    .path()
                    .join(format!("sense-mail{}", target.exe_suffix))
            )
            .unwrap(),
            b"#!/bin/sh\necho new-sense-mail\n"
        );
        assert!(ins.installed_binaries.contains(&target.main_binary_name()));
    }

    #[test]
    fn atomic_swap_rolls_back_first_binary_when_second_binary_fails() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join(".staging");
        std::fs::create_dir(&staging).unwrap();

        // Existing binary 1 that must be restored on failure.
        std::fs::write(dir.path().join("ouro-v2"), b"original-v1").unwrap();
        // Make destination for binary 2 a directory so swapping binary 2 fails!
        std::fs::create_dir(dir.path().join("sense-mail")).unwrap();

        let staged_1 = staging.join("ouro-v2");
        let staged_2 = staging.join("sense-mail");
        std::fs::write(&staged_1, b"new-v2").unwrap();
        std::fs::write(&staged_2, b"new-sense-mail").unwrap();

        let err = install_binaries_atomically(
            dir.path(),
            &[
                ("ouro-v2".into(), staged_1),
                ("sense-mail".into(), staged_2),
            ],
            true,
        )
        .unwrap_err();
        assert!(err.contains("destination is a directory"), "{err}");
        // Binary 1 was rolled back cleanly.
        assert_eq!(
            std::fs::read(dir.path().join("ouro-v2")).unwrap(),
            b"original-v1"
        );
        assert!(!dir.path().join("ouro-v2.bak").exists());
        assert!(previous::kept(dir.path()).is_none());
    }

    /// macOS finds a running job's permissions through this path (#4140).
    #[cfg(target_os = "macos")]
    #[test]
    fn a_running_job_keeps_the_installed_path_through_updates() {
        struct Job(std::process::Child);
        impl Drop for Job {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().canonicalize().unwrap().join("ouro-v2");
        std::fs::copy("/bin/sleep", &installed).unwrap();
        let old = std::fs::read(&installed).unwrap();
        let job = Job(std::process::Command::new(&installed)
            .arg("600")
            .spawn()
            .unwrap());
        let program = || {
            let out = std::process::Command::new("/usr/sbin/lsof")
                .args(["-a", "-p", &job.0.id().to_string(), "-d", "txt", "-Fn"])
                .output()
                .unwrap();
            let out = String::from_utf8(out.stdout).unwrap();
            let first = out.lines().find_map(|line| line.strip_prefix('n'));
            PathBuf::from(first.unwrap_or_else(|| panic!("no program file: {out}")))
        };
        assert_eq!(program(), installed);

        for (new, replaced) in [("first", old.as_slice()), ("second", &b"first"[..])] {
            let staged = dir.path().join("staged");
            std::fs::write(&staged, new).unwrap();
            install_binaries_atomically(dir.path(), &[("ouro-v2".into(), staged)], true).unwrap();
            assert_eq!(program(), installed, "after the {new} update");
            assert_eq!(std::fs::read(&installed).unwrap(), new.as_bytes());
            let kept = previous::folder(dir.path()).join("ouro-v2");
            assert_eq!(std::fs::read(kept).unwrap(), replaced);
        }
    }

    #[test]
    fn rejects_non_https_urls_and_archive_path_traversal_members() {
        assert!(validate_https_url("http://example.invalid/a.tar.gz").is_err());
        assert!(validate_https_url("file:///tmp/a.tar.gz").is_err());
        assert!(validate_https_url("https://github.com/ourostack/ouroboros").is_ok());

        assert!(validate_archive_member("../evil").is_err());
        assert!(validate_archive_member("foo/../../evil").is_err());
        assert!(validate_archive_member("/etc/passwd").is_err());
        assert!(validate_archive_member("C:\\Windows\\evil.exe").is_err());
        assert!(validate_archive_member("ouro-v2-v2-0.1.0-x86_64/ouro-v2").is_ok());
    }

    #[test]
    fn github_token_resolution_and_api_host_matching_are_strict() {
        // Prefers GITHUB_TOKEN over GH_TOKEN, trims whitespace, ignores empty values.
        let both = resolve_github_token_from(|k| match k {
            "GITHUB_TOKEN" => Some("  ghp_primary  ".into()),
            "GH_TOKEN" => Some("ghp_secondary".into()),
            _ => None,
        });
        assert_eq!(both.as_deref().map(String::as_str), Some("ghp_primary"));

        let fallback = resolve_github_token_from(|k| match k {
            "GITHUB_TOKEN" => Some("   ".into()),
            "GH_TOKEN" => Some("gho_fallback".into()),
            _ => None,
        });
        assert_eq!(
            fallback.as_deref().map(String::as_str),
            Some("gho_fallback")
        );

        let none = resolve_github_token_from(|_| None);
        assert!(none.is_none());

        // Host check permits ONLY https://api.github.com (no CDN, no http, no userinfo).
        assert!(is_github_api_host(
            "https://api.github.com/repos/ourostack/ouroboros/releases"
        ));
        assert!(is_github_api_host(
            "https://API.GITHUB.COM:443/repos/ourostack/ouroboros/releases"
        ));
        assert!(!is_github_api_host(
            "http://api.github.com/repos/ourostack/ouroboros/releases"
        ));
        assert!(!is_github_api_host(
            "https://objects.githubusercontent.com/release.tar.gz"
        ));
        assert!(!is_github_api_host(
            "https://github.com/ourostack/ouroboros/releases/download/v2-alpha.6/SHA256SUMS.txt"
        ));
        assert!(!is_github_api_host(
            "https://api.github.com@evil.example/releases"
        ));
        assert!(!is_github_api_host("https://api.github.com.evil.example/"));
        assert!(!is_github_api_host("https://api.github.com:8443/releases"));
    }

    #[cfg(unix)]
    #[test]
    fn gh_lookup_bounds_runtime_and_release_size() {
        let mut slow = Command::new("sleep");
        slow.arg("10");
        let started = Instant::now();
        assert!(HttpsReleaseTransport::gh_json(slow, Duration::from_millis(50)).is_err());
        assert!(started.elapsed() < Duration::from_secs(5));

        let mut large = Command::new("sh");
        large.args(["-c", &format!("printf '%{}s{{}}' ''", MAX_API_BYTES)]);
        assert!(HttpsReleaseTransport::gh_json(large, Duration::from_secs(5)).is_err());
    }

    #[test]
    fn a_missing_gh_is_a_missing_sign_in() {
        let gone = Command::new("ouro-test-no-such-program");
        let failure = HttpsReleaseTransport::gh_json(gone, Duration::from_secs(5)).unwrap_err();
        assert_eq!(failure.why, "`gh` isn't installed");
        assert!(failure.advice.contains("install `gh`"));
    }

    #[cfg(unix)]
    #[test]
    fn release_lookup_uses_signed_in_gh_before_anonymous_rate_limit() {
        use std::os::unix::fs::PermissionsExt;
        use tiny_http::{Response, Server};

        // Isolate PATH and credentials from the developer and the other tests.
        let Ok(mode) = std::env::var("OURO_TEST_GH") else {
            let dir = tempfile::tempdir().unwrap();
            let gh = dir.path().join("gh");
            std::fs::write(
                &gh,
                r#"#!/bin/sh
test "$GH_PROMPT_DISABLED" = 1 || exit 1
if [ "$OURO_TEST_GH" = signed-out ]; then
  echo 'synthetic diagnostic' >&2
  echo '{"tag_name":"v2-ignored"}'
  exit 4
fi
case "$OURO_TEST_GH" in
  slow) exec sleep 30 ;;
  spent)
    echo '{"message":"API rate limit exceeded","status":"403"}'
    echo >&2
    echo 'gh: API rate limit exceeded for user ID 1. (HTTP 403)' >&2
    echo 'a second line' >&2
    exit 1 ;;
  refused-sign-in) echo 'gh: Bad credentials ghp_abcdefghijklmnopqrstuvwxyz (HTTP 401)' >&2; exit 1 ;;
  no-sign-in) echo 'To get started with GitHub CLI, please run:  gh auth login' >&2; exit 4 ;;
esac
case "$*" in
  'api --hostname github.com /repos/ourostack/ouroboros/releases/tags/v2-alpha.29') echo '{"tag_name":"v2-alpha.29"}' ;;
  'api --hostname github.com /repos/ourostack/ouroboros/releases/tags/v2-alpha.30') echo '{"message":"Not Found","status":"404"}'; exit 1 ;;
  'api --hostname github.com /repos/ourostack/ouroboros/git/matching-refs/tags/v2-') echo '[{"ref":"refs/tags/v2-alpha.29"}]' ;;
  'api --hostname github.com /repos/ourostack/ouroboros/compare/1111111111111111111111111111111111111111...v2-alpha.29?per_page=100&page=2') echo '{"total_commits":101}' ;;
  *) echo '{"tag_name":"v2-unexpected"}' ;;
esac
"#,
            )
            .unwrap();
            std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
            for mode in [
                "signed-in",
                "signed-out",
                "both",
                "secondary",
                "slow",
                "spent",
                "refused-sign-in",
                "no-sign-in",
                "missing",
            ] {
                let mut child = Command::new(std::env::current_exe().unwrap());
                child
                    .args([
                        "--exact",
                        std::thread::current().name().unwrap(),
                        "--nocapture",
                    ])
                    .env_clear()
                    .env("PATH", dir.path())
                    // Without a home, a real `gh` writes its state to the source folder.
                    .env("HOME", dir.path())
                    .env("OURO_TEST_GH", mode)
                    .env("GH_HOST", "custom.invalid");
                match mode {
                    "both" => {
                        child.env("GITHUB_TOKEN", "first").env("GH_TOKEN", "second");
                    }
                    "secondary" => {
                        child.env("GITHUB_TOKEN", " ").env("GH_TOKEN", "second");
                    }
                    "missing" => std::fs::remove_file(&gh).unwrap(),
                    _ => {}
                }
                let output = child.output().unwrap();
                let err = String::from_utf8_lossy(&output.stderr);
                assert!(output.status.success(), "{mode}: {err}");
                assert!(!err.contains("synthetic diagnostic"));
            }
            return;
        };

        let server = Server::http("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", server.server_addr());
        let expected = match mode.as_str() {
            "both" => Some("Bearer first"),
            "secondary" => Some("Bearer second"),
            _ => None,
        };
        // What the error says of `gh`, and whether it says how to sign in.
        let both_fail = match mode.as_str() {
            "slow" => Some(("because `gh` didn't answer within 300ms", false)),
            "spent" => Some((
                "because `gh` failed (exit status: 1): gh: API rate limit exceeded for user ID 1. (HTTP 403)",
                false,
            )),
            "refused-sign-in" => Some((
                "because `gh` failed (exit status: 1): gh: Bad credentials [REDACTED:github] (HTTP 401)",
                true,
            )),
            "no-sign-in" => Some((
                "because `gh` failed (exit status: 4): To get started with GitHub CLI, please run:  gh auth login",
                true,
            )),
            _ => None,
        };
        let rate_limited = mode == "signed-in" || both_fail.is_some();
        std::thread::spawn(move || {
            for req in server.incoming_requests() {
                let auth = req
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Authorization"));
                if rate_limited || auth.map(|h| h.value.as_str()) != expected {
                    let limit = Response::from_string("API rate limit exceeded");
                    req.respond(limit.with_status_code(403)).unwrap();
                } else {
                    req.respond(Response::from_string(r#"{"tag_name":"v2-native"}"#))
                        .unwrap();
                }
            }
        });
        let mut transport = HttpsReleaseTransport::new("v2-alpha.28");
        transport.allow_http_in_tests = true;
        transport.api_origin_override = Some(origin.clone());
        let releases = format!("{origin}/repos/{DEFAULT_REPO}/releases");
        if !rate_limited {
            let json = transport
                .get_json(&format!("{releases}/tags/v2-alpha.29"))
                .unwrap();
            assert_eq!(json["tag_name"], "v2-native");
            return;
        }
        if let Some((gh, sign_in)) = both_fail {
            if mode == "slow" {
                transport.gh_wait = Duration::from_millis(300);
            }
            let err = transport
                .get_json(&format!("{releases}/tags/v2-alpha.29"))
                .unwrap_err();
            assert!(err.starts_with(RATE_LIMITED), "{err}");
            assert!(err.contains(gh), "{err}");
            assert_eq!(
                err.ends_with("; to sign in, run `gh auth login`"),
                sign_in,
                "{err}"
            );
            assert!(!err.contains("_TOKEN"), "{err}");
            // The priority check stops there: this server's refusal would show it asked anyway.
            let err = priority::SignedIn(&transport)
                .get_json(&format!("{releases}/tags/v2-alpha.29"))
                .unwrap_err();
            assert!(
                err.starts_with("GitHub priority metadata is unavailable"),
                "{err}"
            );
            return;
        }
        let custom = format!("{origin}/repos/example/fork/releases/tags/v2-alpha.29");
        assert!(
            transport
                .get_json(&custom)
                .unwrap_err()
                .contains("HTTP 403")
        );
        let json = transport
            .get_json(&format!("{releases}/tags/v2-alpha.29"))
            .unwrap();
        assert_eq!(json["tag_name"], "v2-alpha.29");
        // `gh`'s word that a release isn't there stands: asked again with no sign-in, GitHub
        // answers with its rate limit.
        let unpublished = transport.get_json(&format!("{releases}/tags/v2-alpha.30"));
        assert!(unpublished.unwrap_err().ends_with(NOT_THERE));
        let refs = transport
            .get_json(&format!(
                "{origin}/repos/{DEFAULT_REPO}/git/matching-refs/tags/v2-"
            ))
            .unwrap();
        assert_eq!(refs[0]["ref"], "refs/tags/v2-alpha.29");
        let base = "1".repeat(40);
        let compare = format!("{origin}/repos/{DEFAULT_REPO}/compare/{base}...v2-alpha.29");
        let page = transport.get_json(&format!("{compare}{PAGE}2")).unwrap();
        assert_eq!(page["total_commits"], 101);
        for odd in ["?per_page=100&page=2&x=1", "?page=2"] {
            assert!(transport.get_json(&format!("{compare}{odd}")).is_err());
        }
    }

    #[test]
    fn https_transport_attaches_token_only_to_api_host_never_leaks_on_redirect_and_hints_on_403() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        fn read_request_headers(stream: &mut std::net::TcpStream) -> Vec<String> {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut lines = Vec::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
                lines.push(line.trim_end().to_string());
            }
            lines
        }

        // Server 1 acts as the GitHub API origin; Server 2 acts as a non-API redirect/CDN origin.
        let api_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let api_addr = api_listener.local_addr().unwrap();
        let cdn_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let cdn_addr = cdn_listener.local_addr().unwrap();

        let api_headers_seen: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let cdn_headers_seen: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));

        let api_seen = Arc::clone(&api_headers_seen);
        let api_handle = std::thread::spawn(move || {
            // Request 1: API returns 302 redirect to CDN origin.
            let (mut s1, _) = api_listener.accept().unwrap();
            let h1 = read_request_headers(&mut s1);
            api_seen.lock().unwrap().push(h1);
            let loc = format!("http://{cdn_addr}/redirected.json");
            let r1 = format!(
                "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = s1.write_all(r1.as_bytes());
            let _ = s1.flush();

            // Request 2: API returns 403 rate limit when called without a token.
            let (mut s2, _) = api_listener.accept().unwrap();
            let h2 = read_request_headers(&mut s2);
            api_seen.lock().unwrap().push(h2);
            let body = r#"{"message":"API rate limit exceeded"}"#;
            let r2 = format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s2.write_all(r2.as_bytes());
            let _ = s2.flush();
        });

        let cdn_seen = Arc::clone(&cdn_headers_seen);
        let cdn_handle = std::thread::spawn(move || {
            // Request 1: Redirect target for get_json.
            let (mut s1, _) = cdn_listener.accept().unwrap();
            let h1 = read_request_headers(&mut s1);
            cdn_seen.lock().unwrap().push(h1);
            let body = r#"{"ok":true}"#;
            let r1 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s1.write_all(r1.as_bytes());
            let _ = s1.flush();

            // Request 2: Asset download via get_bytes (must never carry Authorization).
            let (mut s2, _) = cdn_listener.accept().unwrap();
            let h2 = read_request_headers(&mut s2);
            cdn_seen.lock().unwrap().push(h2);
            let body2 = b"asset-bytes";
            let r2 = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body2.len()
            );
            let _ = s2.write_all(r2.as_bytes());
            let _ = s2.write_all(body2);
            let _ = s2.flush();
        });

        // 1. With token: API origin receives Bearer token; redirect origin
        //    and `get_bytes` downloads MUST NOT receive Authorization.
        let mut authed =
            HttpsReleaseTransport::new("0.1.0").with_github_token(Some("ghp_secret_123".into()));
        authed.allow_http_in_tests = true;
        authed.api_origin_override = Some(format!("http://{api_addr}"));

        let val = authed
            .get_json(&format!(
                "http://{api_addr}/repos/ourostack/ouroboros/releases"
            ))
            .unwrap();
        assert_eq!(val["ok"], true);

        let bytes = authed
            .get_bytes(&format!("http://{cdn_addr}/archive.tar.gz"), 1024)
            .unwrap();
        assert_eq!(bytes, b"asset-bytes");

        // 2. Without token: HTTP 403 says it is the limit on requests that aren't signed in.
        let mut unauthed = HttpsReleaseTransport::new("0.1.0").with_github_token(None);
        unauthed.allow_http_in_tests = true;
        unauthed.api_origin_override = Some(format!("http://{api_addr}"));

        let err = unauthed
            .get_json(&format!(
                "http://{api_addr}/repos/ourostack/ouroboros/releases"
            ))
            .unwrap_err();
        assert!(err.contains("HTTP 403"), "{err}");
        assert!(err.starts_with(RATE_LIMITED), "{err}");
        assert!(err.contains(ANONYMOUS), "{err}");

        api_handle.join().unwrap();
        cdn_handle.join().unwrap();

        let api_reqs = api_headers_seen.lock().unwrap();
        assert_eq!(api_reqs.len(), 2);
        assert!(
            api_reqs[0]
                .iter()
                .any(|h| h.eq_ignore_ascii_case("authorization: bearer ghp_secret_123")),
            "expected Bearer token on API host, got: {:?}",
            api_reqs[0]
        );
        assert!(
            !api_reqs[1]
                .iter()
                .any(|h| h.to_ascii_lowercase().starts_with("authorization:")),
            "unauthenticated request must not send Authorization: {:?}",
            api_reqs[1]
        );

        let cdn_reqs = cdn_headers_seen.lock().unwrap();
        assert_eq!(cdn_reqs.len(), 2);
        for (idx, req_hdrs) in cdn_reqs.iter().enumerate() {
            assert!(
                !req_hdrs
                    .iter()
                    .any(|h| h.to_ascii_lowercase().starts_with("authorization:")),
                "CDN/redirect request {idx} leaked Authorization header: {req_hdrs:?}"
            );
        }
    }
}
