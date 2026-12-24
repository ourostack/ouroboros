//! Server-Sent Events parser (WHATWG event-stream rules).

use std::io::BufRead;

const MAX_EVENT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SseEvent {
    /// The last event id seen on the stream (it persists across events).
    pub id: Option<String>,
    pub event: Option<String>,
    pub data: String,
    pub retry: Option<u64>,
}

#[derive(Debug, Default)]
pub struct SseParser {
    data: Vec<String>,
    has_data: bool,
    event: Option<String>,
    last_id: Option<String>,
    retry: Option<u64>,
    size: usize,
}

impl SseParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn last_event_id(&self) -> Option<&str> {
        self.last_id.as_deref()
    }

    /// Feeds one line (without its terminator); returns an event when a blank line dispatches one.
    pub fn feed_line(&mut self, line: &str) -> Option<SseEvent> {
        if line.is_empty() {
            return self.dispatch();
        }
        if line.starts_with(':') {
            return None;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "data" => {
                self.size += value.len();
                self.data.push(value.to_string());
                self.has_data = true;
            }
            "event" => self.event = Some(value.to_string()),
            "id" if !value.contains('\0') => self.last_id = Some(value.to_string()),
            "retry" if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => {
                self.retry = value.parse().ok();
            }
            _ => {}
        }
        None
    }

    fn dispatch(&mut self) -> Option<SseEvent> {
        let retry = self.retry.take();
        let event = self.event.take();
        self.size = 0;
        if !self.has_data {
            // An event with only an id/retry still updates reconnection state.
            if retry.is_some() {
                return Some(SseEvent {
                    id: self.last_id.clone(),
                    event,
                    data: String::new(),
                    retry,
                });
            }
            return None;
        }
        self.has_data = false;
        Some(SseEvent {
            id: self.last_id.clone(),
            event,
            data: std::mem::take(&mut self.data).join("\n"),
            retry,
        })
    }
}

/// Reads events until EOF or `on_event` returns false. An oversized event is `InvalidData`.
pub fn read_events<R: BufRead>(
    mut reader: R,
    mut on_event: impl FnMut(SseEvent) -> bool,
) -> std::io::Result<()> {
    let mut parser = SseParser::new();
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if reader.read_until(b'\n', &mut buf)? == 0 {
            return Ok(());
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim_end_matches(['\n', '\r']);
        if let Some(ev) = parser.feed_line(line)
            && !on_event(ev)
        {
            return Ok(());
        }
        if parser.size > MAX_EVENT_BYTES {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Vec<SseEvent> {
        let mut out = Vec::new();
        read_events(text.as_bytes(), |e| {
            out.push(e);
            true
        })
        .unwrap();
        out
    }

    #[test]
    fn multi_line_data_ids_and_events() {
        let evs = parse("id: 7\nevent: message\ndata: a\ndata: b\n\ndata:c\r\n\r\n");
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].data, "a\nb");
        assert_eq!(evs[0].id.as_deref(), Some("7"));
        assert_eq!(evs[0].event.as_deref(), Some("message"));
        assert_eq!(evs[1].data, "c");
        assert_eq!(evs[1].id.as_deref(), Some("7"), "last id persists");
        assert_eq!(evs[1].event, None);
    }

    #[test]
    fn comments_retry_and_empty_data() {
        let evs = parse(": keepalive\nretry: 250\n\nretry: x\nid: 9\ndata:\n\n");
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].retry, Some(250));
        assert_eq!(evs[0].data, "");
        assert_eq!(evs[1].id.as_deref(), Some("9"));
        assert_eq!(evs[1].retry, None);
    }

    #[test]
    fn incomplete_trailing_event_is_dropped_and_stop_works() {
        assert!(parse("data: partial\n").is_empty());
        let mut n = 0;
        read_events("data: 1\n\ndata: 2\n\n".as_bytes(), |_| {
            n += 1;
            false
        })
        .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn field_without_colon_and_nul_id() {
        let mut p = SseParser::new();
        assert!(p.feed_line("data").is_none());
        assert!(p.feed_line("id: a\0b").is_none());
        let ev = p.feed_line("").unwrap();
        assert_eq!(ev.data, "");
        assert_eq!(p.last_event_id(), None);
    }
}
