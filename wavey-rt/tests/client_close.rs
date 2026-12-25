//! The SDK threads stop when a peer closes its session.

use mio::{Poll, Token};
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use wavey_rt::{ClientConfig, Listener, MediaLane, Runtime, Sender, SessionConfig};
use wavey_rt_core::{CloseReason, Priority};
use wavey_rt_mio::{Engine, Event};

const WAIT: Duration = Duration::from_secs(10);

fn local() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

fn engine() -> (Poll, Engine) {
    let poll = Poll::new().unwrap();
    let e = Engine::bind(poll.registry(), Token(0), local(), false).unwrap();
    (poll, e)
}

fn serve(e: &mut Engine, mut done: impl FnMut(&mut Engine) -> bool) {
    let end = Instant::now() + WAIT;
    while !done(e) {
        assert!(Instant::now() < end, "no result");
        e.service(Instant::now()).unwrap();
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_receiver_ends_after_the_last_frame() {
    let cfg = ClientConfig::for_lane(MediaLane::AudioOpus1ms, 40);
    let listener = Listener::bind(local(), cfg.clone()).unwrap();
    let (_poll, mut peer) = engine();
    let id = peer.connect(
        Instant::now(),
        listener.local_addr(),
        cfg.to_session_config(),
    );
    serve(&mut peer, |e| e.is_connected(id));
    let receiver = listener.accept_timeout(WAIT).unwrap().unwrap();
    let now = Instant::now();
    for i in 0..20u8 {
        peer.send_frame(now, id, i.into(), Priority::Audio, &[i; 50])
            .unwrap();
    }
    peer.close(now, id, CloseReason::NORMAL);
    serve(&mut peer, |e| e.next_event() == Some(Event::Closed(id)));
    for i in 0..20u8 {
        let frame = receiver.recv_frame_timeout(WAIT).unwrap().unwrap();
        assert_eq!(frame.payload, [i; 50]);
    }
    let end = receiver.recv_frame_timeout(WAIT).unwrap_err();
    assert_eq!(end.kind(), ErrorKind::UnexpectedEof);
    assert_eq!(
        receiver.recv_frame().unwrap_err().kind(),
        ErrorKind::UnexpectedEof
    );
    // The listener continues for other callers.
    let sender = Sender::connect(listener.local_addr(), cfg).unwrap();
    sender.send_audio(vec![1; 50]).unwrap();
    let next = listener.accept_timeout(WAIT).unwrap().unwrap();
    assert!(next.recv_frame_timeout(WAIT).unwrap().is_some());
}

#[test]
fn a_sender_stops_when_its_peer_closes() {
    let cfg = ClientConfig::for_lane(MediaLane::AudioOpus1ms, 40);
    let (_poll, mut peer) = engine();
    peer.set_listen_config(cfg.to_session_config());
    let addr = peer.local_addr();
    let dial = std::thread::spawn(move || Sender::connect(addr, cfg).unwrap());
    let mut id = None;
    serve(&mut peer, |e| {
        id = id.or(e.pop_accepted());
        dial.is_finished()
    });
    let (sender, id) = (dial.join().unwrap(), id.unwrap());
    sender.send_audio(vec![1; 50]).unwrap();
    let mut got = 0;
    serve(&mut peer, |e| {
        got += usize::from(e.recv_any_with(Instant::now(), |_, _, _| ()).is_some());
        got == 1
    });
    peer.close(Instant::now(), id, CloseReason::GOING_AWAY);
    serve(&mut peer, |e| {
        std::iter::from_fn(|| e.next_event()).any(|e| e == Event::Closed(id))
    });
    let end = Instant::now() + WAIT;
    let error = loop {
        match sender.send_audio(vec![2; 50]) {
            Err(e) if e.kind() != ErrorKind::WouldBlock => break e,
            _ => assert!(Instant::now() < end, "the sender does not stop"),
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    assert_eq!(error.kind(), ErrorKind::NotConnected);
    sender.close();
}

#[test]
fn a_runtime_removes_a_peer_that_closed() {
    let rt = Runtime::bind(local(), 1).unwrap();
    let (_poll, mut peer) = engine();
    let cfg = |local_conn_id, peer_conn_id| SessionConfig {
        local_conn_id,
        peer_conn_id,
        ..MediaLane::AudioOpus1ms.session_config(40)
    };
    let ids: Vec<u32> = (71..73)
        .map(|own| {
            let id = rt.add_session(0, peer.local_addr(), cfg(0, own));
            peer.add_session(rt.shard_addr(0).unwrap(), cfg(own, id), Some(own));
            id
        })
        .collect();
    let read = |e: &mut Engine| {
        let mut got = Vec::new();
        while let Some(id) = e.recv_any_with(Instant::now(), |id, _, _| id) {
            got.push(id);
        }
        got
    };
    rt.broadcast_frame(1, Priority::Audio, vec![1; 50].into());
    let mut got = Vec::new();
    serve(&mut peer, |e| {
        got.extend(read(e));
        got.len() == 2
    });
    peer.close(Instant::now(), 71, CloseReason::NORMAL);
    serve(&mut peer, |e| e.next_event() == Some(Event::Closed(71)));
    // The shard accepts frames for the other peer only.
    rt.broadcast_frame(2, Priority::Audio, vec![2; 50].into());
    let mut got = Vec::new();
    serve(&mut peer, |e| {
        got.extend(read(e));
        got.len() == 1
    });
    assert_eq!((got, rt.rejected_frames()), (vec![72], 0));
    rt.send_frame(0, ids[0], 3, Priority::Audio, vec![3; 50]);
    serve(&mut peer, |_| rt.rejected_frames() == 1);
}
