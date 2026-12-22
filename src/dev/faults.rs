//! Page fault counts, as the kernel keeps them.
//!
//! The first touch of a page of memory is a fault, and the kernel supplies and
//! zeroes the page then. That makes the count a measure of how much memory a
//! piece of code touches for the first time, and unlike a timing it hardly moves
//! from run to run.

/// Faults this thread has taken that needed no disk read.
pub(crate) fn this_thread() -> u64 {
    stat_field("/proc/thread-self/stat", 7)
}

/// The same count over every child process waited for so far.
pub(crate) fn waited_children() -> u64 {
    stat_field("/proc/self/stat", 8)
}

/// A field of a stat file, counted from the one after the command name. The name
/// is in parentheses and may itself hold spaces and parentheses.
fn stat_field(path: &str, index: usize) -> u64 {
    let stat = std::fs::read_to_string(path).expect("read stat");
    let (_, fields) = stat.rsplit_once(')').expect("command name");
    fields
        .split_whitespace()
        .nth(index)
        .and_then(|f| f.parse().ok())
        .expect("fault count")
}
