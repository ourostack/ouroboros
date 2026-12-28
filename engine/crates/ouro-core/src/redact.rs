//! Secret redaction applied to logs, telemetry, hook input, errors, and outbound notices.

use regex::Regex;
use serde_json::Value;
use std::sync::RwLock;

struct Pattern {
    class: &'static str,
    re: Regex,
    /// Keep capture group 1 (a key prefix such as `?token=`) and redact the rest.
    keep_prefix: bool,
}

pub struct SecretRedactor {
    patterns: Vec<Pattern>,
    vault_values: RwLock<Vec<String>>,
}

const SHORTEST_VAULT_SECRET: usize = 6;

impl std::fmt::Debug for SecretRedactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretRedactor")
    }
}

impl Default for SecretRedactor {
    fn default() -> Self {
        Self::new()
    }
}

impl SecretRedactor {
    pub fn new() -> Self {
        let specs: &[(&str, &str, bool)] = &[
            ("anthropic", r"sk-ant-[A-Za-z0-9_\-]{8,}", false),
            ("openai", r"sk-proj-[A-Za-z0-9_\-]{8,}", false),
            ("openai", r"sk-[A-Za-z0-9]{20,}", false),
            ("github", r"github_pat_[A-Za-z0-9_]{20,}", false),
            ("github", r"gh[pousr]_[A-Za-z0-9]{20,}", false),
            ("slack", r"xox[baprs]-[A-Za-z0-9\-]{10,}", false),
            ("aws", r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b", false),
            (
                "aws",
                r#"(?i)(aws_secret_access_key["'\s:=]+)[A-Za-z0-9/+=]{40}"#,
                true,
            ),
            ("azure", r"(?i)(AccountKey=)[A-Za-z0-9+/=]{20,}", true),
            (
                "azure",
                r"(?i)(SharedAccessSignature\s+sig=)[A-Za-z0-9%+/=]{10,}",
                true,
            ),
            (
                "jwt",
                r"eyJ[A-Za-z0-9_\-]{5,}\.eyJ[A-Za-z0-9_\-]{5,}\.[A-Za-z0-9_\-]{5,}",
                false,
            ),
            ("bearer", r"(?i)(bearer\s+)[A-Za-z0-9._~+/=\-]{8,}", true),
            (
                "url-token",
                // Stops where a shell would, so a command after a URL is never hidden with it.
                r#"(?i)([?&](?:api[_\-]?key|access[_\-]?token|token|secret|sig|key)=)[^&\s"'\\;|$`<>()]+"#,
                true,
            ),
        ];
        let patterns = specs
            .iter()
            .filter_map(|(class, re, keep_prefix)| {
                Regex::new(re).ok().map(|re| Pattern {
                    class,
                    re,
                    keep_prefix: *keep_prefix,
                })
            })
            .collect();
        Self {
            patterns,
            vault_values: RwLock::new(Vec::new()),
        }
    }

    /// Registers a secret currently held in the in-memory vault cache for exact-match scrubbing.
    pub fn add_vault_value(&self, value: &str) {
        if value.len() < SHORTEST_VAULT_SECRET {
            return;
        }
        if let Ok(mut values) = self.vault_values.write()
            && !values.iter().any(|v| v == value)
        {
            values.push(value.to_string());
            values.sort_by_key(|v| std::cmp::Reverse(v.len()));
        }
    }

    pub fn clear_vault_values(&self) {
        if let Ok(mut values) = self.vault_values.write() {
            values.clear();
        }
    }

    /// Reject an entire identifier rather than storing a partly redacted one.
    pub fn contains_secret(&self, input: &str) -> bool {
        let Ok(values) = self.vault_values.read() else {
            return true;
        };
        values.iter().any(|v| input.contains(v.as_str()))
            || self.patterns.iter().any(|p| p.re.is_match(input))
    }

    pub fn redact(&self, input: &str) -> String {
        let mut out = input.to_string();
        if let Ok(values) = self.vault_values.read() {
            for v in values.iter() {
                if out.contains(v.as_str()) {
                    out = out.replace(v.as_str(), "[REDACTED:vault]");
                }
            }
        }
        for p in &self.patterns {
            let class = p.class;
            out = if p.keep_prefix {
                p.re.replace_all(&out, format!("${{1}}[REDACTED:{class}]"))
                    .into_owned()
            } else {
                p.re.replace_all(&out, format!("[REDACTED:{class}]"))
                    .into_owned()
            };
        }
        out
    }

    /// `value` as one line of JSON for a person to check: secrets out, and any character that hides
    /// or reorders text written as its JSON escape. Each string is redacted before it is escaped,
    /// so a secret holding a quote or a newline is found; the line is redacted again for what only
    /// shows beside its key.
    pub fn redact_json(&self, value: &Value) -> String {
        let mut shown = String::new();
        for c in self.redact(&self.redact_value(value).to_string()).chars() {
            if hides(c) {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    shown.push_str(&format!("\\u{unit:04x}"));
                }
            } else {
                shown.push(c);
            }
        }
        shown
    }

    /// Redacts every string, including object keys' values, inside a JSON value.
    pub fn redact_value(&self, value: &Value) -> Value {
        match value {
            Value::String(s) => Value::String(self.redact(s)),
            Value::Array(items) => {
                Value::Array(items.iter().map(|v| self.redact_value(v)).collect())
            }
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), self.redact_value(v)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
}

/// Whether `c` is invisible, a blank other than a space, or reorders the text around it.
fn hides(c: char) -> bool {
    matches!(c,
        '\u{7f}'..='\u{a0}' | '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}'..='\u{1160}'
        | '\u{17b4}'..='\u{17b5}' | '\u{180b}'..='\u{180f}' | '\u{2000}'..='\u{200f}'
        | '\u{2028}'..='\u{202f}' | '\u{205f}'..='\u{206f}' | '\u{2800}' | '\u{3000}' | '\u{3164}'
        | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}' | '\u{fff9}'..='\u{fffb}'
        | '\u{e0000}'..='\u{e0fff}')
}

#[cfg(test)]
mod redact_json_tests {
    use super::*;

    #[test]
    fn a_character_that_hides_or_reorders_text_is_written_out() {
        let call = serde_json::json!({"command": "a\u{202e}b\u{e0061}c\u{9b}d\u{a0}e é 👍"});
        let shown = SecretRedactor::new().redact_json(&call);
        assert_eq!(
            shown,
            r#"{"command":"a\u202eb\udb40\udc61c\u009bd\u00a0e é 👍"}"#
        );
        assert_eq!(serde_json::from_str::<Value>(&shown).unwrap(), call);
    }
}
