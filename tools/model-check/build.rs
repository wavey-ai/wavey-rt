//! Prepares the library's own source files for loom: the text is the
//! library's, only the names of the synchronisation primitives are changed.
//! A file that no longer looks as expected stops the build.
//!
//! One more change: a plain store to a flag that two threads write becomes
//! a `Release` swap. loom orders two such stores only if one happens before
//! the other, and else lets a load return either, however new the other
//! is, which no machine does (each atomic has one total order of writes)
//! and which it reports as a lost wake-up. A swap takes its place in the
//! total order; its loaded value is not used and synchronises nothing.

use std::path::Path;

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = std::env::var("OUT_DIR").unwrap();
    for (file, changes) in [
        (
            "wavey-rt-mio/src/queue.rs",
            &[
                ("use std::sync::{Arc, Mutex", "use crate::sync::{Arc, Mutex"),
                ("pub const fn new()", "pub fn new()"),
            ][..],
        ),
        (
            "wavey-rt-mio/src/jobs.rs",
            &[
                ("use std::sync::{Arc, Mutex", "use crate::contended::{Arc, Mutex"),
                ("use std::thread::", "use crate::thread::"),
                (
                    "asleep.store(true, Ordering::SeqCst)",
                    "asleep.swap(true, Ordering::Release)",
                ),
                (
                    "asleep.store(false, Ordering::SeqCst)",
                    "asleep.swap(false, Ordering::Release)",
                ),
            ],
        ),
        (
            "wavey-rt/src/wake.rs",
            &[
                (
                    "sleeping.store(true, Ordering::SeqCst)",
                    "sleeping.swap(true, Ordering::Release)",
                ),
                (
                    "sleeping.store(false, Ordering::SeqCst)",
                    "sleeping.swap(false, Ordering::Release)",
                ),
                ("use std::sync::Arc;", "use crate::sync::Arc;"),
                ("use wavey_rt_mio::{queue, Waker};", "use crate::{queue, sync::Waker};"),
            ],
        ),
        (
            "wavey-rt/src/stats_cell.rs",
            // Two words do what twenty do, in far fewer orders.
            &[
                (
                    "use wavey_rt_core::SessionStats;",
                    "use crate::figures::{pack, unpack, SessionStats};",
                ),
                ("const WORDS: usize = 20;", "const WORDS: usize = 2;"),
                (
                    "[const { [const { AtomicU64::new(0) }; WORDS] }; 2]",
                    "Default::default()",
                ),
            ],
        ),
    ] {
        let path = root.join(file);
        println!("cargo::rerun-if-changed={}", path.display());
        let text = std::fs::read_to_string(&path).unwrap();
        // Up to the unit tests (in the statistics up to what turns them into
        // words), and without the file's own documentation (an included file
        // cannot have any).
        let end = match file {
            "wavey-rt/src/stats_cell.rs" => "/// Field by field, with no `..`",
            _ => "#[cfg(test)]\nmod tests {",
        };
        let end = text.find(end).expect(file);
        let mut text: String = text[..end]
            .lines()
            .filter(|l| !l.starts_with("//!"))
            .map(|l| format!("{l}\n"))
            .collect();
        for (from, to) in [("use std::sync::atomic::", "use crate::sync::atomic::")]
            .iter()
            .chain(changes)
        {
            assert_eq!(text.matches(from).count(), 1, "{file}: {from}");
            text = text.replace(from, to);
        }
        let name = Path::new(file).file_name().unwrap();
        std::fs::write(Path::new(&out).join(name), text).unwrap();
    }
}
