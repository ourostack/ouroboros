use ouro_sense_sdk::testing::MockHost;
use ouro_sense_sdk::{Frame, Limits, NullSink, SenseHandler, method, now_ms};
use sense_a2a::crypto::{A2AIdentity, FriendsKind, format_iso8601_utc_ms, seal_envelope};
use sense_a2a::handoff::{KeyHandoff, PeerFiles, follow, keep_own_handoff, own_handoffs};
use sense_a2a::seen::MemorySeenLedger;
use sense_a2a::{A2AConfig, A2ASense, PeerEndpoint, load_peers_file};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

struct Bundle {
    dir: tempfile::TempDir,
    files: PeerFiles,
}

impl Bundle {
    /// A bundle whose friend record and peers file know a peer as `did`, at `trust`.
    fn new(did: &str, trust: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().to_path_buf();
        std::fs::create_dir_all(bundle.join("friends")).unwrap();
        let peers_file = bundle.join("peers.json");
        let peers =
            json!({"peers": [{"name": "Peer", "did": did, "url": "https://peer.example/a2a"}]});
        std::fs::write(&peers_file, peers.to_string()).unwrap();
        let files = PeerFiles {
            bundle,
            peers_file: Some(peers_file),
        };
        let this = Self { dir, files };
        this.friend("peer", did, trust);
        this
    }

    fn friend_file(&self, id: &str) -> PathBuf {
        self.files.bundle.join(format!("friends/{id}.json"))
    }

    fn friend(&self, id: &str, did: &str, trust: &str) {
        let record = json!({
            "id": id, "name": id, "trustLevel": trust, "notes": {"about": {"value": did}},
            "externalIds": [{"provider": "a2a-agent", "externalId": did}],
            "agentMeta": {"a2a": {"did": did, "endpointUrl": "https://peer.example/a2a"}},
        });
        std::fs::write(self.friend_file(id), record.to_string()).unwrap();
    }

    fn record(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.friend_file("peer")).unwrap()).unwrap()
    }

    fn holds(&self, did: &str) -> bool {
        self.record()["externalIds"][0]["externalId"] == did
    }
}

fn at(seconds: u64) -> String {
    format_iso8601_utc_ms(1_797_602_103_000 + seconds * 1000)
}

fn ids<const N: usize>() -> [A2AIdentity; N] {
    std::array::from_fn(|_| A2AIdentity::generate().unwrap())
}

/// Made by the friends library v1 agents sign with, from the seeds `[1; 32]` and `[2; 32]`.
#[test]
fn signs_the_same_handoff_as_a_v1_agent() {
    let [old, new] = [1, 2].map(|b| A2AIdentity::from_seed(zeroize::Zeroizing::new([b; 32])));
    let theirs = json!({
        "oldDid": "did:key:z6Mkon3Necd6NkkyfoGoHxid2znGc59LU3K7mubaRcFbLfLX",
        "newDid": "did:key:z6Mko9hTggMwjSTEaJaPUfE6tqcy2xvU6BnNq3e3o8qVBiyH",
        "rotationProof": "PGaJ3one8dAAiqJkNl+snCf5aLqZsgkxy3UiLOLwNdtGX5eS9tBAlhM2WxNgaSOatMyKUu6uwe0WAoObG05CDw==",
        "successorProof": "xBsrO1h/RBNBgoZdC6p8oRcQt+R8E7MN4o+XnS2lUDfBW3L6Ryq/LBGwtkxLCF2KOOjccEtj9yQ1PFQlDmL9DA==",
        "issuedAt": "2026-12-23T03:00:00.000Z",
    });
    let ours = KeyHandoff::sign(&old, &new, "2026-12-23T03:00:00.000Z");
    assert_eq!(serde_json::to_value(ours).unwrap(), theirs);
}

#[test]
fn follows_a_trusted_peer_across_every_change_it_missed() {
    let [first, second, third] = ids();
    let bundle = Bundle::new(&first.did, "family");
    // A note that already names the new DID doesn't stop the move.
    let mut noted = bundle.record();
    noted["notes"]["new key"] = json!({"value": third.did});
    std::fs::write(bundle.friend_file("peer"), noted.to_string()).unwrap();
    let carried = json!([
        KeyHandoff::sign(&first, &second, &at(0)),
        "not a handoff",
        KeyHandoff::sign(&second, &third, &at(1)),
    ]);
    let moved = follow(&bundle.files, &third.did, &carried).unwrap();
    assert_eq!(moved.as_deref(), Some(first.did.as_str()));
    let record = bundle.record();
    assert!(bundle.holds(&third.did));
    assert_eq!(record["agentMeta"]["a2a"]["did"], third.did);
    assert_eq!(record["trustLevel"], "family");
    // What the agent wrote about the peer is its own record of the past.
    assert_eq!(record["notes"]["about"]["value"], first.did);
    let peers = load_peers_file(bundle.files.peers_file.as_ref().unwrap()).unwrap();
    assert_eq!(peers.keys().collect::<Vec<_>>(), [&third.did]);
    // The next message carries the same handoffs and changes nothing.
    assert_eq!(follow(&bundle.files, &third.did, &carried), Ok(None));
}

#[test]
fn moves_nothing_for_a_handoff_it_should_not_follow() {
    let [old, new, thief] = ids();
    let good = KeyHandoff::sign(&old, &new, &at(0));
    let bundle = Bundle::new(&old.did, "family");
    let refused = |did: &str, carried: Value| {
        let out = follow(&bundle.files, did, &carried);
        assert!(bundle.holds(&old.did), "{carried}");
        out
    };
    // Someone else's copy, no handoff at all, and one that leads from nobody known.
    assert_eq!(refused(&thief.did, json!([good])), Ok(None));
    assert_eq!(refused(&new.did, Value::Null), Ok(None));
    let unknown = KeyHandoff::sign(&thief, &new, &at(0));
    assert_eq!(refused(&new.did, json!([unknown])), Ok(None));
    // The thief names itself the successor, or claims a consent the new key never gave.
    let mut stolen = KeyHandoff::sign(&thief, &new, &at(0));
    stolen.old_did = old.did.clone();
    assert!(refused(&new.did, json!([stolen])).is_err());
    let mut unasked = KeyHandoff::sign(&old, &thief, &at(0));
    unasked.new_did = new.did.clone();
    assert!(refused(&new.did, json!([unasked])).is_err());
    // Not a date, or a chain whose second change is dated before its first.
    let undated = KeyHandoff::sign(&old, &new, "soon");
    assert!(refused(&new.did, json!([undated])).is_err());
    let first = KeyHandoff::sign(&old, &thief, &at(1));
    let second = KeyHandoff::sign(&thief, &new, &at(0));
    assert!(refused(&new.did, json!([first, second])).is_err());
    // A loop of handoffs that never reaches a known DID ends.
    let [a, b] = ids();
    let round = json!([
        KeyHandoff::sign(&a, &b, &at(0)),
        KeyHandoff::sign(&b, &a, &at(1))
    ]);
    assert_eq!(refused(&a.did, round), Ok(None));
}

#[test]
fn keeps_untrusted_and_hand_linked_peers_apart() {
    let [old, new] = ids();
    let carried = json!([KeyHandoff::sign(&old, &new, &at(0))]);
    let stranger = Bundle::new(&old.did, "acquaintance");
    assert_eq!(follow(&stranger.files, &new.did, &carried), Ok(None));
    assert!(stranger.holds(&old.did));

    let linked = Bundle::new(&old.did, "family");
    linked.friend("again", &new.did, "friend");
    assert_eq!(follow(&linked.files, &new.did, &carried), Ok(None));
    linked.friend("again", &new.did, "stranger");
    let why = follow(&linked.files, &new.did, &carried).unwrap_err();
    assert!(why.contains("`again` already holds the new DID"), "{why}");
    assert!(linked.holds(&old.did));
}

#[test]
fn a_failed_move_is_finished_by_the_next_message() {
    let [old, new] = ids();
    let carried = json!([KeyHandoff::sign(&old, &new, &at(0))]);
    let bundle = Bundle::new(&old.did, "friend");
    // A folder in the way of the record's temporary copy stops the second write.
    let blocker = bundle.friend_file("peer").with_extension("json.tmp");
    std::fs::create_dir(&blocker).unwrap();
    assert!(follow(&bundle.files, &new.did, &carried).is_err());
    assert!(bundle.holds(&old.did));
    std::fs::remove_dir(&blocker).unwrap();
    assert!(follow(&bundle.files, &new.did, &carried).unwrap().is_some());
    assert!(bundle.holds(&new.did));
}

#[cfg(unix)]
#[test]
fn a_private_peers_file_stays_private() {
    use std::os::unix::fs::PermissionsExt;
    let [old, new] = ids();
    let bundle = Bundle::new(&old.did, "family");
    let file = bundle.files.peers_file.clone().unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let carried = json!([KeyHandoff::sign(&old, &new, &at(0))]);
    follow(&bundle.files, &new.did, &carried).unwrap();
    let mode = std::fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

/// Over HTTP: the first message after the change already arrives as the peer the daemon trusts.
#[test]
fn the_first_message_from_a_changed_key_arrives_as_the_known_peer() {
    let [me, old, new] = ids();
    let bundle = Bundle::new(&old.did, "family");
    let (host, connector) = MockHost::new("token", Limits::default(), true);
    let mut cfg = A2AConfig::new("me", "127.0.0.1:0", "http://127.0.0.1:1");
    cfg.peers = load_peers_file(bundle.files.peers_file.as_ref().unwrap()).unwrap();
    cfg.peer_files = Some(bundle.files.clone());
    let seen = Arc::new(MemorySeenLedger::default());
    let sense = A2ASense::start(
        cfg,
        "token",
        me.clone(),
        seen,
        None,
        Arc::new(connector),
        Arc::new(NullSink),
    )
    .unwrap();
    assert!(sense.client().wait_connected(Duration::from_secs(5)));
    let sealed = seal_envelope(
        &json!({"fromAgentId": new.did, "text": "same me", "issuedAtMs": now_ms(),
            "keyHandoffs": [KeyHandoff::sign(&old, &new, &at(0))]}),
        FriendsKind::Message,
        &new,
        &me.did,
        &me.x25519_public,
    )
    .unwrap();
    let rpc = json!({"jsonrpc": "2.0", "id": 1, "method": "message/send", "params": {"message": {
        "kind": "message", "role": "ROLE_USER", "parts": [{"kind": "data", "data": sealed}]}}});
    let url = format!("http://{}/", sense.local_addr().unwrap());
    assert_eq!(
        ureq::post(&url)
            .send_string(&rpc.to_string())
            .unwrap()
            .status(),
        200
    );
    let Some(Frame::Request { params, .. }) =
        host.recv_method(method::INBOUND, Duration::from_secs(5))
    else {
        panic!("the message should reach the host");
    };
    assert_eq!(params["sender_external_id"], new.did);
    assert_eq!(params["transport_meta"]["peer"], true);
    assert!(params["transport_meta"].get("keyHandoffs").is_none());
    assert!(bundle.holds(&new.did));
    assert!(sense.handler().knows(&new.did) && !sense.handler().knows(&old.did));
    sense.stop();
    drop(bundle.dir);
}

#[test]
fn an_agents_own_handoffs_stay_in_order_when_its_clock_goes_back() {
    let [first, second, third] = ids();
    let own = tempfile::tempdir().unwrap();
    assert_eq!(own_handoffs(own.path()), Ok(Vec::new()));
    let now = now_ms();
    keep_own_handoff(own.path(), &first, &second, now).unwrap();
    keep_own_handoff(own.path(), &second, &third, now - 60_000).unwrap();
    let carried = json!(own_handoffs(own.path()).unwrap());
    let peer = Bundle::new(&first.did, "family");
    let moved = follow(&peer.files, &third.did, &carried).unwrap();
    assert_eq!(moved, Some(first.did.clone()));

    // A damaged file is reported and never written over.
    let file = own.path().join("a2a/key-handoffs.json");
    std::fs::write(&file, "{").unwrap();
    assert!(own_handoffs(own.path()).is_err());
    assert!(keep_own_handoff(own.path(), &third, &first, now).is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{");
}

/// Two v2 agents over HTTP: one changed its key, and its next message reaches the other as itself.
#[test]
fn a_message_sent_after_a_key_change_brings_the_handoff() {
    let [them, old, new] = ids();
    let bundle = Bundle::new(&old.did, "family");
    let start = |cfg: A2AConfig, id: &A2AIdentity| {
        let (host, connector) = MockHost::new("token", Limits::default(), true);
        let seen = Arc::new(MemorySeenLedger::default());
        let sense = A2ASense::start(
            cfg,
            "token",
            id.clone(),
            seen,
            None,
            Arc::new(connector),
            Arc::new(NullSink),
        )
        .unwrap();
        assert!(sense.client().wait_connected(Duration::from_secs(5)));
        (host, sense)
    };
    let mut cfg = A2AConfig::new("them", "127.0.0.1:0", "http://127.0.0.1:1");
    cfg.peer_files = Some(bundle.files.clone());
    let (their_host, theirs) = start(cfg, &them);

    let mut cfg = A2AConfig::new("me", "127.0.0.1:0", "http://127.0.0.1:1");
    cfg.allow_loopback_http = true;
    cfg.own_handoffs = vec![KeyHandoff::sign(&old, &new, &at(0))];
    cfg.peers.insert(
        them.did.clone(),
        PeerEndpoint {
            peer_did: them.did.clone(),
            direct_url: Some(format!("http://{}/", theirs.local_addr().unwrap())),
            relay_handle: None,
            relay_send_credential: None,
        },
    );
    let (_my_host, mine) = start(cfg, &new);
    mine.handler()
        .outbound(crate::delivery::message(&them.did, "k1"))
        .unwrap();
    let Some(Frame::Request { params, .. }) =
        their_host.recv_method(method::INBOUND, Duration::from_secs(5))
    else {
        panic!("the message should reach the host");
    };
    assert_eq!(params["sender_external_id"], new.did);
    assert!(bundle.holds(&new.did));
    mine.stop();
    theirs.stop();
}
