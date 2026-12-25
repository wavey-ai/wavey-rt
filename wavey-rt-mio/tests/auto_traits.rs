//! Compile-time checks: the public types have the same thread-safety
//! auto traits on every platform (on Linux the batched socket I/O holds raw
//! pointers, which once made `Engine` `!Sync` there and `Sync` on macOS).

use std::panic::{RefUnwindSafe, UnwindSafe};
use wavey_rt_mio::{
    Engine, EngineConfig, EngineStats, EngineWaker, HandshakeWorker, Ready, ShardGroup,
    ShardMismatch, SocketTuning, WaitStats, Waiter,
};

fn send<T: Send>() {}
fn sync<T: Sync>() {}
fn send_sync_static<T: Send + Sync + 'static>() {}
fn unwind_safe<T: UnwindSafe + RefUnwindSafe>() {}

#[test]
fn public_types_are_send_and_sync_everywhere() {
    send::<Engine>();
    sync::<Engine>();
    send_sync_static::<Engine>();
    send_sync_static::<Waiter>();
    send_sync_static::<HandshakeWorker>();
    send_sync_static::<EngineWaker>();
    send_sync_static::<ShardGroup>();
    send_sync_static::<EngineConfig>();
    send_sync_static::<EngineStats>();
    send_sync_static::<SocketTuning>();
    send_sync_static::<ShardMismatch>();
    send_sync_static::<Ready>();
    send_sync_static::<WaitStats>();
}

/// What goes through `catch_unwind` as it is.
#[test]
fn wakers_and_groups_are_unwind_safe() {
    unwind_safe::<EngineWaker>();
    unwind_safe::<ShardGroup>();
}

/// The properties in use: an engine built on one thread runs on another,
/// and one behind a lock is reachable from several.
#[test]
fn an_engine_moves_between_threads_and_sits_behind_a_lock() {
    use std::sync::{Arc, Mutex};
    use std::time::Instant;
    let poll = wavey_rt_mio::Poll::new().unwrap();
    let engine = Engine::bind(
        poll.registry(),
        wavey_rt_mio::Token(0),
        "127.0.0.1:0".parse().unwrap(),
        false,
    )
    .unwrap();
    let addr = engine.local_addr();
    // An engine on io_uring (`WAVEY_RT_ENGINE_IO=uring`; never chosen by
    // itself for an engine bound to a caller's poll) belongs to the first
    // thread that serves it: the others only reach it.
    let ring = engine.io_backend() == wavey_rt_mio::IoBackend::Uring;
    let shared = Arc::new(Mutex::new(engine));
    let threads: Vec<_> = (0..3)
        .map(|i| {
            let shared = Arc::clone(&shared);
            let t = std::thread::spawn(move || {
                let mut engine = shared.lock().unwrap();
                let served = engine.service(Instant::now());
                (engine.local_addr(), served.is_ok())
            });
            // One at a time, so "the first thread" is thread 0.
            let (at, served) = t.join().unwrap();
            assert_eq!(served, !ring || i == 0, "thread {i}");
            std::thread::spawn(move || at)
        })
        .collect();
    for t in threads {
        assert_eq!(t.join().unwrap(), addr);
    }
    // `&Engine` is usable from another thread without a lock for reads.
    let engine = Arc::try_unwrap(shared).ok().unwrap().into_inner().unwrap();
    std::thread::scope(|s| {
        s.spawn(|| assert_eq!(engine.local_addr(), addr));
        s.spawn(|| assert_eq!(engine.io_stats().turns, 3));
    });
}
