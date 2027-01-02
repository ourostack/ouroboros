//! Proprioception: the agent's sense of its own body. Which of its sessions and turns are
//! running and how to reach one (the now board, steering), and the heartbeat's body sense of
//! what is waiting, failing or due (`inner`).

pub(crate) mod applies;
pub(crate) mod askers;
pub(crate) mod card_words;
pub mod inner;
pub(crate) mod lessons;
pub(crate) mod limits;
pub(crate) mod moments;
pub mod now_board;
pub(crate) mod open_things;
pub(crate) mod peer_board;
pub(crate) mod receipts;
pub(crate) mod related;
pub(crate) mod room_left;
pub(crate) mod shown;
pub mod steering;
