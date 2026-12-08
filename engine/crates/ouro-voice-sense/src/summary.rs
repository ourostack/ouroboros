//! Post-call transcript accumulator and structured summary builder for `desk/_record/` and
//! `arc/` persistence (closes V-16).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpeakerRole {
    Caller,
    Assistant,
    System,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptEntry {
    pub role: SpeakerRole,
    pub text: String,
    pub timestamp_ms: u64,
    #[serde(default)]
    pub redacted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallSummary {
    pub call_id: String,
    pub transport: String,
    pub caller_external_id: String,
    pub started_at_ms: u64,
    pub ended_at_ms: u64,
    pub duration_ms: u64,
    pub end_reason: String,
    pub utterance_count: usize,
    pub caller_utterances: usize,
    pub assistant_utterances: usize,
    pub transcript_lines: Vec<String>,
    pub markdown: String,
}

#[derive(Debug, Clone)]
pub struct TranscriptRecorder {
    call_id: String,
    transport: String,
    caller_external_id: String,
    started_at_ms: u64,
    entries: Vec<TranscriptEntry>,
    max_entries: usize,
}

impl TranscriptRecorder {
    pub fn new(
        call_id: &str,
        transport: &str,
        caller_external_id: &str,
        started_at_ms: u64,
    ) -> Self {
        Self {
            call_id: call_id.into(),
            transport: transport.into(),
            caller_external_id: caller_external_id.into(),
            started_at_ms,
            entries: Vec::new(),
            max_entries: 2_000,
        }
    }

    pub fn record(&mut self, role: SpeakerRole, text: &str, timestamp_ms: u64, redacted: bool) {
        let trimmed = text.trim();
        if trimmed.is_empty() || self.entries.len() >= self.max_entries {
            return;
        }
        self.entries.push(TranscriptEntry {
            role,
            text: trimmed.into(),
            timestamp_ms,
            redacted,
        });
    }

    pub fn entries(&self) -> &[TranscriptEntry] {
        &self.entries
    }

    /// Produces a deterministic post-call summary record ready to forward to the host for
    /// durable storage in `desk/_record/` and `arc/`.
    pub fn finalize(&self, ended_at_ms: u64, end_reason: &str) -> CallSummary {
        let duration_ms = ended_at_ms.saturating_sub(self.started_at_ms);
        let caller_utterances = self
            .entries
            .iter()
            .filter(|e| e.role == SpeakerRole::Caller)
            .count();
        let assistant_utterances = self
            .entries
            .iter()
            .filter(|e| e.role == SpeakerRole::Assistant)
            .count();
        let transcript_lines: Vec<String> = self
            .entries
            .iter()
            .map(|e| {
                let who = match e.role {
                    SpeakerRole::Caller => "caller",
                    SpeakerRole::Assistant => "assistant",
                    SpeakerRole::System => "system",
                };
                format!("[{}] {}: {}", e.timestamp_ms, who, e.text)
            })
            .collect();
        let mut markdown = format!(
            "## Voice call summary (`{}`)\n\n- Transport: `{}`\n- Caller: `{}`\n- Duration: {} ms\n- End reason: `{}`\n- Turns: {} caller, {} assistant\n",
            self.call_id,
            self.transport,
            self.caller_external_id,
            duration_ms,
            end_reason,
            caller_utterances,
            assistant_utterances,
        );
        if !transcript_lines.is_empty() {
            markdown.push_str("\n### Transcript\n\n");
            for line in &transcript_lines {
                markdown.push_str("- ");
                markdown.push_str(line);
                markdown.push('\n');
            }
        }
        CallSummary {
            call_id: self.call_id.clone(),
            transport: self.transport.clone(),
            caller_external_id: self.caller_external_id.clone(),
            started_at_ms: self.started_at_ms,
            ended_at_ms,
            duration_ms,
            end_reason: end_reason.into(),
            utterance_count: self.entries.len(),
            caller_utterances,
            assistant_utterances,
            transcript_lines,
            markdown,
        }
    }
}
