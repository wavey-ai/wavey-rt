//! What a [`Runtime`], a [`Listener`], a [`Sender`] and a [`MeshRelay`] leave
//! behind when they have gone: nothing, on either backend. In a program of
//! its own, because it looks at the memory of the whole process.
#![cfg(target_os = "linux")]

use std::io::{self, ErrorKind};
use std::net::SocketAddr;
use std::process::Command;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;
use wavey_rt::mesh::MeshRelay;
use wavey_rt::{ClientConfig, Listener, MediaLane, Runtime, RuntimeConfig, Sender, SessionConfig};
use wavey_rt_mio::IoBackend;

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// Address space this process may write to, in KiB.
fn data_kib() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find_map(|l| l.strip_prefix("VmData:")).unwrap();
    line.trim().trim_end_matches(" kB").parse().unwrap()
}

/// Runs `round` until the C library has the stacks and heaps it keeps, and
/// then 40 times more, which must not add to the address space. An error of
/// `round` that says there is no such backend here ends it.
///
/// On a busy machine the C library now and then takes two or three more
/// stacks of 2 MiB and keeps them, on either backend. So there are up to
/// three stretches of 40, one of which has to add nothing: what every round
/// leaves behind is found in all of them.
fn nothing_stays(what: &str, mut round: impl FnMut() -> io::Result<()>) {
    match round() {
        Err(e) if e.kind() == ErrorKind::Unsupported => return eprintln!("SKIP: {what}: {e}"),
        first => first.unwrap(),
    }
    for _ in 0..10 {
        round().unwrap();
    }
    let mut grown = [0; 3];
    for grown in &mut grown {
        let before = data_kib();
        for _ in 0..40 {
            round().unwrap();
        }
        *grown = data_kib().saturating_sub(before);
        if *grown < 4_096 {
            return;
        }
    }
    panic!("{what}: three times 40 rounds left {grown:?} KiB behind");
}

/// A ring can be closed in order only by its own thread. The shards left it
/// to the thread that joins them: then the memory the kernel might still
/// write to, some 0.65 MB for each shard, stayed mapped for good, and the
/// next runtime on the port was told it is in use.
#[test]
fn a_runtime_leaves_no_memory_behind() {
    let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    for io in [IoBackend::Epoll, IoBackend::Uring] {
        for shards in [1, 2] {
            // The same port every time: the one before has to be off it.
            let mut addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
            nothing_stays(&format!("{io:?}, {shards} shards"), || {
                let mut config = RuntimeConfig::shards(shards);
                config.engine.io = io;
                config.listen = Some(SessionConfig::default());
                let runtime = Runtime::bind_with(addr, config)?;
                addr = runtime.local_addr();
                assert!(runtime.engine_stats(shards - 1).is_some());
                Ok(())
            });
        }
    }
}

/// The same for the clients and the relay. They have the backend that `Auto`
/// stands for, which only the environment can change, so each has a process
/// of its own.
#[test]
fn a_listener_a_sender_and_a_relay_leave_no_memory_behind() {
    let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    for io in ["epoll", "uring"] {
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "clients_come_and_go"])
            .env("WAVEY_RT_ENGINE_IO", io)
            .status();
        assert!(status.unwrap().success(), "{io}");
    }
}

#[test]
#[ignore = "run by the test above"]
fn clients_come_and_go() {
    let cfg = ClientConfig::for_lane(MediaLane::AudioOpus1ms, 30);
    nothing_stays("clients", || {
        let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), cfg.clone())?;
        let sender = Sender::connect(listener.local_addr(), cfg.clone())?;
        sender.close();
        listener.close();
        Ok(())
    });
    // A relay is driven by its caller, who may drop it anywhere after this.
    let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let nobody = "127.0.0.1:9".parse().unwrap();
    nothing_stays("relays", || {
        let mut relay = MeshRelay::bind(any, &[nobody], MediaLane::AudioOpus1ms, 30)?;
        relay.step(Duration::from_micros(100))?;
        relay.shutdown()?;
        assert!(relay.step(Duration::ZERO).is_err());
        thread::spawn(move || drop(relay)).join().unwrap();
        Ok(())
    });
}
