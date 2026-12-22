//! `person.locate`: the Find My app's reader first, then BlueBubbles, and what each said when
//! neither knows.
#![cfg(unix)]

use sense_imessage::api::{BlueBubblesApi, BlueBubblesConfig};
use sense_imessage::find_my::locate;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::time::Duration;

/// A BlueBubbles server that lists `friends`; `None` refuses.
fn bridge(friends: Option<Value>) -> BlueBubblesApi {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    std::thread::spawn(move || {
        for req in server.incoming_requests() {
            assert!(req.url().starts_with("/api/v1/icloud/findmy/friends?"));
            let reply = match &friends {
                Some(f) => tiny_http::Response::from_string(json!({"data": f}).to_string()),
                None => tiny_http::Response::from_string("{}").with_status_code(500),
            };
            let _ = req.respond(reply);
        }
    });
    BlueBubblesApi::new(BlueBubblesConfig {
        base_url: format!("http://{addr}"),
        password: "pw".into(),
        allow_loopback_http: true,
        timeout: Duration::from_secs(5),
    })
    .unwrap()
}

/// A reader that answers one request with `reply`, handing back the request.
fn reader(dir: &std::path::Path, reply: &'static str) -> std::thread::JoinHandle<String> {
    let listener = UnixListener::bind(dir.join("reader.sock")).unwrap();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        stream.write_all(reply.as_bytes()).unwrap();
        line
    })
}

fn sam() -> Vec<String> {
    vec!["+15550142".into(), "sam@example.com".into()]
}

#[test]
fn the_app_answers_first_and_is_asked_by_every_handle_and_name() {
    let dir = tempfile::tempdir().unwrap();
    let asked = reader(
        dir.path(),
        "{\"place\":\"Springfield, Illinois\",\"status\":\"Live\"}\n",
    );
    let api = bridge(None);
    let found = locate(&api, &dir.path().join("reader.sock"), &sam(), "Sam\tR").unwrap();
    assert_eq!(found["place"], "Springfield, Illinois");
    assert_eq!(found["source"], "Find My app");
    assert_eq!(asked.join().unwrap(), "Sam R\t+15550142\tsam@example.com\n");
}

#[test]
fn bluebubbles_stands_in_with_the_time_it_last_heard() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("reader.sock");
    let friend = |handle: &str, at: Value, address: Value| {
        json!({"handle": handle, "coordinates": at, "long_address": address,
               "last_updated": 1_798_000_000_000_i64, "status": "live"})
    };
    let someone = friend("+15550177", json!([1.0, 1.0]), json!("Elsewhere"));
    let silent = friend("sam@example.com", json!([0, 0]), Value::Null);
    let api = bridge(Some(json!([
        someone,
        silent,
        friend("+1 (555) 0142", json!([39.5, -89.25]), json!("1 Main St"))
    ])));
    let found = locate(&api, &missing, &sam(), "Sam").unwrap();
    assert_eq!(found["place"], "1 Main St (39.5000,-89.2500)");
    assert_eq!(found["source"], "BlueBubbles");
    assert!(found["read_at"].as_str().unwrap().starts_with("2026-12-"));

    let bare = friend("+15550142", json!([39.5, -89.25]), json!(" "));
    let found = locate(&bridge(Some(json!([bare]))), &missing, &sam(), "Sam").unwrap();
    assert_eq!(found["place"], "39.5000,-89.2500");
}

#[test]
fn when_neither_knows_the_error_says_what_each_answered() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("reader.sock");
    let why = locate(&bridge(Some(json!([]))), &socket, &sam(), "Sam").unwrap_err();
    assert!(why.contains("isn't installed"), "{why}");
    assert!(why.contains("BlueBubbles: has no location"), "{why}");

    let asked = reader(dir.path(), "{\"error\":\"Find My has no window open\"}\n");
    let why = locate(&bridge(None), &socket, &sam(), "Sam").unwrap_err();
    asked.join().unwrap();
    assert!(why.contains("Find My has no window open"), "{why}");

    std::fs::remove_file(&socket).unwrap();
    let asked = reader(dir.path(), "");
    let why = locate(&bridge(Some(Value::Null)), &socket, &sam(), "Sam").unwrap_err();
    asked.join().unwrap();
    assert!(why.contains("stopped early"), "{why}");

    // The socket is there and nobody listens.
    let why = locate(&bridge(Some(Value::Null)), &socket, &sam(), "Sam").unwrap_err();
    assert!(why.contains("didn't answer"), "{why}");
}
