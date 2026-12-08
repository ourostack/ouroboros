//! Incremental Server-Sent Events parsing: bytes in, complete events out, no buffering of the
//! whole body.

use std::io::{self, Read};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
    pub id: Option<String>,
}

impl SseEvent {
    pub fn is_done(&self) -> bool {
        self.data.trim() == "[DONE]"
    }
}

#[derive(Debug, Default)]
pub struct SseParser {
    line: Vec<u8>,
    skip_lf: bool,
    event: Option<String>,
    data: Vec<String>,
    id: Option<String>,
    has_fields: bool,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds a chunk of any size; chunk boundaries may fall anywhere, including mid-line,
    /// between `\r` and `\n`, or inside a multi-byte character.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<SseEvent> {
        let mut out = Vec::new();
        for &b in bytes {
            if self.skip_lf {
                self.skip_lf = false;
                if b == b'\n' {
                    continue;
                }
            }
            match b {
                b'\n' => self.end_line(&mut out),
                b'\r' => {
                    self.skip_lf = true;
                    self.end_line(&mut out);
                }
                _ => self.line.push(b),
            }
        }
        out
    }

    /// Call at end of stream: an event whose terminating blank line never arrived is still
    /// delivered (providers sometimes close right after the last `data:` line).
    pub fn finish(&mut self) -> Vec<SseEvent> {
        let mut out = Vec::new();
        if !self.line.is_empty() {
            self.end_line(&mut out);
        }
        self.dispatch(&mut out);
        out
    }

    fn end_line(&mut self, out: &mut Vec<SseEvent>) {
        let raw = std::mem::take(&mut self.line);
        if raw.is_empty() {
            self.dispatch(out);
            return;
        }
        let line = String::from_utf8_lossy(&raw);
        if line.starts_with(':') {
            return;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line.as_ref(), ""),
        };
        match field {
            "event" => {
                self.event = Some(value.to_string());
                self.has_fields = true;
            }
            "data" => {
                self.data.push(value.to_string());
                self.has_fields = true;
            }
            "id" => {
                self.id = Some(value.to_string());
                self.has_fields = true;
            }
            _ => {}
        }
    }

    fn dispatch(&mut self, out: &mut Vec<SseEvent>) {
        let event = self.event.take();
        let id = self.id.take();
        let data = std::mem::take(&mut self.data);
        let had = std::mem::take(&mut self.has_fields);
        if had && !data.is_empty() {
            out.push(SseEvent {
                event,
                data: data.join("\n"),
                id,
            });
        }
    }
}

/// Pulls events from a reader one at a time; reads only as many bytes as the next event needs.
pub struct SseReader<R: Read> {
    reader: R,
    parser: SseParser,
    pending: std::collections::VecDeque<SseEvent>,
    eof: bool,
}

impl<R: Read> SseReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            parser: SseParser::new(),
            pending: Default::default(),
            eof: false,
        }
    }
}

impl<R: Read> Iterator for SseReader<R> {
    type Item = io::Result<SseEvent>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut buf = [0u8; 4096];
        loop {
            if let Some(e) = self.pending.pop_front() {
                return Some(Ok(e));
            }
            if self.eof {
                return None;
            }
            match self.reader.read(&mut buf) {
                Ok(0) => {
                    self.eof = true;
                    self.pending.extend(self.parser.finish());
                }
                Ok(n) => self.pending.extend(self.parser.feed(&buf[..n])),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.eof = true;
                    return Some(Err(e));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_all(chunks: &[&[u8]]) -> Vec<SseEvent> {
        let mut p = SseParser::new();
        let mut out = Vec::new();
        for c in chunks {
            out.extend(p.feed(c));
        }
        out.extend(p.finish());
        out
    }

    #[test]
    fn event_and_data_fields() {
        let ev = parse_all(&[b"event: ping\ndata: {\"a\":1}\n\n"]);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].event.as_deref(), Some("ping"));
        assert_eq!(ev[0].data, "{\"a\":1}");
    }

    #[test]
    fn multi_line_data_joined_with_newline() {
        let ev = parse_all(&[b"data: one\ndata: two\ndata:three\n\n"]);
        assert_eq!(ev[0].data, "one\ntwo\nthree");
    }

    #[test]
    fn comments_and_unknown_fields_ignored() {
        let ev = parse_all(&[b": keepalive\nretry: 100\ndata: x\n\n: tail\n\n"]);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].data, "x");
    }

    #[test]
    fn crlf_and_lone_cr_terminators() {
        let ev = parse_all(&[b"data: a\r\n\r\ndata: b\r\rdata: c\n\n"]);
        let data: Vec<_> = ev.iter().map(|e| e.data.as_str()).collect();
        assert_eq!(data, ["a", "b", "c"]);
    }

    #[test]
    fn crlf_split_between_cr_and_lf() {
        let ev = parse_all(&[b"data: a\r", b"\n\r", b"\ndata: b\n\n"]);
        let data: Vec<_> = ev.iter().map(|e| e.data.as_str()).collect();
        assert_eq!(data, ["a", "b"]);
    }

    #[test]
    fn every_split_point_yields_same_events() {
        let src = "event: x\ndata: h\u{e9}llo\ndata: w\n\ndata: [DONE]\n\n".as_bytes();
        let whole = parse_all(&[src]);
        for i in 0..src.len() {
            assert_eq!(parse_all(&[&src[..i], &src[i..]]), whole, "split at {i}");
        }
        assert!(whole[1].is_done());
    }

    #[test]
    fn unterminated_final_event_delivered_on_finish() {
        let ev = parse_all(&[b"data: tail"]);
        assert_eq!(ev[0].data, "tail");
    }

    #[test]
    fn blank_data_value_and_missing_space() {
        let ev = parse_all(&[b"data:\ndata:\n\n"]);
        assert_eq!(ev[0].data, "\n");
    }

    #[test]
    fn reader_streams_incrementally() {
        struct Slow(Vec<Vec<u8>>);
        impl Read for Slow {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0.is_empty() {
                    return Err(io::Error::other("must not read past needed bytes"));
                }
                let c = self.0.remove(0);
                buf[..c.len()].copy_from_slice(&c);
                Ok(c.len())
            }
        }
        let mut r = SseReader::new(Slow(vec![b"data: 1\n\nda".to_vec(), b"ta: 2\n\n".to_vec()]));
        assert_eq!(r.next().unwrap().unwrap().data, "1");
        assert_eq!(r.next().unwrap().unwrap().data, "2");
    }
}
