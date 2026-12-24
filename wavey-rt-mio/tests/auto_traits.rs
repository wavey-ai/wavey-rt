//! Compile-time checks: the public types have the same thread-safety
//! auto traits on every platform (on Linux the batched socket I/O holds raw
//! pointers, which once made `Engine` `!Sync` there and `Sync` on macOS).

use wavey_rt_mio::{
    Engine, EngineConfig, EngineStats, HandshakeWorker, Ready, ShardGroup, ShardMismatch,
    SocketTuning, WaitStats, Waiter,
};

fn send<T: Send>() {}
fn sync<T: Sync>() {}
fn send_sync_static<T: Send + Sync + 'static>() {}

#[test]
fn public_types_are_send_and_sync_everywhere() {
    send::<Engine>();
    sync::<Engine>();
    send_sync_static::<Engine>();
    send_sync_static::<Waiter>();
    send_sync_static::<HandshakeWorker>();
    send_sync_static::<ShardGroup>();
    send_sync_static::<EngineConfig>();
    send_sync_static::<EngineStats>();
    send_sync_static::<SocketTuning>();
    send_sync_static::<ShardMismatch>();
    send_sync_static::<Ready>();
    send_sync_static::<WaitStats>();
}

/// The properties in use: an engine built on one thread runs on another,
/// and one behind a lock is reachable from several.
#[test]
fn an_engine_moves_between_threads_and_sits_behind_a_lock() {
    use std::sync::{Arc, Mutex};
    use std::time::Instant;
    let poll = mio::Poll::new().unwrap();
    let engine = Engine::bind(
        poll.registry(),
        mio::Token(0),
        "127.0.0.1:0".parse().unwrap(),
        false,
    )
    .unwrap();
    let addr = engine.local_addr();
    let shared = Arc::new(Mutex::new(engine));
    let threads: Vec<_> = (0..3)
        .map(|_| {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || {
                let mut engine = shared.lock().unwrap();
                engine.service(Instant::now()).unwrap();
                engine.local_addr()
            })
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
