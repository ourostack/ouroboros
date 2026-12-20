//! The provider contract: stored-history shapes, the rules providers hold requests to, and the
//! live check that sends the shapes to real providers. Shared by `tests/provider_contract.rs`
//! (offline, every `cargo test`) and `examples/provider_contract.rs` (live, daily in CI).

pub mod invariants;
pub mod live;
pub mod shapes;
