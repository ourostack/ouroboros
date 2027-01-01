//! The wait every crate's tests share, `engine/test-support/patience.rs`.

use crate::patience::{look_for, until_some};
use std::time::Duration;

#[test]
fn what_happened_while_the_machine_stalled_past_the_limit_still_counts() {
    let mut looks = 0;
    let found = look_for(Duration::from_millis(30), || {
        looks += 1;
        // The first look takes longer than the whole limit, as on a stalled machine.
        if looks == 1 {
            std::thread::sleep(Duration::from_millis(60));
            return None;
        }
        Some("it happened")
    });
    assert_eq!(found, Some("it happened"));
}

#[test]
fn what_never_happens_ends_the_wait() {
    assert_eq!(look_for(Duration::from_millis(30), || None::<()>), None);
}

#[test]
fn a_wait_hands_back_what_it_found() {
    let mut looks = 0;
    let third = until_some("the third look", || {
        looks += 1;
        (looks == 3).then_some(looks)
    });
    assert_eq!(third, 3);
}
