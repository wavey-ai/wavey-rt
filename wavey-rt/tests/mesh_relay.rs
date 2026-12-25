//! `MeshRelay` with several downstreams: one upstream's units reach every
//! edge intact through the shared-buffer forward path.

use mio::{Events, Poll, Token};
use std::net::UdpSocket;
use std::time::{Duration, Instant};
use wavey_rt::mesh::{FrameReassembler, MediaLane, MeshRelay, ReassembledObject};
use wavey_rt::Priority;
use wavey_rt_core::wire::{CommonHeader, HandshakePayload, PacketType, COMMON_HDR_LEN};
use wavey_rt_mio::Engine;

struct Node {
    poll: Poll,
    events: Events,
    eng: Engine,
    reasm: FrameReassembler,
    objs: Vec<ReassembledObject>,
}

impl Node {
    fn new(listen: bool) -> Self {
        let poll = Poll::new().unwrap();
        let mut eng =
            Engine::bind(poll.registry(), Token(1), "127.0.0.1:0".parse().unwrap(), false).unwrap();
        if listen {
            eng.set_listen_config(MediaLane::Video4k.session_config(200));
        }
        Self {
            poll,
            events: Events::with_capacity(64),
            eng,
            reasm: FrameReassembler::new(64),
            objs: Vec::new(),
        }
    }

    fn pump(&mut self) {
        let now = Instant::now();
        let _ = self.eng.service(now);
        while self.eng.pop_accepted().is_some() {}
        let (reasm, objs) = (&mut self.reasm, &mut self.objs);
        while self.eng.drain_ready(now, 64, usize::MAX, |_, meta, data| {
            if let Some(obj) = reasm.push(meta, data) {
                objs.push(obj);
            }
        }) != 0
        {}
        let _ = self.poll.poll(&mut self.events, Some(Duration::ZERO));
    }
}

#[test]
fn relay_forwards_one_upstream_to_three_edges_from_shared_runs() {
    const EDGES: usize = 3;
    const FRAMES: u32 = 6;
    let mut edges: Vec<Node> = (0..EDGES).map(|_| Node::new(true)).collect();
    let addrs: Vec<_> = edges.iter().map(|e| e.eng.local_addr()).collect();
    let mut relay =
        MeshRelay::bind("127.0.0.1:0".parse().unwrap(), &addrs, MediaLane::Video4k, 200).unwrap();
    let mut origin = Node::new(false);
    let cid = origin.eng.connect(
        Instant::now(),
        relay.listen_addr(),
        MediaLane::Video4k.session_config(200),
    );

    let deadline = Instant::now() + Duration::from_secs(40);
    let step = |origin: &mut Node, edges: &mut Vec<Node>, relay: &mut MeshRelay| {
        assert!(Instant::now() < deadline, "timed out");
        origin.pump();
        relay.step(Duration::from_millis(1)).unwrap();
        for e in edges.iter_mut() {
            e.pump();
        }
    };
    while !origin.eng.is_connected(cid) || !relay.all_downstream_connected() {
        step(&mut origin, &mut edges, &mut relay);
    }

    let frame = |f: u32| -> Vec<u8> {
        (0..70_000u32 + f * 977).map(|i| (i * 13 + f * 101) as u8).collect()
    };
    let audio = vec![0x5Au8; 96];
    for f in 0..FRAMES {
        origin
            .eng
            .send_frame(Instant::now(), cid, f, Priority::Ref, &frame(f))
            .unwrap();
        origin
            .eng
            .send_unit(Instant::now(), cid, 100 + f, 0, 1, Priority::Audio, &audio)
            .unwrap();
        for _ in 0..3 {
            step(&mut origin, &mut edges, &mut relay);
        }
    }
    let want = FRAMES as usize * 2;
    while edges.iter().any(|e| e.objs.len() < want) {
        step(&mut origin, &mut edges, &mut relay);
    }

    let sent_units: u64 = (0..FRAMES).map(|f| frame(f).len().div_ceil(1316) as u64 + 1).sum();
    assert_eq!(relay.forwarded_pkts(), sent_units, "each unit counted once");
    for (i, edge) in edges.iter().enumerate() {
        assert_eq!(edge.objs.len(), want, "edge {i}");
        for obj in &edge.objs {
            if obj.frame_id >= 100 {
                assert_eq!(obj.payload, audio, "edge {i}");
            } else {
                assert_eq!(obj.payload, frame(obj.frame_id), "edge {i} frame {}", obj.frame_id);
            }
        }
        // Every unit was accepted by every downstream session.
        let stats = relay.downstream_stats(i).unwrap();
        assert_eq!(stats.enqueue_rejected, 0);
        assert!(stats.pkts_sent >= sent_units);
    }
}

/// A stranger that says hello to the relay and answers its ServerHello with
/// a path probe (which takes no keys) does not keep the upstream out.
#[test]
fn a_stranger_does_not_take_the_place_of_the_upstream() {
    let mut edge = Node::new(true);
    let mut relay = MeshRelay::bind(
        "127.0.0.1:0".parse().unwrap(),
        &[edge.eng.local_addr()],
        MediaLane::Video4k,
        200,
    )
    .unwrap();
    // A real caller's hello, sent on from an address of the stranger's own.
    let cfg = MediaLane::Video4k.session_config(200);
    let trap = UdpSocket::bind("127.0.0.1:0").unwrap();
    let mut victim = Node::new(false);
    victim
        .eng
        .connect(Instant::now(), trap.local_addr().unwrap(), cfg.clone());
    let mut buf = [0u8; 2048];
    let n = trap.recv(&mut buf).unwrap();
    trap.set_nonblocking(true).unwrap();
    trap.send_to(&buf[..n], relay.listen_addr()).unwrap();
    let mut probes = 0;
    for _ in 0..200 {
        relay.step(Duration::from_millis(1)).unwrap();
        edge.pump();
        while let Ok(n) = trap.recv(&mut buf) {
            let h = CommonHeader::decode(&buf[..n]).unwrap();
            if h.pkt_type != PacketType::Handshake {
                continue;
            }
            let mut probe = [0u8; COMMON_HDR_LEN];
            CommonHeader {
                pkt_type: PacketType::PathProbe,
                flags: 0,
                path_id: 0,
                payload_len: 0,
                conn_id: HandshakePayload::decode(&buf[COMMON_HDR_LEN..n]).unwrap().peer_conn_id,
                seq: 1_000,
                timestamp_us: 100,
            }
            .encode(&mut probe);
            trap.send_to(&probe, relay.listen_addr()).unwrap();
            probes += 1;
        }
    }
    assert!(probes >= 1, "the relay did not answer the stranger");

    // Two upstreams, one after the other: the second after a reset, which
    // has to let go of the first and not of the stranger.
    for round in 0..2u32 {
        let mut origin = Node::new(false);
        let cid = origin
            .eng
            .connect(Instant::now(), relay.listen_addr(), cfg.clone());
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut f = 100 * round;
        while !edge.objs.iter().any(|o| o.payload == [round as u8; 900]) {
            assert!(Instant::now() < deadline, "upstream {round} was locked out");
            f += 1;
            let _ = origin
                .eng
                .send_frame(Instant::now(), cid, f, Priority::Ref, &[round as u8; 900]);
            origin.pump();
            relay.step(Duration::from_millis(1)).unwrap();
            edge.pump();
        }
        relay.reset_upstream();
    }
}
