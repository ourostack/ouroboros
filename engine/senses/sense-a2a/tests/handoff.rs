use ouro_sense_sdk::testing::MockHost;
use ouro_sense_sdk::{
    Frame, Limits, NullSink, RpcError, SenseHandler, code, current_did, method, now_ms, past_dids,
};
use sense_a2a::crypto::{
    A2AIdentity, FriendsKind, SealedEnvelope, format_iso8601_utc_ms, open_sealed_envelope,
    seal_envelope,
};
use sense_a2a::handoff::{KeyHandoff, PeerFiles, follow, keep_own_handoff, own_handoffs};
use sense_a2a::seen::MemorySeenLedger;
use sense_a2a::{A2AConfig, A2ASense, load_peers_file};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub(crate) struct Bundle {
    dir: tempfile::TempDir,
    pub(crate) files: PeerFiles,
}

impl Bundle {
    /// A bundle whose friend record and peers file know a peer as `did`, at `trust`.
    pub(crate) fn new(did: &str, trust: &str) -> Self {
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

    /// A folder in the way of the record's temporary copy, so the record can't be written.
    pub(crate) fn block(&self) -> PathBuf {
        let tmp = format!("{}.tmp", std::process::id());
        let blocker = self.friend_file("peer").with_extension(tmp);
        std::fs::create_dir(&blocker).unwrap();
        blocker
    }

    fn record(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.friend_file("peer")).unwrap()).unwrap()
    }

    pub(crate) fn holds(&self, did: &str) -> bool {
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

/// Another copy of the agent noted something about the peer meanwhile, and git kept both records.
#[test]
fn a_followed_key_change_outlives_a_merge_with_another_copy() {
    let [old, new] = ids();
    let bundle = Bundle::new(&old.did, "friend");
    let mut base = bundle.record();
    base["recordIncarnation"] = json!("one");
    base["recordGeneration"] = json!(0);
    base["kind"] = json!("agent");
    base["_sync"] = json!({"v": 1, "uses": {}, "versions": {},
        "copies": {"base": {"writes": 0, "tokens": 0, "familiarity": 0}}});
    let mut other = base.clone();
    other["recordGeneration"] = json!(1);
    other["_sync"]["copies"]["b"] = json!({"writes": 1, "tokens": 5, "familiarity": 0});
    let file = bundle.friend_file("peer");
    std::fs::write(&file, format!("{base}\n")).unwrap();
    let carried = json!([KeyHandoff::sign(&old, &new, &at(0))]);
    assert!(follow(&bundle.files, &new.did, &carried).unwrap().is_some());

    let here = std::fs::read_to_string(&file).unwrap();
    assert_eq!(here.lines().count(), 1, "git keeps whole lines: {here}");
    let merged = ouro_core::friend_files::read_friend(&format!("{here}{other}\n"), "peer").unwrap();
    let ids = merged["externalIds"].as_array().unwrap();
    assert_eq!(ids.len(), 1, "{merged}");
    assert_eq!(ids[0]["externalId"], new.did);
    assert_eq!(merged["trustLevel"], "friend");
    assert_eq!(merged["retiredDids"][&old.did], new.did);

    // And one that arrives while the file still holds both records.
    std::fs::write(&file, format!("{base}\n{other}\n")).unwrap();
    assert!(follow(&bundle.files, &new.did, &carried).unwrap().is_some());
    let text = std::fs::read_to_string(&file).unwrap();
    let merged = ouro_core::friend_files::read_friend(&text, "peer").unwrap();
    let ids = merged["externalIds"].as_array().unwrap();
    assert_eq!(ids.len(), 1, "{text}");
    assert_eq!(ids[0]["externalId"], new.did);
    assert_eq!(merged["trustLevel"], "friend");
    assert_eq!(merged["retiredDids"][&old.did], new.did);
    assert_eq!(follow(&bundle.files, &new.did, &carried), Ok(None));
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
    let why = why.to_string();
    assert!(why.contains("`again` already holds the new DID"), "{why}");
    assert!(linked.holds(&old.did));
}

#[test]
fn a_failed_move_is_finished_by_the_next_message() {
    let [old, new] = ids();
    let carried = json!([KeyHandoff::sign(&old, &new, &at(0))]);
    let bundle = Bundle::new(&old.did, "friend");
    let blocker = bundle.block();
    assert!(follow(&bundle.files, &new.did, &carried).is_err());
    assert!(bundle.holds(&old.did));
    std::fs::remove_dir(&blocker).unwrap();
    assert!(follow(&bundle.files, &new.did, &carried).unwrap().is_some());
    assert!(bundle.holds(&new.did));
}

#[test]
fn an_old_did_listed_beside_the_new_one_is_dropped() {
    let [old, new] = ids();
    let bundle = Bundle::new(&old.did, "family");
    let file = bundle.files.peers_file.clone().unwrap();
    let peer = |did: &str| json!({"did": did, "url": "http://127.0.0.1:1"});
    let both = json!({"peers": [peer(&old.did), peer(&new.did)]});
    std::fs::write(&file, both.to_string()).unwrap();
    let carried = json!([KeyHandoff::sign(&old, &new, &at(0))]);
    follow(&bundle.files, &new.did, &carried).unwrap();
    let listed = load_peers_file(&file).unwrap();
    assert_eq!(listed.keys().collect::<Vec<_>>(), [&new.did]);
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

/// A running agent with the key `id` and the replay ledger `seen`, and the daemon it talks to.
fn start(cfg: A2AConfig, id: &A2AIdentity, seen: &Arc<MemorySeenLedger>) -> (MockHost, A2ASense) {
    let (host, connector) = MockHost::new("token", Limits::default(), true);
    let sense = A2ASense::start(
        cfg,
        "token",
        id.clone(),
        Arc::clone(seen) as _,
        None,
        Arc::new(connector),
        Arc::new(NullSink),
    )
    .unwrap();
    assert!(sense.client().wait_connected(Duration::from_secs(5)));
    (host, sense)
}

fn config() -> A2AConfig {
    A2AConfig::new("agent", "127.0.0.1:0", "http://127.0.0.1:1")
}

/// An agent that knows a trusted peer as `did` at `url`, by the records in `bundle`.
fn knowing(bundle: &Bundle, did: &str, url: &str) -> A2AConfig {
    let mut cfg = config();
    cfg.peer_files = Some(bundle.files.clone());
    let peer = crate::delivery::endpoint(did, Some(url));
    cfg.peers.insert(did.into(), peer);
    cfg
}

/// An address that refuses connections now and is still free to listen on later. Systems hand out
/// ports from 32768 (Linux) or 49152 (macOS, Windows) up, so no other test or outgoing connection
/// is given this one meanwhile, as it could be one freed after asking for port 0. Each process
/// starts looking at its own place, as two checkouts can run this at once.
fn quiet_addr() -> String {
    let start = std::process::id() % 10_000;
    let mut addrs = (0..10_000).map(|i| format!("127.0.0.1:{}", 20_000 + (start + i) % 10_000));
    let free = |addr: &String| std::net::TcpListener::bind(addr).is_ok();
    addrs.find(free).unwrap()
}

fn url_of(sense: &A2ASense) -> String {
    format!("http://{}/", sense.local_addr().unwrap())
}

fn send(from: &A2ASense, did: &str, key: &str) -> Result<(), RpcError> {
    let sent = from.handler().outbound(crate::delivery::message(did, key));
    sent.map(|_| ())
}

/// The senders of the messages that reached the daemon, `count` of them and no more.
fn arrived(host: &MockHost, count: usize) -> Vec<String> {
    let next = |wait| host.recv_method(method::INBOUND, wait);
    let senders = (0..count).map(|_| match next(Duration::from_secs(5)) {
        Some(Frame::Request { params, .. }) => params["sender_external_id"].to_string(),
        other => panic!("the message should reach the host, not {other:?}"),
    });
    let senders = senders.collect();
    assert!(next(Duration::from_millis(300)).is_none(), "one too many");
    senders
}

/// A running agent that trusts one peer, for a test that runs the peer as a real process.
#[cfg(target_os = "linux")]
pub(crate) struct Friend {
    pub(crate) did: String,
    pub(crate) url: String,
    bundle: Bundle,
    sense: Option<A2ASense>,
    _host: MockHost,
}

#[cfg(target_os = "linux")]
impl Friend {
    pub(crate) fn of(did: &str) -> Self {
        let [me] = ids();
        let bundle = Bundle::new(did, "family");
        let cfg = knowing(&bundle, did, "http://127.0.0.1:1");
        let (_host, sense) = start(cfg, &me, &Arc::default());
        Self {
            did: me.did.clone(),
            url: url_of(&sense),
            bundle,
            sense: Some(sense),
            _host,
        }
    }

    pub(crate) fn knows_only(&self, did: &str) -> bool {
        self.bundle.holds(did)
    }
}

#[cfg(target_os = "linux")]
impl Drop for Friend {
    fn drop(&mut self) {
        if let Some(sense) = self.sense.take() {
            sense.stop();
        }
    }
}

/// Two v2 agents over HTTP: one changed its key, and its next message reaches the other as itself.
#[test]
fn a_message_sent_after_a_key_change_brings_the_handoff() {
    let [them, old, new] = ids();
    let bundle = Bundle::new(&old.did, "family");
    let mut cfg = config();
    cfg.peer_files = Some(bundle.files.clone());
    let (their_host, theirs) = start(cfg, &them, &Arc::default());

    let mut cfg = knowing(
        &Bundle::new(&them.did, "family"),
        &them.did,
        &url_of(&theirs),
    );
    cfg.own_handoffs = vec![KeyHandoff::sign(&old, &new, &at(0))];
    let (_my_host, mine) = start(cfg, &new, &Arc::default());
    send(&mine, &them.did, "k1").unwrap();
    assert_eq!(arrived(&their_host, 1), [json!(new.did).to_string()]);
    assert!(bundle.holds(&new.did));
    mine.stop();
    theirs.stop();
}

/// The peer is off when the key changes. It hears once it's back, though the changed agent has
/// started again since and neither has written, and no turn starts for it.
#[test]
fn a_peer_that_was_off_hears_of_the_change_when_it_is_back() {
    let [them, old, new] = ids();
    let theirs = quiet_addr();
    let mine = Bundle::new(&them.did, "family");
    let changed = || {
        let mut cfg = knowing(&mine, &them.did, &format!("http://{theirs}/"));
        cfg.own_handoffs = vec![KeyHandoff::sign(&old, &new, &at(0))];
        cfg.tell_again = Duration::from_millis(20);
        start(cfg, &new, &Arc::default())
    };
    changed().1.stop();
    let (_host, changed) = changed();

    let bundle = Bundle::new(&old.did, "family");
    let mut cfg = knowing(&bundle, &old.did, "http://127.0.0.1:1");
    cfg.listen = theirs;
    let (their_host, peer) = start(cfg, &them, &Arc::default());
    crate::relay::until("the peer follows", || bundle.holds(&new.did));
    assert!(peer.handler().knows(&new.did));
    arrived(&their_host, 0);
    changed.stop();
    peer.stop();
}

/// A peer on an older version refuses what it can't read. It is told again, less and less often,
/// until it takes it.
#[test]
fn a_peer_is_told_again_less_and_less_often_until_it_takes_it() {
    let [them, old, new] = ids();
    let error = json!({"code": -32001, "message": "empty_message"});
    let no = json!({"jsonrpc": "2.0", "id": "$ID", "error": error}).to_string();
    let no = no.replace(r#""$ID""#, "$ID");
    let yes = r#"{"jsonrpc":"2.0","id":$ID,"result":{"status":{"state":"submitted"}}}"#;
    let script = vec![
        (400, &*no),
        (400, &*no),
        (400, &*no),
        (200, yes),
        (200, yes),
    ];
    let (url, asked) = crate::delivery::peer(script);
    let mut cfg = knowing(&Bundle::new(&them.did, "family"), &them.did, &url);
    cfg.own_handoffs = vec![KeyHandoff::sign(&old, &new, &at(0))];
    cfg.tell_again = Duration::from_millis(100);
    let started = std::time::Instant::now();
    let (_host, changed) = start(cfg, &new, &Arc::default());
    crate::relay::until("taken", || asked.lock().unwrap().len() == 4);
    // 100, 200 and 400 ms between the four.
    assert!(started.elapsed() >= Duration::from_millis(700));
    std::thread::sleep(Duration::from_millis(900));
    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 4);
    assert_ne!(
        asked[0]["id"], asked[1]["id"],
        "a relay could check a guess"
    );
    changed.stop();
}

/// A paused agent tells nobody until it is resumed.
#[test]
fn a_paused_agent_waits_to_tell_its_peers() {
    let [them, old, new] = ids();
    let (url, asked) = crate::delivery::peer(vec![]);
    let mut cfg = knowing(&Bundle::new(&them.did, "family"), &them.did, &url);
    cfg.own_handoffs = vec![KeyHandoff::sign(&old, &new, &at(0))];
    cfg.tell_again = Duration::from_millis(100);
    let (_host, changed) = start(cfg, &new, &Arc::default());
    changed.handler().pause(true);
    // One may have been on its way.
    std::thread::sleep(Duration::from_millis(50));
    let before = asked.lock().unwrap().len();
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(asked.lock().unwrap().len(), before);
    changed.handler().pause(false);
    crate::relay::until("told", || asked.lock().unwrap().len() > before);
    changed.stop();
}

/// The peer speaks first, two changes behind, and then goes on using the DID it knew.
#[test]
fn a_peer_that_speaks_first_or_uses_the_old_did_is_heard() {
    let [me, first, second, third] = ids();
    let mut cfg = config();
    cfg.own_handoffs = vec![
        KeyHandoff::sign(&first, &second, &at(0)),
        KeyHandoff::sign(&second, &third, &at(1)),
    ];
    // Only the newest key is left, so what arrives was sealed to it.
    let (their_host, changed) = start(cfg, &third, &Arc::default());
    let bundle = Bundle::new(&first.did, "family");
    let cfg = knowing(&bundle, &first.did, &url_of(&changed));
    let (_host, mine) = start(cfg, &me, &Arc::default());

    send(&mine, &first.did, "k1").unwrap();
    arrived(&their_host, 1);
    assert!(bundle.holds(&third.did));
    assert!(mine.handler().knows(&third.did) && !mine.handler().knows(&first.did));
    let peers = load_peers_file(bundle.files.peers_file.as_ref().unwrap()).unwrap();
    assert_eq!(peers.keys().collect::<Vec<_>>(), [&third.did]);

    // A message, and the answer to a turn that began before the change.
    send(&mine, &first.did, "k2").unwrap();
    send(&mine, &first.did, "out:k3").unwrap();
    arrived(&their_host, 2);
    mine.stop();
    changed.stop();
}

/// The changed agent took the message under its old key and its answer was lost. The sender starts
/// again and tries again, which leads it to the new key.
#[test]
fn a_message_taken_before_the_change_is_not_taken_again_after_it() {
    let [me, old, new] = ids();
    let bundle = Bundle::new(&old.did, "family");
    let seen = Arc::default();
    let (their_host, before) = start(config(), &old, &seen);
    let (_host, mine) = start(
        knowing(&bundle, &old.did, &url_of(&before)),
        &me,
        &Arc::default(),
    );
    send(&mine, &old.did, "k1").unwrap();
    arrived(&their_host, 1);
    mine.stop();
    before.stop();

    let mut cfg = config();
    cfg.own_handoffs = vec![KeyHandoff::sign(&old, &new, &at(0))];
    let (their_host, after) = start(cfg, &new, &seen);
    let (_host, mine) = start(
        knowing(&bundle, &old.did, &url_of(&after)),
        &me,
        &Arc::default(),
    );
    send(&mine, &old.did, "k1").unwrap();
    assert!(bundle.holds(&new.did));
    arrived(&their_host, 0);
    send(&mine, &old.did, "k2").unwrap();
    arrived(&their_host, 1);
    mine.stop();
    after.stop();
}

/// The other way round: the changed agent sent it under its old key, and tries again under the new.
#[test]
fn a_message_sent_before_the_change_is_not_taken_again_after_it() {
    let [them, old, new] = ids();
    let bundle = Bundle::new(&old.did, "family");
    let (their_host, theirs) = {
        let cfg = knowing(&bundle, &old.did, "http://127.0.0.1:1");
        start(cfg, &them, &Arc::default())
    };
    let mine = Bundle::new(&them.did, "family");
    let cfg = || knowing(&mine, &them.did, &url_of(&theirs));
    let (_host, before) = start(cfg(), &old, &Arc::default());
    send(&before, &them.did, "k1").unwrap();
    arrived(&their_host, 1);
    before.stop();

    let mut changed = cfg();
    changed.own_handoffs = vec![KeyHandoff::sign(&old, &new, &at(0))];
    let (_host, after) = start(changed, &new, &Arc::default());
    send(&after, &them.did, "k1").unwrap();
    assert!(bundle.holds(&new.did));
    arrived(&their_host, 0);
    send(&after, &them.did, "k2").unwrap();
    arrived(&their_host, 1);
    after.stop();
    theirs.stop();
}

/// Someone else answers at the peer's address, with a refusal of its own making.
#[test]
fn an_impostors_refusal_moves_nothing_and_is_sent_nothing_more() {
    let [me, old, new, thief, friend, friend_now] = ids();
    let mut forged = KeyHandoff::sign(&thief, &new, &at(0));
    forged.old_did = old.did.clone();
    let mut renamed = KeyHandoff::sign(&old, &new, &at(0));
    renamed.new_did = thief.did.clone();
    let others = KeyHandoff::sign(&friend, &friend_now, &at(0));
    let own = KeyHandoff::sign(&friend, &thief, &at(0));
    let nothing = json!("no list");
    let said = [
        json!([forged]),
        json!([renamed]),
        json!([own]),
        json!([others]),
        nothing,
    ];
    for (n, handoffs) in said.into_iter().enumerate() {
        let refusal = refusal(&handoffs);
        let (url, asked) = crate::delivery::peer(vec![(401, &refusal), (401, &refusal)]);
        let bundle = Bundle::new(&old.did, "family");
        // Another trusted peer, whose real change the impostor passes on.
        if n == 3 {
            bundle.friend("other", &friend.did, "family");
        }
        let (_host, mine) = start(knowing(&bundle, &old.did, &url), &me, &Arc::default());
        let why = send(&mine, &old.did, "k1").unwrap_err();
        assert_eq!(why.code, code::TERMINAL, "{handoffs}: {}", why.message);
        assert!(bundle.holds(&old.did), "{handoffs}");
        assert!(mine.handler().knows(&old.did));
        assert_eq!(asked.lock().unwrap().len(), 1, "{handoffs}");
        mine.stop();
    }
    // A peer below Friend is not followed either, whatever it signed.
    let signed = refusal(&json!([KeyHandoff::sign(&old, &new, &at(0))]));
    let (url, asked) = crate::delivery::peer(vec![(401, &signed)]);
    let bundle = Bundle::new(&old.did, "acquaintance");
    let (_host, mine) = start(knowing(&bundle, &old.did, &url), &me, &Arc::default());
    assert!(send(&mine, &old.did, "k1").is_err());
    assert!(bundle.holds(&old.did));
    assert_eq!(asked.lock().unwrap().len(), 1);
    mine.stop();
}

/// What a changed agent answers a message it can't open.
fn refusal(handoffs: &Value) -> String {
    let error = json!({"code": -32001, "message": "unseal_failed",
        "data": {"keyHandoffs": handoffs}});
    let id = json!({"jsonrpc": "2.0", "id": "$ID", "error": error}).to_string();
    id.replace(r#""$ID""#, "$ID")
}

/// Refused again under the new key, the sender stops, and only the new key could open the second.
#[test]
fn a_message_is_sent_to_the_new_key_only_once_and_never_again_to_the_old() {
    let [me, old, new, newer] = ids();
    let one = KeyHandoff::sign(&old, &new, &at(0));
    let two = KeyHandoff::sign(&new, &newer, &at(1));
    let first = refusal(&json!([one]));
    let second = refusal(&json!([one, two]));
    let (url, asked) = crate::delivery::peer(vec![(401, &first), (401, &second)]);
    let bundle = Bundle::new(&old.did, "friend");
    let (_host, mine) = start(knowing(&bundle, &old.did, &url), &me, &Arc::default());
    assert!(send(&mine, &old.did, "k1").is_err());
    let asked = asked.lock().unwrap();
    let opens = |n: usize, id: &A2AIdentity| {
        let sealed = crate::delivery::sealed_in(&asked[n]).clone();
        let sealed: SealedEnvelope = serde_json::from_value(sealed).unwrap();
        open_sealed_envelope(&sealed, id).is_ok()
    };
    assert_eq!(asked.len(), 2);
    assert!(opens(0, &old) && opens(1, &new) && !opens(1, &old));
    mine.stop();
}

/// Someone has the peer's old key. Once the real change was followed, that key counts for nothing.
#[test]
fn a_stolen_old_key_moves_nothing_after_the_real_change_was_followed() {
    let [me, old, new, thief] = ids();
    let bundle = Bundle::new(&old.did, "family");
    let real = KeyHandoff::sign(&old, &new, &at(0));
    let theirs = KeyHandoff::sign(&old, &thief, &at(1));
    follow(&bundle.files, &new.did, &json!([real])).unwrap();
    for carried in [json!([theirs]), json!([real, theirs])] {
        assert_eq!(follow(&bundle.files, &thief.did, &carried), Ok(None));
        assert!(bundle.holds(&new.did));
    }
    let friends = bundle.files.bundle.join("friends");
    assert_eq!(current_did(&friends, &old.did), Some(new.did.clone()));
    assert_eq!(past_dids(&friends, &new.did), vec![old.did.clone()]);

    // Nor does the sense vouch for a message the old key signs.
    let mut cfg = knowing(&bundle, &new.did, "http://127.0.0.1:1");
    cfg.own_handoffs = vec![];
    let (host, mine) = start(cfg, &me, &Arc::default());
    let to_me = knowing(&Bundle::new(&me.did, "family"), &me.did, &url_of(&mine));
    let (_thiefs_host, stolen) = start(to_me, &old, &Arc::default());
    send(&stolen, &me.did, "k1").unwrap();
    let Some(Frame::Request { params, .. }) =
        host.recv_method(method::INBOUND, Duration::from_secs(5))
    else {
        panic!("the daemon judges it");
    };
    assert_eq!(params["sender_external_id"], old.did);
    assert!(params["transport_meta"].get("peer").is_none());
    stolen.stop();
    mine.stop();
}

/// Signatures can't tell which of two changes is real, so the first one heard wins. The way back
/// is the one in docs/a2a-relay.md: put the real DID in place of the thief's in both files.
#[test]
fn a_thief_heard_first_is_followed_until_the_owner_puts_the_real_did_back() {
    let [old, new, thief] = ids();
    let bundle = Bundle::new(&old.did, "family");
    let real = json!([KeyHandoff::sign(&old, &new, &at(0))]);
    let theirs = json!([KeyHandoff::sign(&old, &thief, &at(1))]);
    assert!(
        follow(&bundle.files, &thief.did, &theirs)
            .unwrap()
            .is_some()
    );
    assert_eq!(follow(&bundle.files, &new.did, &real), Ok(None));
    assert!(bundle.holds(&thief.did));

    let peers = bundle.files.peers_file.clone().unwrap();
    for file in [bundle.friend_file("peer"), peers.clone()] {
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, text.replace(&thief.did, &new.did)).unwrap();
    }
    assert_eq!(follow(&bundle.files, &thief.did, &theirs), Ok(None));
    assert!(bundle.holds(&new.did));
    assert!(load_peers_file(&peers).unwrap().contains_key(&new.did));
    let friends = bundle.files.bundle.join("friends");
    assert_eq!(current_did(&friends, &old.did), Some(new.did.clone()));
}

/// A record someone edited by hand still answers, and never with a DID nobody is known by.
#[test]
fn a_retired_did_leads_only_to_one_a_record_holds() {
    let dir = tempfile::tempdir().unwrap();
    let write = |record: Value| {
        std::fs::write(dir.path().join("peer.json"), record.to_string()).unwrap();
    };
    std::fs::write(dir.path().join("notes.txt"), "not a record").unwrap();
    std::fs::write(dir.path().join("broken.json"), "{").unwrap();
    let ids = json!([{"provider": "a2a", "externalId": "c"}]);
    write(json!({"externalIds": ids, "retiredDids": {"a": "b", "b": "c"}}));
    assert_eq!(current_did(dir.path(), "a").as_deref(), Some("c"));
    assert_eq!(past_dids(dir.path(), "c"), ["b", "a"]);
    assert_eq!(current_did(dir.path(), "c"), None);
    // Round in a circle, to a DID no record holds, and from one in use.
    write(json!({"externalIds": ids, "retiredDids": {"a": "b", "b": "a", "x": "y", "c": "x"}}));
    for did in ["a", "b", "x", "c"] {
        assert_eq!(current_did(dir.path(), did), None, "{did}");
    }
    assert_eq!(past_dids(dir.path(), "a"), ["b", "a"]);
}
