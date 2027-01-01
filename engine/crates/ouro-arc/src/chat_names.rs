//! [`ouro_core::chat_names`] in SQL, for what an older version kept under either name.

/// The other name of the chat that the SQL expression `$chat` names; NULL for one with a single
/// name.
#[macro_export]
macro_rules! other_chat_sql {
    ($chat:literal) => {
        concat!(
            "CASE WHEN substr(",
            $chat,
            ", 1, 6) = 'any;-;' THEN 'iMessage' || substr(",
            $chat,
            ", 4) WHEN substr(",
            $chat,
            ", 1, 11) = 'iMessage;-;' THEN 'any' || substr(",
            $chat,
            ", 9) END"
        )
    };
}

/// `IN (...)` for a column that names the chat `$chat` does, under either name.
#[macro_export]
macro_rules! in_chat_sql {
    ($chat:literal) => {
        concat!("IN (", $chat, ", ", $crate::other_chat_sql!($chat), ")")
    };
}
