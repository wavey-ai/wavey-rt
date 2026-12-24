//! `MeshRelay` with several downstreams: one upstream's units reach every
//! edge intact through the shared-buffer forward path.

use mio::{Events, Poll, Token};
use std::time::{Duration, Instant};
use wavey_rt::mesh::{FrameReassembler, MediaLane, MeshRelay, ReassembledObject};
use wavey_rt::Priority;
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
