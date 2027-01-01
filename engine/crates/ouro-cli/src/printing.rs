//! Printing to a reader that may be gone, as in `ouro-v2 status | head -1`. Only the unread output
//! is lost: the command still finishes, and its exit code is its own.

use std::io::{ErrorKind, Write};

/// Writes `text`. A write that fails for any other reason than a closed pipe panics, as `print!`
/// does.
#[allow(clippy::panic)]
pub fn print(mut to: impl Write, text: &str) {
    if let Err(e) = to.write_all(text.as_bytes()).and_then(|()| to.flush())
        && e.kind() != ErrorKind::BrokenPipe
    {
        panic!("failed to print: {e}");
    }
}

/// `eprintln!`, for a reader that may be gone.
macro_rules! say_err {
    ($($said:tt)*) => {
        $crate::printing::print(std::io::stderr(), &format!("{}\n", format_args!($($said)*)))
    };
}
pub(crate) use say_err;
