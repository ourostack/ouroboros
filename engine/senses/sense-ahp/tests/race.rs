#[path = "../../../probe_race.rs"]
mod probe;
use ouro_sense_sdk::testing::MockHost;
use ouro_sense_sdk::{Limits, NullSink};
use sense_ahp::{AhpSense, AhpSenseConfig};
use std::sync::Arc;
use std::time::Duration;

#[test]
#[ignore = "race"]
fn race() {
    let up: Vec<_> = (0..4).map(|_| {
        let (host, connector) = MockHost::new("tok", Limits::default(), true);
        let cfg = AhpSenseConfig::new("tok", "127.0.0.1:0".parse().unwrap());
        (AhpSense::start(cfg, Arc::new(connector), Arc::new(NullSink)).unwrap(), host)
    }).collect();
    let at: Vec<_> = up.iter().map(|(s, _)| (s.local_addr(), String::new())).collect();
    probe::pings("ahp", &at, "/", Duration::from_millis(10));
}
