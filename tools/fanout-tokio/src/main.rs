//! The tokio comparison engines of the fan-out lab, apart from the workspace so
//! that no wavey-rt crate, test or lock file contains tokio.
//!
//! ```sh
//! cargo run --release --manifest-path tools/fanout-tokio/Cargo.toml -- server-tokio-local [flags...]
//! ```
//!
//! - `server-tokio-local` (Linux): server-mio's shards, waiting on a tokio
//!   runtime each. Against `fanout_bench server-mio` it shows what tokio costs.
//! - `server-tokio`: one task per viewer on the work-stealing runtime.
//! - `server-mio`: `fanout_bench`'s own, from this build. Not for the lab: it
//!   shows that the two programs, not their waits, are alike.
//!
//! The flags are those of `fanout_bench`'s servers, and so is the JSON line it
//! prints; `contrib-tx` and `aud-rx` come from `fanout_bench` itself.
//! `cargo test` here also runs the tests of the included file.

#[allow(dead_code)]
#[path = "../../../wavey-rt-mio/examples/fanout_bench.rs"]
mod fanout_bench;
mod server_tokio;
#[cfg(target_os = "linux")]
mod server_tokio_local;

#[cfg(target_os = "linux")]
fn run_server_tokio_local(args: &[String]) -> String {
    fanout_bench::run_fanout_server(args, false, Some(server_tokio_local::WAIT))
}

#[cfg(not(target_os = "linux"))]
fn run_server_tokio_local(_args: &[String]) -> String {
    eprintln!("server-tokio-local needs Linux (timerfd)");
    std::process::exit(2);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let run = match args.get(1).map(String::as_str) {
        Some("server-tokio-local") => run_server_tokio_local,
        Some("server-tokio") => server_tokio::run_server_tokio,
        Some("server-mio") => fanout_bench::run_server_mio,
        _ => {
            eprintln!("usage: fanout-tokio <server-tokio-local|server-tokio|server-mio> [flags...]");
            std::process::exit(2);
        }
    };
    println!("{}", run(&args[2..]));
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    /// Package -> its versions in a lock file.
    fn locked(lock: &str) -> BTreeMap<&str, BTreeSet<&str>> {
        let mut out = BTreeMap::<_, BTreeSet<_>>::new();
        for p in lock.split("[[package]]").skip(1) {
            let field = |k: &str| p.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix(" = \"")?.strip_suffix('"')).unwrap();
            out.entry(field("name")).or_default().insert(field("version"));
        }
        out
    }

    fn release_profile(manifest: &str) -> Vec<&str> {
        let section = manifest.lines().skip_while(|l| *l != "[profile.release]").take_while(|l| !l.is_empty());
        section.filter(|l| !l.starts_with('#')).collect()
    }

    /// This program is compared with `fanout_bench`, which the workspace
    /// builds: the same versions of what both use, and the same profile.
    /// (After a `cargo update` in the workspace: `cargo update -p NAME
    /// --precise VERSION` here.)
    #[test]
    fn this_crate_is_built_like_the_workspace() {
        let (ours, theirs) = (locked(include_str!("../Cargo.lock")), locked(include_str!("../../../Cargo.lock")));
        assert!(ours.contains_key("wavey-rt-core") && ours.contains_key("aes-gcm-simd"));
        for (name, versions) in &ours {
            // (`windows-*`: tokio's own, never compiled for the lab.)
            if let Some(w) = theirs.get(name).filter(|_| !name.starts_with("windows")) {
                assert!(versions.is_subset(w), "{name}: {versions:?} here, {w:?} in the workspace");
            }
        }
        let (ours, theirs) = (release_profile(include_str!("../Cargo.toml")), release_profile(include_str!("../../../Cargo.toml")));
        assert!(ours.len() > 1 && ours == theirs, "{ours:?} here, {theirs:?} in the workspace");
    }
}
