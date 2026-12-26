//! Linux on a processor that the ring's kernel structs are not written for
//! (32-bit, big-endian): io_uring is reported as not available, and engines
//! run on the poller, as on a kernel without it.

#![cfg(all(
    target_os = "linux",
    not(all(target_pointer_width = "64", target_endian = "little"))
))]

use std::io::ErrorKind;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use wavey_rt_mio::uring::{self, ProbeError, Ring};
use wavey_rt_mio::{Engine, EngineConfig, IoBackend};

fn open(io: IoBackend) -> std::io::Result<Engine> {
    let mut cfg = EngineConfig::default();
    cfg.io = io;
    Engine::open(SocketAddr::from(([127, 0, 0, 1], 0)), &cfg)
}

// (One test: the environment belongs to the whole process, and is read once.)
#[test]
fn a_ring_asked_for_is_refused_and_the_poller_works() {
    // The configuration alone.
    std::env::remove_var("WAVEY_RT_NO_URING");
    std::env::set_var("WAVEY_RT_ENGINE_IO", "uring");
    let why = uring::probe().unwrap_err();
    assert!(matches!(why, ProbeError::Missing(_)), "{why:?}");
    assert!(why.to_string().contains("64-bit little-endian"), "{why}");
    assert!(!uring::is_available());
    let e = Ring::new(&uring::Config::default()).err().unwrap();
    assert_eq!(e.kind(), ErrorKind::Unsupported);

    // By name, and through the environment.
    for io in [IoBackend::Uring, IoBackend::Auto] {
        let e = open(io).err().unwrap();
        assert_eq!(e.kind(), ErrorKind::Unsupported, "{io:?}");
        assert_eq!(e.to_string(), why.to_string(), "{io:?}");
    }

    let mut engine = open(IoBackend::Epoll).unwrap();
    assert_eq!(engine.io_backend(), IoBackend::Epoll);
    // A wait that ends to the microsecond: `epoll_pwait2` or `ppoll`.
    for us in [350, 2_350] {
        let wait = Duration::from_micros(us);
        let now = Instant::now();
        engine.turn(now, Some(now + wait)).unwrap();
        let took = now.elapsed();
        assert!(took >= wait, "{took:?} for {wait:?}");
    }
}
