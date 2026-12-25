//! Compare `Poll::poll` (milliseconds on Linux, printed as `mio`, whose wait
//! is the same) with the transport's own wait. Measure the time
//! from the first sender poll to the last fragment, without a socket or peer.
use std::time::{Duration, Instant};
use wavey_rt_core::{session::MAX_DATAGRAM_LEN, Priority, Session, SessionConfig};
#[cfg(unix)]
use wavey_rt_mio::os::libc::lab as libc;
use wavey_rt_mio::{poll_deadline, Events, Poll};

#[cfg(unix)]
fn cpu_us() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes one timespec into a live local variable.
    let result = unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts) };
    assert_eq!(result, 0);
    ts.tv_sec as u64 * 1_000_000 + ts.tv_nsec as u64 / 1000
}

fn main() -> std::io::Result<()> {
    let mut poll = Poll::new()?;
    let mut events = Events::with_capacity(8);
    let mut buf = [0; MAX_DATAGRAM_LEN];
    println!("trial,bytes,wait,packets,last_send_us,largest_batch,cpu_us");
    for trial in 0..30 {
        for bytes in [792_188, 1_687_500] {
            for precise in [trial % 2 == 0, trial % 2 != 0] {
                let mut s = Session::new(SessionConfig {
                    ring_slots: 2048,
                    ..SessionConfig::mesh_video(150_000)
                });
                let n = s.send_frame(0, 0, Priority::Ref, &vec![1; bytes]).unwrap();
                let (mut sent, mut largest) = (0, 0);
                #[cfg(unix)]
                let start_cpu = cpu_us();
                let start = Instant::now();
                while sent < n {
                    let now = start.elapsed().as_micros() as u64;
                    let before = sent;
                    while sent < n && s.poll_transmit(now, &mut buf).is_some() {
                        std::hint::black_box(&buf);
                        sent += 1;
                    }
                    largest = largest.max(sent - before);
                    if sent < n {
                        let due = Duration::from_micros(s.next_timeout_us(now).unwrap());
                        let wait = due.saturating_sub(start.elapsed());
                        if precise {
                            poll_deadline(&mut poll, &mut events, wait)?;
                        } else {
                            poll.poll(&mut events, Some(wait))?;
                        }
                    }
                }
                let us = start.elapsed().as_micros();
                #[cfg(unix)]
                let cpu = (cpu_us() - start_cpu).to_string();
                #[cfg(not(unix))]
                let cpu = "";
                let mode = if precise { "deadline" } else { "mio" };
                println!("{trial},{bytes},{mode},{sent},{us},{largest},{cpu}");
            }
        }
    }
    Ok(())
}
