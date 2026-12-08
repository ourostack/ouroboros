use crate::config::{HostConfig, token_digest};

/// Verifies a plugin's bearer token against the host's configured digests in constant time.
pub struct Authenticator {
    entries: Vec<(String, String)>,
}

impl Authenticator {
    pub fn from_config(config: &HostConfig) -> Self {
        Self {
            entries: config
                .senses
                .iter()
                .map(|s| (s.sense_id.clone(), s.token_sha256.clone()))
                .collect(),
        }
    }

    /// An unknown `sense_id` does the same comparison work as a wrong token.
    pub fn verify(&self, sense_id: &str, token: &str) -> bool {
        let presented = token_digest(token);
        let expected = self
            .entries
            .iter()
            .find(|(id, _)| id == sense_id)
            .map_or("0".repeat(64), |(_, d)| d.clone());
        let same = constant_time_eq(presented.as_bytes(), expected.as_bytes());
        same && self.entries.iter().any(|(id, _)| id == sense_id)
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
