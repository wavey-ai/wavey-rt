//! Hellos from hundreds of source ports against one listener, and callers that mean
//! it among them. The engines are told a time of the program's own, a millisecond a
//! turn, so what is counted does not depend on the machine.

use super::hostile::{live, Counter};
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};
use wavey_rt_core::{Priority, SessionConfig};
use wavey_rt_mio::{AdmissionLimits, Engine, EngineConfig};

const PORTS: usize = 700;

fn socket() -> UdpSocket {
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    s.set_nonblocking(true).unwrap();
    s
}

#[derive(Default)]
struct Port {
    given: u64,
    got: u64,
    last: Vec<u8>,
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(0x1405_7B7E_F767_814F);
        ((self.0 >> 33) as usize) % n
    }
}

/// `per_ms` datagrams a millisecond for `seconds`. With `media` the application sends
/// a frame every 10 ms to each session it is told of, proved or not.
pub fn flood(seconds: u64, per_ms: usize, seed: u64, media: bool) {
    let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let rng = &mut Rng(seed);
    let mut now = Instant::now();
    // Hellos with keys that are good, from callers that are not there any more.
    let sink = socket();
    let mut buf = [0u8; 65_536];
    let good: Vec<Vec<u8>> = (0..64)
        .map(|_| {
            let mut e = Engine::open(any, &EngineConfig::default()).unwrap();
            e.connect(now, sink.local_addr().unwrap(), SessionConfig::default());
            std::thread::sleep(Duration::from_millis(1));
            let n = sink.recv(&mut buf).expect("a hello");
            buf[..n].to_vec()
        })
        .collect();
    let before = live();
    let mut config = EngineConfig::default();
    config.admission = AdmissionLimits::default();
    let limits = config.admission.clone();
    let mut lst = Engine::open(any, &config).unwrap();
    let small = SessionConfig {
        ring_slots: 1_024,
        ..SessionConfig::default()
    };
    lst.set_listen_config(small.clone());
    let at = lst.local_addr();
    let from: Vec<UdpSocket> = (0..PORTS).map(|_| socket()).collect();
    let mut ports: Vec<Port> = (0..PORTS).map(|_| Port::default()).collect();
    let mut c = Counter::new();
    let (mut sent, mut cost, mut worst, mut most, mut held) = (0u64, 0u64, 0u64, 0u64, 0isize);
    let mut viewers: Vec<u32> = Vec::new();
    // The caller that means it: since when, and how long each took.
    let (mut honest, mut took, mut gave_up): (Option<(Engine, u32, u64)>, Vec<u64>, u32) = (None, Vec::new(), 0);
    for ms in 0..seconds * 1_000 {
        now += Duration::from_millis(1);
        for _ in 0..per_ms {
            let p = rng.below(PORTS);
            let mut d = good[rng.below(good.len())].clone();
            // The caller's number, and its X25519 key.
            let id = rng.below(1 << 30) as u32 + 1;
            d[88..92].copy_from_slice(&id.to_be_bytes());
            for b in &mut d[16..48] {
                *b = rng.below(256) as u8;
            }
            match rng.below(12) {
                0 => d.clone_from(&ports[p].last),
                1 => {
                    for _ in 0..1 + rng.below(4) {
                        let part = [92, d.len()][rng.below(2)];
                        let at = rng.below(part);
                        d[at] ^= 1 << rng.below(8);
                    }
                }
                2 => d.truncate(rng.below(d.len())),
                3 => d.resize(d.len() + rng.below(200), 0),
                4 => {
                    d.truncate(92);
                    d[2..4].copy_from_slice(&76u16.to_be_bytes());
                }
                5 => {
                    let n = rng.below(1_472);
                    d = (0..n).map(|_| rng.below(256) as u8).collect();
                    if n > 0 {
                        d[0] = 1 << 6 | (rng.below(8) << 3) as u8;
                    }
                }
                _ => ports[p].last.clone_from(&d),
            }
            if from[p].send_to(&d, at).is_ok() {
                ports[p].given += d.len() as u64;
                sent += 1;
            }
        }
        let mut turn = || lst.service(now).unwrap();
        let n = match &mut c {
            Some(c) => c.of(turn),
            None => {
                turn();
                0
            }
        };
        (cost, worst) = (cost + n, worst.max(n));
        while let Some(id) = lst.pop_accepted() {
            viewers.push(id);
        }
        while lst.pop_expired().is_some() {}
        while lst.drain_ready(now, 64, usize::MAX, |_, _, _| ()) != 0 {}
        if ms % 10 == 0 && media {
            viewers.retain(|&id| lst.send_frame(now, id, (ms / 10) as u32, Priority::Ref, &[7; 1_000]).is_some());
        }
        let stats = lst.io_stats();
        most = most.max(stats.sessions_accepted);
        for (s, p) in from.iter().zip(&mut ports) {
            while let Ok(n) = s.recv(&mut buf) {
                p.got += n as u64;
            }
            assert!(media || p.got <= p.given, "{} bytes for {}", p.got, p.given);
        }
        held = held.max(live() - before);
        match &mut honest {
            None if ms % 500 == 100 => {
                let mut e = Engine::open(any, &EngineConfig::default()).unwrap();
                let id = e.connect(now, at, small.clone());
                honest = Some((e, id, ms));
            }
            Some((e, id, since)) => {
                e.service(now).unwrap();
                if e.is_connected(*id) {
                    took.push(ms - *since);
                    honest = None;
                } else if ms - *since > 5_000 {
                    gave_up += 1;
                    honest = None;
                }
            }
            None => {}
        }
    }
    let (given, got) = ports.iter().fold((0, 0), |s, p| (s.0 + p.given, s.1 + p.got));
    took.sort_unstable();
    println!(
        "{sent} datagrams, {given} bytes in, {got} out ({:.2}), {:.1} for one port at most",
        got as f64 / given as f64,
        ports.iter().map(|p| p.got as f64 / p.given.max(1) as f64).fold(0.0, f64::max)
    );
    println!(
        "{most} sessions and {held} bytes at most, {} instructions a datagram, {worst} in one turn",
        cost / sent.max(1)
    );
    println!(
        "{} callers connected, half after {} ms, the last after {} ms; {gave_up} gave up",
        took.len(),
        took.get(took.len() / 2).unwrap_or(&0),
        took.last().unwrap_or(&0)
    );
    println!("{:?}\n{limits:?}", lst.io_stats());
}
