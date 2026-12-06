//! Printing that does not fall over when the reader goes away.
//!
//! `LanAudio devices | head` is a normal thing to type, and on Windows the pipe
//! is closed as soon as `head` has had its lines. `println!` treats the failed
//! write as a panic, which would print a backtrace at the user for no reason at
//! all. These two macros write the same text and ignore a closed pipe.

/// Write a line to standard output, ignoring a pipe that has been closed.
#[macro_export]
macro_rules! say {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout().lock(), $($arg)*);
    }};
}

/// Write to standard output without a newline, ignoring a closed pipe.
#[macro_export]
macro_rules! say_raw {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = write!(std::io::stdout().lock(), $($arg)*);
    }};
}

#[cfg(test)]
mod tests {
    #[test]
    fn saying_something_when_nobody_listens_is_not_a_panic() {
        // A closed pipe cannot be built in a unit test, but the macros are
        // written so that the write's result is dropped; this at least runs
        // both of them.
        crate::say!("hello {}", 1);
        crate::say_raw!("{}", "raw");
        crate::say!();
    }
}
