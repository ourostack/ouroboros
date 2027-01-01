//! The way to the remote and back. A busy machine can take longer than a minute to get there
//! (#6357), so nothing else waits for that: the lock on the notes' repository is held only to get a
//! note ready and to take in what came. Two reads, or two notes, can so be on the way at once.
//!
//! There, any git at all can take as long to start (#6436). So a note starts only the one that sends
//! it, and a beat's read has all but one of its own run before it takes the lock.
//!
//! - Each read brings the refs to a place of its own, `refs/ouro/coming/<read>/`. Under the lock they
//!   then move to where the notes are read from, unless a later read has put its own there.
//! - Each note goes out only in place of an older one. What is there shows once git has reached the
//!   remote, and git then asks [`ONLY_OVER_OLDER`]; the remote takes the note only if that is still
//!   there. So notes that are slow to get to the remote, as the ones seen were, don't turn each other
//!   away, and one that gets there after a newer one is refused, whoever still sends it. Of those
//!   that are slow only once they are there, one at a time gets through.

use super::channels::CHANNELS;
use super::*;
use std::sync::atomic::AtomicU64;

/// Where a read puts what it brings, until it is taken in.
const COMING: &str = "refs/ouro/coming/";

/// Numbers the reads of this process, those of a [`Copies`] made beside another one included.
static READS: AtomicU64 = AtomicU64::new(0);

/// The `pre-push` of a note: git runs it once it knows what the remote has, and before it sends
/// anything.
const ONLY_OVER_OLDER: &str = r#"#!/bin/sh
# Written by ouro. A note goes out only in place of an older one of the same machine.
while read -r _ _ at there; do
  test "$at" = "$OURO_NOTE_AT" || continue
  case "$there" in *[!0]*) ;; *) continue ;; esac
  case " $OURO_OLDER_NOTES " in
    *" $there "*) ;;
    *) echo "ouro: the remote has $there" >&2; exit 1 ;;
  esac
done
"#;
/// What it says before the id of a note it doesn't know as an older one.
const THERE_IS: &str = "ouro: the remote has ";

/// How old has to be what the tidy-up drops while something is on the way, so that it isn't part of
/// that.
// 10 minutes: Claude 01-01, #6357; derived: three times what the slowest may take ([`REMOTE_LIMIT`]).
const OLD_ENOUGH: &str = "--prune=10.minutes.ago";

/// A read on its way.
pub(super) struct Reading<'a> {
    number: u64,
    /// When it began: what it brings is from then or later.
    pub(super) from: u64,
    /// The claims the others had been told of by then.
    pub(super) told: Vec<(String, u64)>,
    /// The last note of this copy that had gone out by then, and when that was written.
    note_out: u64,
    pub(super) noted: u64,
    /// It took longer than one that isn't held up by anything.
    pub(super) slow: std::cell::Cell<bool>,
    _under_way: UnderWay<'a>,
}

/// What was said in the chats of other copies, by the id that their notes give it. `None` for what
/// couldn't be read.
pub(super) type Words = HashMap<String, Option<Arc<conversation::Snapshot>>>;

/// What a read brought, and what was here besides.
pub(super) struct Came {
    /// Every ref in the notes' repository, and what it points at.
    refs: BTreeMap<String, String>,
    /// The notes that came, or `None` if git couldn't list them.
    pub(super) notes: Option<(Vec<Note>, Unread)>,
    pub(super) words: Words,
    /// The records of who has which channel.
    owners: channels::Owners,
}

/// How long what goes to the remote may take.
#[derive(Clone, Copy)]
pub(super) struct Time {
    /// One trip there.
    each: Duration,
    /// When all of them have to be over.
    until: Instant,
}

impl Time {
    pub(super) fn new(each: Duration, all: Duration) -> Self {
        Self {
            each,
            until: Instant::now() + all,
        }
    }

    fn left(self) -> Duration {
        let left = self.until.saturating_duration_since(Instant::now());
        left.min(self.each)
    }
}

/// What was said in the chats here, as it is kept in the notes' repository.
pub(super) struct Kept {
    /// What the note calls it.
    pub(super) id: String,
    /// The commit that has it, if it goes to the remote with the note.
    pub(super) commit: Option<String>,
}

impl Reading<'_> {
    pub(super) fn number(&self) -> u64 {
        self.number
    }

    /// Under which refs it puts what it brings.
    fn place(&self) -> String {
        format!("{COMING}{}-{}/", std::process::id(), self.number)
    }
}

/// A note that is ready to go out, and what of it holds for this copy once it has.
pub(super) struct Outgoing<'a> {
    pub(super) number: u64,
    pub(super) now: u64,
    pub(super) commit: String,
    /// This copy's last one.
    pub(super) stopped: bool,
    /// The commit with what was said in the chats.
    pub(super) words: Option<String>,
    pub(super) claims: Vec<(String, u64)>,
    pub(super) senses: Vec<String>,
    pub(super) teams: Option<teams_endpoint::Word>,
    pub(super) worked: HashSet<String>,
    pub(super) _under_way: UnderWay<'a>,
}

/// Counts something on the way to or from the remote, whose objects no ref may hold yet.
pub(super) struct UnderWay<'a>(&'a AtomicUsize);

impl Drop for UnderWay<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Copies {
    /// The caller holds the repository, so no tidy-up runs as this begins.
    pub(super) fn under_way(&self) -> UnderWay<'_> {
        self.under_way.fetch_add(1, Ordering::SeqCst);
        UnderWay(&self.under_way)
    }

    /// Git in the notes' repository that goes to the remote, for as long as `time` lets it. Ended, it
    /// takes with it all it started to get there.
    fn git_to_remote(
        &self,
        args: &[&str],
        env: &[(&str, &str)],
        time: Time,
        stop: &AtomicBool,
        meanwhile: &dyn Fn(Duration),
    ) -> Result<String, String> {
        let left = time.left();
        if stop.load(Ordering::SeqCst) {
            return Err("git: stopped".into());
        }
        if left.is_zero() {
            return Err("git: no time left to reach the remote".into());
        }
        let mut c = self.place.git_in_bundles_terms(&self.place.repo());
        c.envs(env.iter().copied());
        // `send` looks for a word that git would otherwise translate.
        c.env("LC_ALL", "C");
        c.args(args);
        run_with_all_it_starts(c, None, left, stop, meanwhile)
    }

    /// Begins a read. The caller holds the repository.
    pub(super) fn begin_read(&self) -> Reading<'_> {
        let state = lock(&self.state);
        Reading {
            number: READS.fetch_add(1, Ordering::SeqCst) + 1,
            from: self.clock.now_ms(),
            told: state.claims_at(Stage::Told),
            note_out: state.note_out,
            noted: state.noted_ms,
            slow: std::cell::Cell::new(false),
            _under_way: self.under_way(),
        }
    }

    /// Brings the notes on the remote here, to where only `read` looks for them. Those handed over
    /// are here already.
    pub(super) fn fetch_notes(
        &self,
        read: &Reading,
        time: Time,
        stop: &AtomicBool,
        meanwhile: &dyn Fn(Duration),
    ) -> Result<(), String> {
        if self.handed.is_some() {
            return Ok(());
        }
        let place = read.place();
        let refs = format!("+{REFS}*:{place}copies/*");
        let words = format!("+{WORDS}*:{place}words/*");
        let channels = format!("+{CHANNELS}*:{place}channels/*");
        let args = [
            "fetch",
            "-q",
            // A read of an earlier process with the same id may have left something there.
            "--prune",
            "--no-tags",
            // Else a bundle that is a partial clone has git keep every note for good.
            "--no-filter",
            &self.place.remote,
            &refs,
            &words,
            &channels,
        ];
        self.git_to_remote(&args, &[], time, stop, meanwhile)
            .map(|_| ())
    }

    /// Lists what `read` brought. It needs no lock on the repository: nobody else changes that, and
    /// what of the rest changes meanwhile is put right by the next read. `None` for notes that are
    /// handed over.
    pub(super) fn look_over(&self, read: &Reading) -> Result<Option<Came>, String> {
        if self.handed.is_some() {
            return Ok(None);
        }
        let format = "--format=%(refname) %(objectname) %(committerdate:unix) %(contents:subject)";
        let said = self.git(&["for-each-ref", format, "refs/ouro/"], None)?;
        let (mut refs, mut notes) = (BTreeMap::new(), String::new());
        let mut owners = channels::Owners::new();
        let place = format!("{}copies/", read.place());
        let records = format!("{}channels/", read.place());
        for line in said.lines() {
            let mut parts = line.splitn(3, ' ');
            let (Some(at), Some(id)) = (parts.next(), parts.next()) else {
                continue;
            };
            refs.insert(at.to_string(), id.to_string());
            if let Some(machine) = at.strip_prefix(&place) {
                notes += &format!("{REFS}{machine} {}\n", parts.next().unwrap_or_default());
            } else if let Some(sense) = at.strip_prefix(&records) {
                let words = parts.next().and_then(|rest| rest.split_once(' '));
                let owner = words.and_then(|(_, words)| channels::Owner::read(words));
                owners.extend(owner.map(|(owner, _)| (sense.to_string(), owner)));
            }
        }
        let notes = unseal_notes(&self.place, &notes).ok();
        let words = notes.as_ref().map(|(notes, _)| self.words_of(notes));
        Ok(Some(Came {
            refs,
            notes,
            words: words.unwrap_or_default(),
            owners,
        }))
    }

    /// Whether a later read than `read` was taken in, which told more of the remote.
    pub(super) fn overtaken(&self, read: &Reading) -> bool {
        self.handed.is_none() && lock(&self.state).heard_read > read.number
    }

    /// Whether all that reads ever brought here was taken in since this copy started.
    pub(super) fn has_all_that_came(&self) -> bool {
        let state = lock(&self.state);
        self.handed.is_none() && state.heard_read != 0 && state.heard_read == state.kept_read
    }

    /// Puts what `read` brought where the notes are read from, and takes away what the remote no
    /// longer has. Nothing of it is needed when a later read has done so; whether this was the latest.
    /// The caller holds the repository.
    pub(super) fn keep_what_came(&self, read: &Reading, listed: &Came) -> Result<bool, String> {
        let (refs, place) = (&listed.refs, read.place());
        let came: BTreeMap<String, &String> = refs
            .iter()
            .filter_map(|(at, id)| Some((format!("refs/ouro/{}", at.strip_prefix(&place)?), id)))
            .collect();
        let (own, own_words) = (format!("{REFS}{}", self.place.machine), self.words_ref());
        let (latest, note_out, out) = {
            let state = lock(&self.state);
            let latest = read.number > state.kept_read;
            (latest, state.note_out, state.on_remote.clone())
        };
        // A note that went out since is newer than the one this read may have found.
        let own_is_known = note_out != read.note_out;
        let mut change = String::new();
        if latest {
            let stays = |at: &str| own_is_known && (at == own || at == own_words);
            // Also those that looked the same: an earlier read may have changed them since.
            for (at, id) in came.iter().filter(|(at, _)| !stays(at)) {
                change += &format!("update {at} {id}\n");
            }
            let kept = refs.keys().filter(|at| {
                [REFS, WORDS, CHANNELS]
                    .iter()
                    .any(|kind| at.starts_with(kind))
                    && !came.contains_key(*at)
                    && !stays(at)
            });
            for at in kept {
                change += &format!("delete {at}\n");
            }
            if own_is_known {
                change += &format!("update {own} {out}\n");
            }
        }
        // Also those of a read that failed. One that isn't over has nothing there to lose: this one
        // is later.
        let over = refs.keys().filter(|at| {
            let of = at.strip_prefix(COMING).and_then(|at| at.split_once('/'));
            let of = of.and_then(|(read, _)| read.split_once('-'));
            of.is_some_and(|(process, number)| {
                process == std::process::id().to_string()
                    && number.parse().is_ok_and(|number: u64| {
                        number == read.number || latest && number < read.number
                    })
            })
        });
        for at in over {
            change += &format!("delete {at}\n");
        }
        if !change.is_empty() {
            self.git(&["update-ref", "--stdin"], Some(&change))?;
        }
        if latest {
            self.learn_owners(read.from, listed.owners.clone());
        }
        let mut state = lock(&self.state);
        if latest {
            state.kept_read = read.number;
            if state.note_out == read.note_out {
                state.on_remote = came.get(&own).map(|id| (*id).clone()).unwrap_or_default();
            }
        }
        Ok(latest)
    }

    /// Brings what the remote has here, for a note that can't go out without knowing it.
    pub(super) fn look_at_remote(&self, time: Time, stopped: bool) -> Result<(), String> {
        let read = {
            let _git = self.git_for_note(stopped);
            self.begin_read()
        };
        self.fetch_notes(&read, time, &self.stop, &|_| {})?;
        let Some(came) = self.look_over(&read)? else {
            return Ok(());
        };
        let _git = self.git_for_note(stopped);
        self.keep_what_came(&read, &came).map(|_| ())
    }

    /// The last note of a daemon that stops waits for nobody.
    pub(super) fn git_for_note(&self, stopped: bool) -> MutexGuard<'_, ()> {
        if stopped {
            lock(&self.git)
        } else {
            self.git_after_chats()
        }
    }

    /// Puts `note` on the remote, unless a newer one is there. Whether it told the others something
    /// that now waits for a read.
    pub(super) fn send(&self, note: Outgoing, time: Time) -> Result<bool, String> {
        let (mut looked, mut overtaken) = (false, false);
        while self.handed.is_none() {
            let (newer, older) = {
                let state = lock(&self.state);
                let commits = |(_, commit): (&u64, &String)| commit.clone();
                let newer: Vec<_> = (state.written.range(note.number + 1..))
                    .map(commits)
                    .collect();
                let mut older: Vec<_> = (state.written.range(..note.number)).map(commits).collect();
                older.push(state.on_remote.clone());
                if state.note_out > note.number || newer.contains(&state.on_remote) {
                    // A newer one is out, and says all that this one does.
                    return Ok(false);
                }
                (newer, older)
            };
            let Err(why) = self.put_there(&note, &older.join(" "), time) else {
                break;
            };
            let there = why.split_once(THERE_IS).map(|(_, there)| there);
            let Some(there) = there.and_then(|there| there.split_whitespace().next()) else {
                // Another one got there after git saw what the remote has, and before this one.
                if why.contains("rejected]") && !std::mem::replace(&mut overtaken, true) {
                    continue;
                }
                return Err(why);
            };
            if newer.iter().any(|commit| commit == there) {
                return Ok(false);
            }
            // One from before this daemon started.
            if std::mem::replace(&mut looked, true) {
                return Err(why);
            }
            self.look_at_remote(time, note.stopped)?;
            let of_this_daemon = {
                let state = lock(&self.state);
                (state.written.values()).any(|commit| *commit == state.on_remote)
            };
            let newer = self.heard().is_some_and(|(notes, _)| {
                let mut own = notes.iter().filter(|n| n.machine == self.place.machine);
                own.any(|n| n.at_ms > note.now)
            });
            if newer && !of_this_daemon {
                // Not for good, if this machine's clock was ahead then: the next note knows of it.
                return Err("the remote has a newer note of this machine".into());
            }
        }
        Ok(self.went_out(note))
    }

    /// Pushes `note` in place of whichever of the `older` ones the remote has, or of none.
    fn put_there(&self, note: &Outgoing, older: &str, time: Time) -> Result<(), String> {
        let at = format!("{REFS}{}", self.place.machine);
        let hooks = self
            .hook_for_notes()
            .map_err(|e| format!("the note's hook: {e}"))?;
        let hooks = format!("core.hooksPath={}", hooks.display());
        let to = format!("+{}:{at}", note.commit);
        let words = note.words.as_ref();
        let words = words.map(|words| format!("+{words}:{}", self.words_ref()));
        let mut push = vec!["-c", &hooks, "push", "-q", &self.place.remote, &to];
        push.extend(words.as_deref());
        let env = [("OURO_NOTE_AT", at.as_str()), ("OURO_OLDER_NOTES", older)];
        self.git_to_remote(&push, &env, time, &self.stop, &|_| {})
            .map(|_| ())
    }

    /// The folder with [`ONLY_OVER_OLDER`]. Git passes over a hook that it may not run, so a copy
    /// of the bundle that lost that gets it back.
    fn hook_for_notes(&self) -> std::io::Result<PathBuf> {
        let _one_writes = lock(&self.state);
        let dir = self.place.repo().join("ouro-hooks");
        let hook = dir.join("pre-push");
        #[cfg(unix)]
        let runs = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(&hook).is_ok_and(|hook| hook.permissions().mode() & 0o100 != 0)
        };
        #[cfg(not(unix))]
        let runs = true;
        if runs && std::fs::read_to_string(&hook).is_ok_and(|has| has == ONLY_OVER_OLDER) {
            return Ok(dir);
        }
        std::fs::create_dir_all(&dir)?;
        let new = dir.join(format!("new-{}", std::process::id()));
        std::fs::write(&new, ONLY_OVER_OLDER)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))?;
        }
        std::fs::rename(&new, &hook)?;
        Ok(dir)
    }

    /// Takes in that `note` is on the remote.
    fn went_out(&self, note: Outgoing) -> bool {
        let mut state = lock(&self.state);
        if state.note_out > note.number {
            return false;
        }
        state.note_out = note.number;
        state.on_remote = note.commit;
        state.noted_ms = note.now;
        let told = self.clock.now_ms();
        state.out_ms = told;
        state.back.noted(&note.senses, told);
        let mut waits = !note.claims.is_empty();
        state.move_claims(note.claims, Stage::Told);
        state.told_teams = note.teams;
        state.told_worked = note.worked;
        state.told_ms.retain(|sense, _| note.senses.contains(sense));
        for sense in note.senses {
            state.told_ms.entry(sense).or_insert_with(|| {
                waits = true;
                told
            });
        }
        waits
    }

    /// Drops the notes that newer ones replaced, once that is due. Nothing is dropped unless the refs
    /// hold what is needed.
    pub(super) fn tidy_when_due(&self) {
        if self.handed.is_some() || !lock(&self.state).tidy_due {
            return;
        }
        // Nothing changes what an ended daemon left, so it is listed before anyone has to wait.
        let mut change = self.reads_of_others();
        let _git = self.git_after_chats();
        if self.stop.load(Ordering::SeqCst) || !std::mem::take(&mut lock(&self.state).tidy_due) {
            return;
        }
        // The last note may not have been read back yet, and the next read needs it. No ref here may
        // have what it says of the chats.
        let (out, words) = {
            let state = lock(&self.state);
            (state.on_remote.clone(), state.words_commit.clone())
        };
        let own = format!("{REFS}{}", self.place.machine);
        for (at, id) in [(own, out), (self.words_ref(), words)] {
            if !id.is_empty() {
                change += &format!("update {at} {id}\n");
            }
        }
        if !change.is_empty() && self.git(&["update-ref", "--stdin"], Some(&change)).is_err() {
            lock(&self.state).tidied_partly = true;
            return;
        }
        // Git never drops what a pack with this mark holds. Reads made while the bundle is a
        // partial clone used to leave the mark.
        let packs = std::fs::read_dir(self.place.repo().join("objects/pack"));
        for file in packs.into_iter().flatten().flatten() {
            if file.path().extension().is_some_and(|e| e == "promisor") {
                let _ = std::fs::remove_file(file.path());
            }
        }
        // No ref holds yet what is on the way, and git would take it for something replaced.
        let partly = self.under_way.load(Ordering::SeqCst) > 0;
        lock(&self.state).tidied_partly = partly;
        let prune = if partly { OLD_ENOUGH } else { "--prune=now" };
        let _ = self.git(&["gc", "-q", prune], None);
    }

    /// Takes away what a daemon that ended amid a read left there, as lines for `update-ref`.
    fn reads_of_others(&self) -> String {
        let refs = self.git(&["for-each-ref", "--format=%(refname)", COMING], None);
        let own = format!("{COMING}{}-", std::process::id());
        let refs = refs.unwrap_or_default();
        let others = refs.lines().filter(|at| !at.starts_with(&own));
        others.map(|at| format!("delete {at}\n")).collect()
    }
}
