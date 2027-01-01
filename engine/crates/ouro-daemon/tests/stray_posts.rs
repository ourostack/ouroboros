//! What `ouro-v2 doctor` says of iMessage, read from the real sense's `/health`, when requests
//! that aren't BlueBubbles' reach its port.

use ouro_core::redact::SecretRedactor;
use ouro_daemon::nerves::imessage_health::{build_report, probe_imessage_health};
use ouro_sense_sdk::{ClientError, InboundAck, InboundParams, NullSink};
use sense_imessage::{
    BlueBubblesApi, BlueBubblesConfig, InboundSink, SendHealth, Webhook, WebhookConfig,
    WebhookServer,
};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

const WAIT: Duration = crate::patience::PATIENCE;

struct Accepts;

impl InboundSink for Accepts {
    fn send_inbound(&self, _: &InboundParams) -> Result<InboundAck, ClientError> {
        Ok(InboundAck {
            accepted: true,
            duplicate: false,
            seq: None,
        })
    }
}

struct Sense {
    server: WebhookServer,
    _staging: tempfile::TempDir,
}

impl Sense {
    fn start() -> Self {
        let staging = tempfile::tempdir().unwrap();
        let api = BlueBubblesApi::new(BlueBubblesConfig {
            // Nothing here makes the sense call BlueBubbles.
            base_url: "http://127.0.0.1:9".into(),
            password: "bb-pass".into(),
            allow_loopback_http: true,
            timeout: Duration::from_secs(1),
        });
        let webhook = Webhook::new(
            WebhookConfig {
                secret: "hook-secret".into(),
                staging_dir: staging.path().to_path_buf(),
                max_attachment_bytes: 1024,
            },
            Arc::new(api.unwrap()),
            Arc::new(Accepts),
            Arc::new(NullSink),
        );
        let health = Arc::new(SendHealth::new());
        Self {
            server: WebhookServer::start("127.0.0.1:0", Arc::new(webhook), health).unwrap(),
            _staging: staging,
        }
    }

    fn post(&self, path: &str, body: &str) -> u16 {
        let url = format!("http://{}{path}", self.server.local_addr());
        match ureq::post(&url).timeout(WAIT).send_string(body) {
            Ok(answer) => answer.status(),
            Err(ureq::Error::Status(status, _)) => status,
            Err(e) => panic!("{path}: {e}"),
        }
    }

    /// The push requests another program sent this port by mistake.
    fn strays(&self) {
        let path = format!("/3/device/{}", "ab".repeat(32));
        for _ in 0..98 {
            assert_eq!(self.post(&path, r#"{"aps":{"alert":"hi"}}"#), 404);
        }
        assert_eq!(self.post("/", "{}"), 401);
    }

    fn text(&self, path: &str, guid: &str) -> u16 {
        let event = json!({
            "type": "new-message",
            "data": {
                "guid": guid,
                "isFromMe": false,
                "chatGuid": "iMessage;-;+15550100",
                "handle": {"address": "+15550100"},
                "text": "hello"
            }
        });
        self.post(path, &event.to_string())
    }

    /// What doctor finds wrong with iMessage, or nothing while it is green.
    fn findings(&self) -> Vec<String> {
        let url = format!("http://{}/health", self.server.local_addr());
        let health = probe_imessage_health(&url, WAIT).unwrap();
        build_report(url, health, &SecretRedactor::new())
            .diagnostics
            .into_iter()
            .map(|d| d.message)
            .collect()
    }
}

#[test]
fn stray_posts_leave_imessage_green() {
    let sense = Sense::start();
    sense.strays();
    assert_eq!(sense.findings(), Vec::<String>::new());
    assert_eq!(sense.text("/webhook?secret=hook-secret", "text-1"), 200);
    assert_eq!(sense.findings(), Vec::<String>::new());
    sense.server.stop();
}

#[test]
fn a_misdirected_bluebubbles_shows_red_until_a_webhook_is_accepted() {
    let sense = Sense::start();
    for (path, shown, status) in [
        ("/webhook?secret=old-secret", "/webhook", 401),
        ("/webhook", "/webhook", 401),
        ("/old-webhook?secret=hook-secret", "/old-webhook", 404),
        ("/old-webhook", "/old-webhook", 404),
    ] {
        assert_eq!(sense.text(path, "refused"), status);
        sense.strays();
        let findings = sense.findings();
        let expected = format!("rejected 1 webhook(s); last rejection: HTTP {status} on `{shown}`");
        assert_eq!(findings.len(), 1, "{path}: {findings:?}");
        assert!(findings[0].contains(&expected), "{path}: {findings:?}");

        assert_eq!(sense.text("/webhook?secret=hook-secret", path), 200);
        assert_eq!(sense.findings(), Vec::<String>::new(), "{path}");
    }
    sense.server.stop();
}
