//! The tokio comparison engine of the fan-out lab, apart from the workspace so
//! that no wavey-rt crate, test or lock file contains tokio.
//!
//! ```sh
//! cargo run --release --manifest-path tools/fanout-tokio/Cargo.toml -- server-tokio [flags...]
//! ```
//!
//! The flags are those of `fanout_bench`'s servers, and so is the JSON line it
//! prints; `contrib-tx` and `aud-rx` come from `fanout_bench` itself.
//! `cargo test` here also runs the tests of the included file.

#[allow(dead_code)]
#[path = "../../../wavey-rt-mio/examples/fanout_bench.rs"]
mod fanout_bench;
mod server_tokio;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) != Some("server-tokio") {
        eprintln!("usage: fanout-tokio server-tokio [flags...]");
        std::process::exit(2);
    }
    println!("{}", server_tokio::run_server_tokio(&args[2..]));
}
