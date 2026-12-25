//! Default behavior against a trace of revision 51cda64.
//!
//! Each hash covers every datagram that both hosts sent, its time and
//! direction, and every delivery with its metadata. The constants come from
//! this test at 51cda64. A session with default options must give the same
//! bytes, so a peer of that revision sees no difference.
#[path = "support/link.rs"]
mod link;

use link::{Net, MIN, MS, SEC};
use std::cell::RefCell;
use std::rc::Rc;
use wavey_rt_core::{PathPolicy, SessionConfig, SessionCrypto};

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

struct Case {
    cfg: SessionConfig,
    encrypted: bool,
    payload: usize,
    period: u64,
    loss_per_mille: u64,
    jitter_us: u64,
    /// The link drops everything for this long at the start of each second.
    blackout_us: u64,
}

fn trace(c: Case) -> String {
    let (mut tx, mut rx) = (c.cfg.clone(), c.cfg);
    if c.encrypted {
        tx.crypto = Some(SessionCrypto::from_keys([1; 32], [2; 32]));
        rx.crypto = Some(SessionCrypto::from_keys([2; 32], [1; 32]));
    }
    let mut n = Net::new(tx, rx);
    if n.tx.s.config().path_policy != PathPolicy::BestPath {
        for id in 0..2 {
            let peer = format!("127.0.0.1:900{id}").parse().unwrap();
            n.tx.s.paths_mut().add_or_update(id, peer, 60 * MIN);
        }
    }
    n.payload = c.payload;
    n.period = c.period;
    let hash = Rc::new(RefCell::new(blake3::Hasher::new()));
    let (h, mut rng) = (hash.clone(), Rng(0x5DEE_CE66));
    n.drop = Box::new(move |p| {
        let mut h = h.borrow_mut();
        h.update(&p.at.to_le_bytes());
        h.update(&[u8::from(p.to_rx)]);
        h.update(p.bytes);
        rng.below(1_000) < c.loss_per_mille || (p.at > 2 * SEC && p.at % SEC < c.blackout_us)
    });
    let mut rng = Rng(0x1234_5678);
    n.delay = Box::new(move |_| rng.below(c.jitter_us + 1));
    n.run(6 * SEC);
    n.silence(500 * MS);
    n.skip(5 * MIN);
    n.run(2 * SEC);
    n.silence(500 * MS);
    let mut h = hash.borrow_mut();
    for g in &n.got {
        h.update(format!("{g:?}").as_bytes());
    }
    for s in [n.tx.s.stats(), n.rx.s.stats()] {
        for v in [
            s.pkts_sent,
            s.pkts_rexmit,
            s.repairs_proactive_sent,
            s.repairs_coded_arq_sent,
            s.pkts_recv,
            s.pkts_dup,
            s.pkts_belated,
            s.pkts_dropped,
            s.pkts_fec_recovered,
            s.tail_naks_triggered,
            s.feedback_sent,
            s.feedback_recv,
            s.out_of_window,
            u64::from(s.srtt_us),
            u64::from(s.rttvar_us),
            u64::from(s.loss_ppm),
        ] {
            h.update(&v.to_le_bytes());
        }
    }
    assert!(n.got.len() > 200, "{} deliveries", n.got.len());
    h.finalize().to_hex()[..32].to_string()
}

#[test]
fn default_sessions_match_51cda64_byte_for_byte() {
    let audio = Case {
        cfg: SessionConfig::mesh_audio(40 * MS),
        encrypted: false,
        payload: 720,
        period: 4 * MS,
        loss_per_mille: 0,
        jitter_us: 0,
        blackout_us: 0,
    };
    let video = |cfg: SessionConfig, loss, jitter, blackout| Case {
        cfg: SessionConfig {
            ring_slots: 4_096,
            ..cfg
        },
        encrypted: true,
        payload: 60_000,
        period: 41_667,
        loss_per_mille: loss,
        jitter_us: jitter,
        blackout_us: blackout,
    };
    let duplicate = SessionConfig {
        path_policy: PathPolicy::FullDuplicate,
        ..SessionConfig::mesh_audio(40 * MS)
    };
    let auto = SessionConfig {
        latency_us: 60 * MS,
        ..SessionConfig::default().with_optimize_for(wavey_rt_core::OptimizeFor::Auto)
    };
    let cases = [
        (
            "clean audio",
            "05ee5c6283edeca57eae729cac1cea2e",
            Case { ..audio },
        ),
        (
            "lossy audio",
            "6785a735fe27c2cb614681355f3da3a1",
            Case {
                cfg: SessionConfig::mesh_audio(40 * MS),
                encrypted: true,
                loss_per_mille: 50,
                jitter_us: 6 * MS,
                blackout_us: 60 * MS,
                ..audio
            },
        ),
        (
            "tight audio",
            "87beffc80092f7a95a8219347a9b1094",
            Case {
                cfg: SessionConfig::mesh_audio(12 * MS),
                encrypted: true,
                loss_per_mille: 80,
                period: MS,
                ..audio
            },
        ),
        (
            "duplicated audio",
            "cfbef58641f022fce2ed01f4ff870148",
            Case {
                cfg: duplicate,
                loss_per_mille: 30,
                jitter_us: 2 * MS,
                ..audio
            },
        ),
        (
            "timed video",
            "9ee4bdc16fe16ad30746bd7fb5bf606a",
            video(SessionConfig::broadcast_video(100 * MS), 30, 0, 0),
        ),
        (
            "timed video, jitter",
            "76d9d7b4a6a1adccd39d4da34cd552e6",
            video(
                SessionConfig::broadcast_video(100 * MS),
                10,
                8 * MS,
                30 * MS,
            ),
        ),
        (
            "mesh video",
            "634195f77ad48c6949760f23371577f6",
            video(SessionConfig::mesh_video(80 * MS), 50, 3 * MS, 0),
        ),
        (
            "auto video",
            "851ef95d850b980eaa0192172c759aab",
            video(auto, 20, MS, 0),
        ),
    ];
    let mut wrong = Vec::new();
    for (name, want, case) in cases {
        let got = trace(case);
        if got != want {
            wrong.push(format!("{name}: {got}, expected {want}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
