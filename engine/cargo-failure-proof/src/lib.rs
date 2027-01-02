#[test]
fn passing_control() {
    assert_eq!(2 + 2, 4);
}

#[test]
fn deliberate_failure() {
    panic!("deliberately failing disposable Cargo proof");
}
