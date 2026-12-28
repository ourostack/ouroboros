//! Streaming text reads shared by `read_file` and `grep`: a binary sniff, a line reader that
//! survives invalid UTF-8 and very long lines, and line clipping for display. Nothing here loads
//! a whole file, so a multi-megabyte log (such as a shell call's `full_output`) can be paged or
//! searched in bounded memory.

use crate::plain::{self, How};
use ouro_arc::not_live_db;
use ouro_core::Trust;
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Read};
use std::path::Path;

/// Leading bytes checked for a NUL, the same binary test git and ripgrep use.
const SNIFF_BYTES: usize = 8 * 1024;
/// The most of one line kept in memory; the rest of a longer line is skipped, not stored.
pub(crate) const MAX_LINE_BYTES: usize = 1 << 20;
/// Characters of one line shown before it is cut.
pub(crate) const MAX_LINE_CHARS: usize = 2_000;

pub(crate) fn open(path: &Path, trust: Trust) -> std::io::Result<BufReader<File>> {
    let file = plain::open(not_live_db(path)?, trust, How::Read)?;
    Ok(BufReader::with_capacity(64 * 1024, file))
}

/// True when the file's first bytes hold a NUL, which text files never do.
pub(crate) fn looks_binary(reader: &mut impl BufRead) -> std::io::Result<bool> {
    loop {
        match reader.fill_buf() {
            Ok(buf) => return Ok(buf[..buf.len().min(SNIFF_BYTES)].contains(&0)),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// Lines in the file as [`str::lines`] counts them: every `\n` ends one, and a last line
/// without one still counts.
pub(crate) fn count_lines(path: &Path, trust: Trust) -> std::io::Result<usize> {
    let mut file = plain::open(path, trust, How::Read)?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut lines = 0usize;
    let mut last = None;
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        lines += buf[..n].iter().filter(|&&b| b == b'\n').count();
        last = buf.get(n - 1).copied();
    }
    if last.is_some_and(|b| b != b'\n') {
        lines += 1;
    }
    Ok(lines)
}

/// One line without its `\n` or `\r\n` ending.
pub(crate) struct Line {
    pub number: usize,
    pub text: String,
    /// The line ran past [`MAX_LINE_BYTES`] and only its start is in `text`.
    pub cut: bool,
}

/// Reads lines one at a time with the same boundaries as [`count_lines`].
pub(crate) struct Lines<R> {
    reader: R,
    number: usize,
    /// Some line held bytes that are not UTF-8 and were shown as U+FFFD.
    pub lossy: bool,
}

impl<R: BufRead> Lines<R> {
    pub(crate) fn new(reader: R) -> Self {
        Self {
            reader,
            number: 0,
            lossy: false,
        }
    }

    /// Reads the next line's bytes into `out` (at most `cap` of them). Returns whether there
    /// was a line and whether it was cut.
    fn read_raw(&mut self, out: &mut Vec<u8>, cap: usize) -> std::io::Result<Option<bool>> {
        let mut consumed = 0usize;
        let mut cut = false;
        let mut ended = false;
        while !ended {
            let (used, found) = {
                let available = match self.reader.fill_buf() {
                    Ok(buf) => buf,
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                };
                if available.is_empty() {
                    break;
                }
                let (body, found) = match available.iter().position(|&b| b == b'\n') {
                    Some(i) => (&available[..i], true),
                    None => (available, false),
                };
                let room = cap.saturating_sub(out.len());
                if body.len() > room {
                    cut = true;
                }
                out.extend_from_slice(&body[..body.len().min(room)]);
                (body.len() + usize::from(found), found)
            };
            self.reader.consume(used);
            consumed += used;
            ended = found;
        }
        if consumed == 0 {
            return Ok(None);
        }
        if ended && !cut && out.last() == Some(&b'\r') {
            out.pop();
        }
        self.number += 1;
        Ok(Some(cut))
    }

    pub(crate) fn next_line(&mut self) -> std::io::Result<Option<Line>> {
        let mut raw = Vec::new();
        let Some(cut) = self.read_raw(&mut raw, MAX_LINE_BYTES)? else {
            return Ok(None);
        };
        let text = match String::from_utf8(raw) {
            Ok(text) => text,
            Err(e) => {
                self.lossy = true;
                String::from_utf8_lossy(e.as_bytes()).into_owned()
            }
        };
        Ok(Some(Line {
            number: self.number,
            text,
            cut,
        }))
    }

    /// Passes over `count` lines without decoding them.
    pub(crate) fn skip(&mut self, count: usize) -> std::io::Result<()> {
        let mut scratch = Vec::new();
        for _ in 0..count {
            scratch.clear();
            if self.read_raw(&mut scratch, 0)?.is_none() {
                break;
            }
        }
        Ok(())
    }
}

/// `line` cut to [`MAX_LINE_CHARS`] characters with a note of how much was left out. `cut`
/// says the reader already dropped the end of a line too long to keep.
pub(crate) fn clip(line: &str, cut: bool) -> (String, bool) {
    match line.char_indices().nth(MAX_LINE_CHARS) {
        Some((end, _)) => {
            let rest = line[end..].chars().count();
            let plus = if cut { "+" } else { "" };
            (
                format!("{} […{rest}{plus} more characters]", &line[..end]),
                true,
            )
        }
        None if cut => (format!("{line} […more characters]"), true),
        None => (line.to_string(), false),
    }
}

/// Like [`clip`], but keeps the part of a long line around byte `focus` (a match) in view.
pub(crate) fn clip_around(line: &str, focus: usize, cut: bool) -> (String, bool) {
    if line.chars().count() <= MAX_LINE_CHARS {
        return clip(line, cut);
    }
    let focus = (0..=focus.min(line.len()))
        .rev()
        .find(|&i| line.is_char_boundary(i))
        .unwrap_or(0);
    let before_focus = line[..focus].chars().count();
    let skip = before_focus.saturating_sub(MAX_LINE_CHARS / 10);
    let start = line.char_indices().nth(skip).map_or(line.len(), |(i, _)| i);
    let end = line[start..]
        .char_indices()
        .nth(MAX_LINE_CHARS)
        .map_or(line.len(), |(i, _)| start + i);
    let mut out = String::new();
    if skip > 0 {
        out.push_str(&format!("[…{skip} characters] "));
    }
    out.push_str(&line[start..end]);
    let rest = line[end..].chars().count();
    if rest > 0 || cut {
        let plus = if cut { "+" } else { "" };
        out.push_str(&format!(" […{rest}{plus} more characters]"));
    }
    (out, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn all(input: &[u8]) -> Vec<(usize, String, bool)> {
        let mut lines = Lines::new(Cursor::new(input.to_vec()));
        let mut out = Vec::new();
        while let Some(l) = lines.next_line().unwrap() {
            out.push((l.number, l.text, l.cut));
        }
        out
    }

    #[test]
    fn lines_match_str_lines_boundaries() {
        for input in [
            "",
            "a",
            "a\n",
            "a\nb",
            "a\r\nb\r\n",
            "\n\n",
            "x\ry\n",
            "end\r",
        ] {
            let ours: Vec<String> = all(input.as_bytes()).into_iter().map(|l| l.1).collect();
            let std: Vec<String> = input.lines().map(str::to_string).collect();
            assert_eq!(ours, std, "{input:?}");
        }
    }

    #[test]
    fn count_lines_agrees_with_the_reader() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap();
        for input in ["", "a", "a\n", "a\nb", "a\r\nb\r\n", "\n\n"] {
            let path = real.join("f.txt");
            std::fs::write(&path, input).unwrap();
            assert_eq!(
                count_lines(&path, Trust::Own).unwrap(),
                input.lines().count(),
                "{input:?}"
            );
        }
    }

    #[test]
    fn invalid_utf8_is_replaced_and_flagged() {
        let mut lines = Lines::new(Cursor::new(b"ok\ncaf\xe9\n".to_vec()));
        assert_eq!(lines.next_line().unwrap().unwrap().text, "ok");
        assert!(!lines.lossy);
        assert_eq!(lines.next_line().unwrap().unwrap().text, "caf\u{fffd}");
        assert!(lines.lossy);
    }

    #[test]
    fn skip_passes_lines_without_reading_them() {
        let mut lines = Lines::new(Cursor::new(b"1\n2\n3\n4\n".to_vec()));
        lines.skip(2).unwrap();
        let next = lines.next_line().unwrap().unwrap();
        assert_eq!((next.number, next.text.as_str()), (3, "3"));
    }

    #[test]
    fn clipping_says_how_much_was_left_out() {
        let long = "x".repeat(MAX_LINE_CHARS + 5);
        let (shown, was_cut) = clip(&long, false);
        assert!(was_cut);
        assert!(shown.ends_with(" […5 more characters]"), "{shown}");
        assert_eq!(clip("short", false), ("short".to_string(), false));

        let mut line = "a".repeat(5_000);
        line.push_str("NEEDLE");
        line.push_str(&"b".repeat(5_000));
        let (shown, was_cut) = clip_around(&line, 5_000, false);
        assert!(was_cut);
        assert!(shown.contains("NEEDLE"), "{shown}");
        assert!(shown.starts_with("[…4800 characters] "), "{shown}");
        assert!(shown.ends_with("more characters]"), "{shown}");
    }
}
