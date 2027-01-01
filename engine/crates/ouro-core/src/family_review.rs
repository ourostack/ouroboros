//! Where the turn started for a request left for Family stands.

/// Worked out once, so the board, the list and the requester's receipt say the same.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReviewTurn {
    /// Due, running, or going on after an answer.
    #[default]
    Ahead,
    /// Stopped at a call that needs a person's yes, or owed a turn with what came of asking.
    NeedsYes,
    /// Left on another machine. This copy of the store can't tell what came of it there.
    Elsewhere,
    /// Cancelled before it ever ran.
    Cancelled,
    /// Over, with nothing recorded.
    Ended,
}

impl ReviewTurn {
    /// What `family_request {}` says of it.
    pub fn state(self) -> &'static str {
        match self {
            Self::Ahead => "its own turn is due or running",
            Self::NeedsYes => "its own turn waits for a person's yes",
            Self::Elsewhere => "left on another machine, which may have settled it since",
            Self::Cancelled => "its own turn was cancelled before it ran",
            Self::Ended => "its own turn ended without settling it",
        }
    }
}
