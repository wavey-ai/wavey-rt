//! `server-tokio`: the fan-out server as one tokio task per contributor and
//! per viewer on the multi-threaded, work-stealing runtime. It speaks the
//! protocol of `fanout_bench`'s other servers with the same session, batch
//! and GSO code (included from there), so a run compares the schedulers.

use crate::fanout_bench::*;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use wavey_rt_core::crypto::{hybrid_encapsulate, MLKEM768_EK_LEN};
use wavey_rt_core::session::MAX_DATAGRAM_LEN;
use wavey_rt_core::{DeliveryMode, FecMode, Session, SharedPayload};

/// A batch with a ready payload handle: a viewer's task has no thread of its
/// own to keep one on, so all of them queue from this one.
struct SharedBatch {
    batch: Arc<FanoutBatch>,
    payload: SharedPayload,
}

impl SharedBatch {
    fn new(batch: Arc<FanoutBatch>) -> Arc<Self> {
        let payload = SharedPayload::from_arc(Arc::clone(&batch.bytes));
        Arc::new(Self { batch, payload })
    }
}

/// server-tokio's re-key, in the viewer's task. Returns whether the session
/// was replaced (not for a repeat, which only gets its WVJA again).
#[allow(clippy::too_many_arguments)]
fn handle_churn_join_server(
    dgram: &[u8],
    v: &ViewerSpec,
    sess: &mut Session,
    answered: &mut Option<Box<JoinAnswer>>,
    ring_slots: usize,
    fec_win: u16,
    mode: DeliveryMode,
    fec: FecMode,
    encrypt: bool,
    fd: std::os::fd::RawFd,
) -> bool {
    if dgram.len() < CHURN_JOIN_LEN || dgram[0..4] != CHURN_JOIN_MAGIC {
        return false;
    }
    if let Some(a) = answered.as_ref().filter(|a| a.answers(dgram)) {
        let _ = send_fd_gso(fd, &a.wvja, 0, 1);
        return false;
    }
    let client_x: [u8; 32] = dgram[8..40].try_into().unwrap();
    let client_ek: [u8; MLKEM768_EK_LEN] = dgram[40..40 + MLKEM768_EK_LEN].try_into().unwrap();
    let Some((srv_x, ct, new_crypto)) = hybrid_encapsulate(&client_x, &client_ek, None) else {
        return false;
    };
    let crypto_opt = if encrypt { Some(new_crypto) } else { None };
    *sess = make_viewer_session(v, ring_slots, fec_win, mode, fec, crypto_opt);
    let a = answered.insert(JoinAnswer::new(&client_x, v.id, &srv_x, &ct));
    let _ = send_fd_gso(fd, &a.wvja, 0, 1);
    true
}

pub fn run_server_tokio(args: &[String]) -> String {
    let listen_ip = arg_str(args, "--listen-ip", "0.0.0.0");
    let contrib_base = arg_u64(args, "--contrib-base", 19000) as u16;
    let contribs = arg_u64(args, "--contribs", 4) as usize;
    let aud_spec = arg_str(args, "--aud-groups", "127.0.0.1:20480:128:20:80");
    let heavy_viewers = arg_u64(args, "--heavy-viewers", 0) as usize;
    let _churn_per_group = arg_u64(args, "--churn-per-group", 0) as usize;
    let workers = arg_u64(args, "--workers", 8).max(1) as usize;
    let secs = arg_u64(args, "--secs", 11);
    let contrib_rtt = arg_u64(args, "--contrib-rtt-ms", 15);
    let contrib_lat = arg_u64(args, "--contrib-lat-ms", 50);
    let fec_win = arg_u64(args, "--fec-window", 48) as u16;
    let ring_slots = arg_u64(args, "--ring-slots", 1024) as usize;
    let mode = parse_mode(&arg_str(args, "--mode", "immediate"));
    let fec = parse_fec(&arg_str(args, "--fec", "adaptive"));
    let encrypt = arg_u64(args, "--encrypt", 1) != 0;
    let use_gso = arg_u64(args, "--gso", 1) != 0;

    let viewers = parse_aud_groups(&aud_spec, contribs, heavy_viewers);
    let total_viewers = viewers.len();

    let worker_cpus: Arc<Mutex<Vec<f64>>> = Arc::new(Mutex::new(Vec::new()));
    let worker_cpus_stop = Arc::clone(&worker_cpus);
    thread_local! {
        static TOKIO_T_START: std::cell::Cell<f64> = const { std::cell::Cell::new(0.0) };
    }

    let u0 = read_proc_usage();
    let t0 = Instant::now();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .on_thread_start(|| {
            TOKIO_T_START.with(|c| c.set(thread_cpu_ms()));
        })
        .on_thread_stop(move || {
            let dt = thread_cpu_ms() - TOKIO_T_START.with(|c| c.get());
            worker_cpus_stop.lock().unwrap().push(dt);
        })
        .build()
        .expect("tokio runtime");

    let in_pkts = Arc::new(AtomicU64::new(0));
    let in_fec_rec = Arc::new(AtomicU64::new(0));
    let out_wire_pkts = Arc::new(AtomicU64::new(0));
    let out_wire_bytes = Arc::new(AtomicU64::new(0));
    let churn_hs = Arc::new(AtomicU64::new(0));

    let in_pkts_r = Arc::clone(&in_pkts);
    let in_fec_r = Arc::clone(&in_fec_rec);
    let out_wp_r = Arc::clone(&out_wire_pkts);
    let out_wb_r = Arc::clone(&out_wire_bytes);
    let churn_r = Arc::clone(&churn_hs);

    rt.block_on(async move {
        use std::os::fd::AsRawFd;
        use tokio::sync::broadcast;

        let end_instant = t0 + Duration::from_secs(secs);
        let mut bcast_txs = Vec::with_capacity(contribs);
        for _ in 0..contribs {
            let (tx, _) = broadcast::channel::<Arc<SharedBatch>>(512);
            bcast_txs.push(tx);
        }

        // Spawn 1 independent Tokio async task per contributor
        let mut contrib_handles = Vec::with_capacity(contribs);
        for c in 0..contribs {
            let listen_ip = listen_ip.clone();
            let bcast_tx = bcast_txs[c].clone();
            let in_pkts = Arc::clone(&in_pkts_r);
            let in_fec = Arc::clone(&in_fec_r);
            contrib_handles.push(tokio::spawn(async move {
                let addr: SocketAddr = format!("{listen_ip}:{}", contrib_base + c as u16).parse().unwrap();
                let std_s = bind_std_udp(addr, SOCK_BUF_CONTRIB);
                let sock = tokio::net::UdpSocket::from_std(std_s).expect("tokio contrib sock");
                let crypto = make_contrib_crypto(c, false, encrypt);
                let mut sess = make_session((100 + c) as u32, contrib_rtt, contrib_lat, 2048, fec_win, mode, fec, crypto, false, true);
                let mut rx_buf = [0u8; MAX_DATAGRAM_LEN];
                let mut tx_buf = [0u8; MAX_DATAGRAM_LEN];
                let mut peer: Option<SocketAddr> = None;
                let mut local_in = 0u64;
                let mut builder = BatchBuilder::new();
                let mut fb_tick = tokio::time::interval(Duration::from_millis(2));
                let deadline = tokio::time::Instant::from_std(end_instant);

                loop {
                    tokio::select! {
                        biased;
                        _ = tokio::time::sleep_until(deadline) => break,
                        res = sock.recv_from(&mut rx_buf) => {
                            let Ok((len, p)) = res else { continue };
                            let cur_us = t0.elapsed().as_micros() as u64;
                            peer = Some(p);
                            let before = local_in;
                            sess.on_datagram(cur_us, &mut rx_buf[..len]);
                            local_in += sess.recv_batch_with(cur_us, usize::MAX, |pkt, data| builder.push(pkt, data)) as u64;
                            // Drain any additional queued datagrams non-blockingly in one batch!
                            while local_in - before < 32 {
                                match sock.try_recv_from(&mut rx_buf) {
                                    Ok((n2, p2)) if n2 > 0 => {
                                        peer = Some(p2);
                                        sess.on_datagram(cur_us, &mut rx_buf[..n2]);
                                        local_in += sess.recv_batch_with(cur_us, usize::MAX, |pkt, data| builder.push(pkt, data)) as u64;
                                    }
                                    _ => break,
                                }
                            }
                            if let Some(batch) = builder.take(c) {
                                let _ = bcast_tx.send(SharedBatch::new(batch));
                            }
                            if let Some(pp) = peer {
                                while let Some((_, wlen)) = sess.poll_transmit(cur_us, &mut tx_buf) {
                                    let _ = sock.try_send_to(&tx_buf[..wlen], pp);
                                }
                            }
                        }
                        _ = fb_tick.tick() => {
                            if let Some(pp) = peer {
                                let cur_us = t0.elapsed().as_micros() as u64;
                                sess.on_timer(cur_us);
                                while let Some((_, wlen)) = sess.poll_transmit(cur_us, &mut tx_buf) {
                                    let _ = sock.try_send_to(&tx_buf[..wlen], pp);
                                }
                            }
                        }
                    }
                }
                in_pkts.fetch_add(local_in, Ordering::Relaxed);
                in_fec.fetch_add(sess.stats().pkts_fec_recovered, Ordering::Relaxed);
            }));
        }

        // Spawn 1 independent Tokio async task per audience viewer (256..1,024 live tasks!)
        let mut viewer_handles = Vec::with_capacity(total_viewers);
        for v in viewers {
            let mut bcast_rx = bcast_txs[v.contrib_id].subscribe();
            let bcast_tx_clone = bcast_txs[v.contrib_id].clone();
            let out_wp = Arc::clone(&out_wp_r);
            let out_wb = Arc::clone(&out_wb_r);
            let churn_hs = Arc::clone(&churn_r);
            viewer_handles.push(tokio::spawn(async move {
                let std_s = bind_connected_std_udp(v.addr, SOCK_BUF_VIEWER);
                let sock = tokio::net::UdpSocket::from_std(std_s).expect("tokio viewer sock");
                let crypto = make_viewer_crypto(v.id, true, encrypt);
                let mut sess = make_viewer_session(&v, ring_slots, fec_win, mode, fec, crypto);
                let mut answered = None;
                let mut flusher = GsoFlusher::new();
                let mut fb_buf = [0u8; MAX_DATAGRAM_LEN];
                let mut local_wp = 0u64;
                let mut local_wb = 0u64;
                let mut local_hs = 0u64;
                let deadline = tokio::time::Instant::from_std(end_instant);
                let sleep = tokio::time::sleep_until(deadline);
                tokio::pin!(sleep);

                loop {
                    let now_us = t0.elapsed().as_micros() as u64;
                    let next_due = sess
                        .next_timeout_us(now_us)
                        .map(|d| tokio::time::Instant::from_std(t0 + Duration::from_micros(d)).min(deadline))
                        .unwrap_or(deadline);
                    sleep.as_mut().reset(next_due);

                    tokio::select! {
                        biased;
                        _ = &mut sleep => {
                            let cur_us = t0.elapsed().as_micros() as u64;
                            if cur_us >= secs * 1_000_000 {
                                break;
                            }
                            let fd = sock.as_raw_fd();
                            sess.on_timer(cur_us);
                            let (wp, wb) = flusher.flush_fd(&mut sess, cur_us, fd, use_gso, 64);
                            local_wp += wp;
                            local_wb += wb;
                        }
                        res = bcast_rx.recv() => {
                            match res {
                                Ok(batch) => {
                                    let cur_us = t0.elapsed().as_micros() as u64;
                                    batch.batch.enqueue(&mut sess, cur_us, &batch.payload);
                                    while let Ok(b2) = bcast_rx.try_recv() {
                                        b2.batch.enqueue(&mut sess, cur_us, &b2.payload);
                                    }
                                    let fd = sock.as_raw_fd();
                                    let (wp, wb) = flusher.flush_fd(&mut sess, cur_us, fd, use_gso, 64);
                                    local_wp += wp;
                                    local_wb += wb;
                                }
                                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(broadcast::error::RecvError::Closed) => break,
                            }
                        }
                        res = sock.recv(&mut fb_buf) => {
                            let Ok(len) = res else { continue };
                            let cur_us = t0.elapsed().as_micros() as u64;
                            let fd = sock.as_raw_fd();
                            if len >= CHURN_JOIN_LEN && fb_buf[0..4] == CHURN_JOIN_MAGIC {
                                if handle_churn_join_server(&fb_buf[..len], &v, &mut sess, &mut answered, ring_slots, fec_win, mode, fec, encrypt, fd) {
                                    local_hs += 1;
                                    bcast_rx = bcast_tx_clone.subscribe();
                                }
                                continue;
                            }
                            sess.on_datagram(cur_us, &mut fb_buf[..len]);
                            let (wp, wb) = flusher.flush_fd(&mut sess, cur_us, fd, use_gso, 64);
                            local_wp += wp;
                            local_wb += wb;
                            while let Ok(n2) = sock.try_recv(&mut fb_buf) {
                                if n2 >= CHURN_JOIN_LEN && fb_buf[0..4] == CHURN_JOIN_MAGIC {
                                    if handle_churn_join_server(&fb_buf[..n2], &v, &mut sess, &mut answered, ring_slots, fec_win, mode, fec, encrypt, fd) {
                                        local_hs += 1;
                                        bcast_rx = bcast_tx_clone.subscribe();
                                    }
                                } else if n2 > 0 {
                                    sess.on_datagram(cur_us, &mut fb_buf[..n2]);
                                    let (wp, wb) = flusher.flush_fd(&mut sess, cur_us, fd, use_gso, 32);
                                    local_wp += wp;
                                    local_wb += wb;
                                }
                            }
                        }
                    }
                }
                out_wp.fetch_add(local_wp, Ordering::Relaxed);
                out_wb.fetch_add(local_wb, Ordering::Relaxed);
                churn_hs.fetch_add(local_hs, Ordering::Relaxed);
            }));
        }

        for h in contrib_handles {
            let _ = h.await;
        }
        for h in viewer_handles {
            let _ = h.await;
        }
    });

    drop(rt);
    let wall_s = t0.elapsed().as_secs_f64();
    let u1 = read_proc_usage();
    let wp = out_wire_pkts.load(Ordering::Relaxed);
    let wb = out_wire_bytes.load(Ordering::Relaxed);
    let mbps = (wb as f64 * 8.0) / (wall_s.max(0.001) * 1_000_000.0);
    let wcpus = worker_cpus.lock().unwrap().clone();
    let wcpus_json: Vec<String> = wcpus.iter().map(|v| format!("{v:.1}")).collect();
    format!(
        "{{\"impl\":\"rust-tokio\",\"role\":\"fanout-server\",\"shard_mode\":\"work-stealing\",\"contribs\":{contribs},\"viewers\":{total_viewers},\"workers\":{workers},\"gso\":{},\"in_pkts\":{},\"in_fec_rec\":{},\"out_wire_pkts\":{wp},\"out_wire_mbps\":{mbps:.2},\"churn_handshakes\":{},\"wall_s\":{wall_s:.3},\"cpu_ms\":{:.1},\"user_ms\":{:.1},\"sys_ms\":{:.1},\"vol_ctx\":{},\"invol_ctx\":{},\"rss_mb\":{:.2},\"per_worker_cpu_ms\":[{}]}}",
        usize::from(use_gso),
        in_pkts.load(Ordering::Relaxed),
        in_fec_rec.load(Ordering::Relaxed),
        churn_hs.load(Ordering::Relaxed),
        (u1.user_ms + u1.sys_ms) - (u0.user_ms + u0.sys_ms),
        u1.user_ms - u0.user_ms,
        u1.sys_ms - u0.sys_ms,
        u1.vol_ctx.saturating_sub(u0.vol_ctx),
        u1.invol_ctx.saturating_sub(u0.invol_ctx),
        u1.rss_mb,
        wcpus_json.join(",")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fanout_bench::tests::*;
    use wavey_rt_core::crypto::HybridKeypair;

    /// A repeated WVJN gets the same WVJA and keeps the session, as in the
    /// shard servers, though here the viewer's task answers.
    #[test]
    fn server_tokio_answers_a_repeated_rekey_without_a_second_exchange() {
        use std::os::fd::AsRawFd;
        let (tx, rx) = udp_pair();
        rx.set_nonblocking(false).unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let spec = ViewerSpec { id: 3, addr: rx.local_addr().unwrap(), rtt_ms: 2, lat_ms: 80, contrib_id: 0 };
        let mut sess = make_viewer_session(&spec, 1024, 48, DeliveryMode::Immediate, FecMode::Adaptive, None);
        let mut answered = None;
        let mut ask = |d: &[u8], sess: &mut Session| {
            let replaced = handle_churn_join_server(d, &spec, sess, &mut answered, 1024, 48, DeliveryMode::Immediate, FecMode::Adaptive, true, tx.as_raw_fd());
            let mut buf = [0u8; 2048];
            let n = rx.recv(&mut buf).expect("a WVJA");
            (replaced, buf[..n].to_vec())
        };
        let kp = HybridKeypair::generate();
        let d = join_datagram(3, &kp);
        let (replaced, first) = ask(&d, &mut sess);
        assert!(replaced);
        let (replaced, again) = ask(&d, &mut sess);
        assert!(!replaced);
        assert_eq!(first, again);
        let mut viewer = viewer_session_from(3, &kp, &first);
        assert_eq!(units_read(&mut sess, &mut viewer, 1_000, 10), 10);
        let (replaced, next) = ask(&join_datagram(3, &HybridKeypair::generate()), &mut sess);
        assert!(replaced && next != first);
    }

    #[test]
    fn server_tokio_delivers_every_frame_over_loopback() {
        let lab = Lab::default();
        let out = run_lab(&lab, run_server_tokio, "");
        assert_eq!(jstr(&out.server, "impl"), "rust-tokio");
        assert_delivered(&out, &lab);
    }
}
