//! Wall-clock synchronized Annex-B H.264 benchmark for `wavey-rt` (`tx` / `rx`).
//!
//! Sends and receives the exact same zero-B-frame Annex-B H.264 frames on the
//! exact same NTP-synchronized `frameDueNs(n, fps)` schedule used by `ntcmp`
//! (LiveKit WebRTC SFU and MediaMTX RTMP), outputting identical `frames.csv`
//! and `summary.json` metrics plus optional raw Annex-B H.264 capture.

use mio::{Events, Poll, Token};
use std::collections::HashMap;
use std::env;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use wavey_rt::mesh::{FrameReassembler, MediaLane};
use wavey_rt_core::{FecMode, OptimizeFor, Priority, SessionConfig};
use wavey_rt_mio::{poll_deadline, Engine};

const UNIT_PAYLOAD: usize = 1300;
const APP_HDR_LEN: usize = 16; // u64 frame_no_epoch + u64 due_unix_ns
const ENGINE_TOKEN: Token = Token(0);

fn arg_val(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn unix_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}

fn frame_due_ns(n: u64, fps: u64) -> u64 {
    (n / fps) * 1_000_000_000 + (n % fps) * 1_000_000_000 / fps
}

fn frame_at_ns(ns: u64, fps: u64) -> u64 {
    (ns / 1_000_000_000) * fps + (ns % 1_000_000_000) * fps / 1_000_000_000
}

fn proc_cpu_seconds() -> f64 {
    let Ok(s) = fs::read_to_string("/proc/self/stat") else {
        return 0.0;
    };
    let Some(rp) = s.rfind(')') else { return 0.0 };
    let fields: Vec<&str> = s[rp + 2..].split_whitespace().collect();
    // fields[11] = utime, fields[12] = stime (in clock ticks, usually 100 Hz on Linux)
    let utime: u64 = fields.get(11).and_then(|v| v.parse().ok()).unwrap_or(0);
    let stime: u64 = fields.get(12).and_then(|v| v.parse().ok()).unwrap_or(0);
    (utime + stime) as f64 / 100.0
}

struct H264Frame {
    annexb: Vec<u8>,
    key: bool,
}

fn split_annexb_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut start: Option<usize> = None;
    let mut i = 0;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            if let Some(s) = start {
                let mut end = i;
                while end > s && data[end - 1] == 0 {
                    end -= 1;
                }
                if end > s {
                    nals.push(&data[s..end]);
                }
            }
            start = Some(i + 3);
            i += 3;
            continue;
        }
        i += 1;
    }
    if let Some(s) = start {
        if s < data.len() {
            nals.push(&data[s..]);
        }
    }
    nals
}

fn load_h264_frames(path: &PathBuf) -> io::Result<Vec<H264Frame>> {
    let raw = fs::read(path)?;
    let nals = split_annexb_nals(&raw);
    let mut frames: Vec<H264Frame> = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    let mut cur_has_vcl = false;
    let mut cur_key = false;

    for nal in nals {
        if nal.is_empty() {
            continue;
        }
        let ntype = nal[0] & 0x1f;
        if ntype == 12 {
            // Drop CBR filler
            continue;
        }
        let is_vcl = ntype == 1 || ntype == 5;
        let starts_new = if ntype == 9 {
            cur_has_vcl
        } else if ntype == 7 || ntype == 8 || ntype == 6 {
            cur_has_vcl
        } else if is_vcl {
            let first_mb_zero = nal.len() > 1 && (nal[1] & 0x80) != 0;
            cur_has_vcl && first_mb_zero
        } else {
            false
        };

        if starts_new && !cur.is_empty() {
            frames.push(H264Frame {
                annexb: std::mem::take(&mut cur),
                key: cur_key,
            });
            cur_has_vcl = false;
            cur_key = false;
        }

        if ntype == 9 {
            // Skip AUD inside payload to keep frames compact
            continue;
        }
        cur.extend_from_slice(&[0, 0, 0, 1]);
        cur.extend_from_slice(nal);
        if is_vcl {
            cur_has_vcl = true;
            if ntype == 5 {
                cur_key = true;
            }
        }
    }
    if cur_has_vcl && !cur.is_empty() {
        frames.push(H264Frame {
            annexb: cur,
            key: cur_key,
        });
    }
    Ok(frames)
}

fn build_cfg(mode_str: &str, latency_ms: u64, max_bw_bps: u64) -> SessionConfig {
    let mut cfg = match mode_str {
        "immediate" | "latency" => MediaLane::Video4k
            .session_config(latency_ms)
            .with_optimize_for(OptimizeFor::Latency),
        "auto" => {
            SessionConfig::broadcast_video(latency_ms * 1_000).with_optimize_for(OptimizeFor::Auto)
        }
        _ => SessionConfig::broadcast_video(latency_ms * 1_000)
            .with_optimize_for(OptimizeFor::Stability),
    };
    cfg.latency_us = latency_ms * 1_000;
    cfg.max_payload = UNIT_PAYLOAD;
    cfg.max_bw_bps = max_bw_bps;
    cfg.ring_slots = 32_768;
    cfg.fec_mode = FecMode::Adaptive;
    cfg.fec_window = 64;
    cfg.protect_critical_frames = true;
    cfg
}

fn main() -> io::Result<()> {
    let args: Vec<String> = env::args().collect();
    let role = args.get(1).map(String::as_str).unwrap_or("");
    let latency_ms: u64 = arg_val(&args, "--latency-ms")
        .and_then(|v| v.parse().ok())
        .unwrap_or(105);
    let mode_str = arg_val(&args, "--mode").unwrap_or_else(|| "tsbpd".to_string());
    let max_bw_bps: u64 = arg_val(&args, "--maxbw")
        .and_then(|v| v.parse().ok())
        .unwrap_or(500_000_000);
    let cfg = build_cfg(&mode_str, latency_ms, max_bw_bps);

    match role {
        "tx" => run_tx(&args, cfg, &mode_str),
        "rx" => run_rx(&args, cfg, &mode_str),
        _ => {
            eprintln!("Usage: h264_bench <tx|rx> ...");
            std::process::exit(2);
        }
    }
}

fn run_tx(args: &[String], cfg: SessionConfig, mode_str: &str) -> io::Result<()> {
    let dest: SocketAddr = arg_val(args, "--dest")
        .expect("--dest required")
        .parse()
        .expect("bad --dest");
    let h264_path = PathBuf::from(arg_val(args, "--h264").expect("--h264 required"));
    let fps: u64 = arg_val(args, "--fps")
        .and_then(|v| v.parse().ok())
        .unwrap_or(25);
    let duration_s: f64 = arg_val(args, "--duration-s")
        .and_then(|v| v.parse().ok())
        .unwrap_or(20.0);
    let stats_out = arg_val(args, "--out").map(PathBuf::from);

    let frames = load_h264_frames(&h264_path)?;
    if frames.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "no H.264 frames",
        ));
    }
    let gop: u64 = frames
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, f)| f.key)
        .map(|(i, _)| i as u64)
        .unwrap_or(fps);

    let mut poll = Poll::new()?;
    let mut events = Events::with_capacity(64);
    let mut engine = Engine::bind(
        poll.registry(),
        ENGINE_TOKEN,
        "0.0.0.0:0".parse().unwrap(),
        false,
    )?;
    let cid = engine.connect(Instant::now(), dest, cfg);

    let hs_deadline = Instant::now() + Duration::from_secs(15);
    while !engine.is_connected(cid) && Instant::now() < hs_deadline {
        engine.service(Instant::now())?;
        let _ = poll.poll(&mut events, Some(Duration::from_millis(2)));
    }
    if !engine.is_connected(cid) {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "wavey-rt handshake timeout",
        ));
    }
    engine.service(Instant::now())?;

    // Align start to an exact GOP keyframe boundary ~800ms ahead (matching ntcmp clock)
    let lead_ns = unix_ns() + 800_000_000;
    let first_n = ((frame_at_ns(lead_ns, fps) + gop) / gop) * gop;
    let total_frames = (duration_s * fps as f64).round() as u64;
    let end_n = first_n + total_frames;

    let cpu0 = proc_cpu_seconds();
    let wall0 = Instant::now();
    let mut media_bytes: u64 = 0;
    let mut sent_frames: u64 = 0;
    let mut buf = Vec::with_capacity(128 * 1024);

    for n in first_n..end_n {
        let due_ns = frame_due_ns(n, fps);
        loop {
            let now_ns = unix_ns();
            if now_ns >= due_ns {
                break;
            }
            engine.service(Instant::now())?;
            let rem = Duration::from_nanos(due_ns - now_ns);
            let wait = engine.next_timeout(Instant::now()).unwrap_or(rem).min(rem);
            if !wait.is_zero() {
                poll_deadline(&mut poll, &mut events, wait)?;
            }
        }

        let clip_idx = (n as usize) % frames.len();
        let fr = &frames[clip_idx];
        buf.clear();
        buf.extend_from_slice(&n.to_be_bytes());
        buf.extend_from_slice(&due_ns.to_be_bytes());
        buf.extend_from_slice(&fr.annexb);
        media_bytes += fr.annexb.len() as u64;

        let chunks: Vec<&[u8]> = buf.chunks(UNIT_PAYLOAD).collect();
        let parts = chunks.len() as u16;
        let prio = if fr.key { Priority::Idr } else { Priority::Ref };
        let frame_id = (n & 0xffff_ffff) as u32;

        for (p, chunk) in chunks.iter().enumerate() {
            while engine
                .send_unit(Instant::now(), cid, frame_id, p as u16, parts, prio, chunk)
                .is_none()
            {
                engine.service(Instant::now())?;
                let wait = engine
                    .next_timeout(Instant::now())
                    .unwrap_or(Duration::from_millis(1));
                poll_deadline(&mut poll, &mut events, wait)?;
            }
            if (p + 1) % 24 == 0 || p + 1 == chunks.len() {
                engine.service(Instant::now())?;
            }
        }
        sent_frames += 1;
    }

    // Linger so tail ARQ/FEC completes
    let linger_end = Instant::now() + Duration::from_millis(600);
    while Instant::now() < linger_end {
        engine.service(Instant::now())?;
        let left = linger_end.saturating_duration_since(Instant::now());
        let wait = engine
            .next_timeout(Instant::now())
            .unwrap_or(left)
            .min(left);
        if !wait.is_zero() {
            poll_deadline(&mut poll, &mut events, wait)?;
        }
    }

    let elapsed = wall0.elapsed().as_secs_f64().max(0.001);
    let cpu_cores = (proc_cpu_seconds() - cpu0) / elapsed;
    let s = engine.stats(cid).unwrap_or_default();
    let extra = s.pkts_rexmit + s.repairs_proactive_sent + s.repairs_coded_arq_sent;
    let ovh_pct = 100.0 * extra as f64 / s.pkts_sent.max(1) as f64;

    let json = format!(
        "{{\n  \"role\": \"tx\",\n  \"mode\": \"{}\",\n  \"first_frame_n\": {},\n  \"frames_sent\": {},\n  \"media_bytes\": {},\n  \"duration_s\": {:.3},\n  \"pkts_sent\": {},\n  \"bytes_sent\": {},\n  \"pkts_rexmit\": {},\n  \"fec_proactive\": {},\n  \"fec_coded_arq\": {},\n  \"overhead_pct\": {:.3},\n  \"srtt_ms\": {:.3},\n  \"loss_ppm\": {},\n  \"tx_cpu_cores\": {:.4}\n}}\n",
        mode_str,
        first_n,
        sent_frames,
        media_bytes,
        elapsed,
        s.pkts_sent,
        s.bytes_sent,
        s.pkts_rexmit,
        s.repairs_proactive_sent,
        s.repairs_coded_arq_sent,
        ovh_pct,
        s.srtt_us as f64 / 1000.0,
        s.loss_ppm,
        cpu_cores
    );
    if let Some(p) = stats_out {
        fs::write(p, json)?;
    } else {
        print!("{}", json);
    }
    Ok(())
}

fn pct(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * q).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn run_rx(args: &[String], cfg: SessionConfig, mode_str: &str) -> io::Result<()> {
    let listen: SocketAddr = arg_val(args, "--listen")
        .unwrap_or_else(|| "0.0.0.0:9200".to_string())
        .parse()
        .expect("bad --listen");
    let fps: u64 = arg_val(args, "--fps")
        .and_then(|v| v.parse().ok())
        .unwrap_or(25);
    let duration_s: f64 = arg_val(args, "--duration-s")
        .and_then(|v| v.parse().ok())
        .unwrap_or(24.0);
    let skip_s: f64 = arg_val(args, "--skip-s")
        .and_then(|v| v.parse().ok())
        .unwrap_or(2.0);
    let frames_csv_path = arg_val(args, "--frames").map(PathBuf::from);
    let summary_path = arg_val(args, "--out").map(PathBuf::from);
    let dump_h264_path = arg_val(args, "--dump-h264").map(PathBuf::from);

    let mut poll = Poll::new()?;
    let mut events = Events::with_capacity(64);
    let mut engine = Engine::bind(poll.registry(), ENGINE_TOKEN, listen, false)?;
    engine.set_single_listener(cfg);

    let mut csv_writer = if let Some(p) = frames_csv_path {
        let mut w = BufWriter::new(File::create(p)?);
        writeln!(
            w,
            "kind,index,latency_us,complete_unix_us,first_unix_us,bytes,key,packets"
        )?;
        Some(w)
    } else {
        None
    };
    let mut h264_writer = if let Some(p) = dump_h264_path {
        Some(BufWriter::new(File::create(p)?))
    } else {
        None
    };

    let mut reasm = FrameReassembler::new(256);
    let mut first_pkt_ns: HashMap<u32, u64> = HashMap::new();
    let mut pkt_count: HashMap<u32, usize> = HashMap::new();

    let cpu0 = proc_cpu_seconds();
    let t0 = Instant::now();
    let end_at = t0 + Duration::from_secs_f64(duration_s);
    let mut active_cid = None;
    let mut first_rx_ns: Option<u64> = None;
    let mut last_activity = Instant::now();

    let mut total_complete: u64 = 0;
    let mut scored_frames: Vec<(u64, u64, f64, usize)> = Vec::new(); // (n, complete_us, lat_ms, bytes)
    let mut min_scored_n: Option<u64> = None;
    let mut max_scored_n: Option<u64> = None;

    while Instant::now() < end_at {
        let now = Instant::now();
        engine.service(now)?;
        while let Some(cid) = engine.pop_accepted() {
            active_cid = Some(cid);
        }
        while let Some(()) = engine.recv_any_with(Instant::now(), |cid, meta, data| {
            active_cid = Some(cid);
            last_activity = Instant::now();
            let arrival_ns = unix_ns();
            if first_rx_ns.is_none() {
                first_rx_ns = Some(arrival_ns);
            }
            let fid = meta.frame_id;
            first_pkt_ns.entry(fid).or_insert(arrival_ns);
            *pkt_count.entry(fid).or_insert(0) += 1;

            if let Some(frame) = reasm.push(meta, data) {
                let first_ns = first_pkt_ns.remove(&fid).unwrap_or(arrival_ns);
                let pkts = pkt_count.remove(&fid).unwrap_or(1);
                if frame.payload.len() < APP_HDR_LEN {
                    return;
                }
                let n = u64::from_be_bytes(frame.payload[0..8].try_into().unwrap());
                let due_ns = u64::from_be_bytes(frame.payload[8..16].try_into().unwrap());
                let annexb = &frame.payload[APP_HDR_LEN..];
                let lat_us = (arrival_ns as i64 - due_ns as i64) / 1000;
                let lat_ms = lat_us as f64 / 1000.0;
                let complete_us = arrival_ns / 1000;
                let is_key = if frame.priority == Priority::Idr {
                    1
                } else {
                    0
                };

                total_complete += 1;
                if let Some(ref mut hw) = h264_writer {
                    let _ = hw.write_all(annexb);
                }
                if let Some(ref mut cw) = csv_writer {
                    let _ = writeln!(
                        cw,
                        "v,{},{},{},{},{},{},{}",
                        n,
                        lat_us,
                        complete_us,
                        first_ns / 1000,
                        annexb.len(),
                        is_key,
                        pkts
                    );
                }

                let since_first_s =
                    (arrival_ns.saturating_sub(first_rx_ns.unwrap_or(arrival_ns))) as f64 / 1e9;
                if since_first_s >= skip_s {
                    min_scored_n = Some(min_scored_n.map_or(n, |m| m.min(n)));
                    max_scored_n = Some(max_scored_n.map_or(n, |m| m.max(n)));
                    scored_frames.push((n, complete_us, lat_ms, annexb.len()));
                }
            }
        }) {}
        // Exit early cleanly if sender finished and stayed quiet for 1.8s
        if first_rx_ns.is_some() && last_activity.elapsed() > Duration::from_millis(1800) {
            break;
        }
        let left = end_at.saturating_duration_since(Instant::now());
        let wait = engine
            .next_timeout(Instant::now())
            .unwrap_or(Duration::from_millis(5))
            .min(left);
        if !wait.is_zero() {
            poll_deadline(&mut poll, &mut events, wait)?;
        }
    }

    if let Some(ref mut cw) = csv_writer {
        cw.flush()?;
    }
    if let Some(ref mut hw) = h264_writer {
        hw.flush()?;
    }

    let elapsed = t0.elapsed().as_secs_f64().max(0.001);
    let cpu_cores = (proc_cpu_seconds() - cpu0) / elapsed;
    let s = active_cid.and_then(|c| engine.stats(c)).unwrap_or_default();

    let (expected_scored, lost_scored) = match (min_scored_n, max_scored_n) {
        (Some(lo), Some(hi)) if hi >= lo => {
            let exp = hi - lo + 1;
            let got = scored_frames.len() as u64;
            (exp, exp.saturating_sub(got))
        }
        _ => (0, 0),
    };

    let mut lats: Vec<f64> = scored_frames.iter().map(|x| x.2).collect();
    lats.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    // Compute max inter-frame stall & WebRTC-compatible freezes (gap > max(3*frame_ms, 150ms))
    let frame_ms = 1000.0 / fps as f64;
    let freeze_thresh_ms = (3.0 * frame_ms).max(150.0);
    let mut max_stall_ms: f64 = 0.0;
    let mut freeze_count: u64 = 0;
    let mut freeze_total_ms: f64 = 0.0;
    let mut prev_t: Option<u64> = None;
    for &(_, complete_us, _, _) in &scored_frames {
        if let Some(pt) = prev_t {
            let gap_ms = (complete_us.saturating_sub(pt)) as f64 / 1000.0;
            let stall_ms = (gap_ms - frame_ms).max(0.0);
            if stall_ms > max_stall_ms {
                max_stall_ms = stall_ms;
            }
            if gap_ms > freeze_thresh_ms {
                freeze_count += 1;
                freeze_total_ms += gap_ms;
            }
        }
        prev_t = Some(complete_us);
    }

    let json = format!(
        "{{\n  \"role\": \"rx\",\n  \"mode\": \"{}\",\n  \"total_frames_complete\": {},\n  \"scored_expected\": {},\n  \"scored_complete\": {},\n  \"scored_lost\": {},\n  \"delivery_pct\": {:.3},\n  \"latency_ms\": {{\n    \"p50\": {:.2},\n    \"p95\": {:.2},\n    \"p99\": {:.2},\n    \"max\": {:.2}\n  }},\n  \"max_stall_ms\": {:.2},\n  \"freeze_count\": {},\n  \"freeze_total_ms\": {:.2},\n  \"pkts_recv\": {},\n  \"bytes_recv\": {},\n  \"fec_recovered\": {},\n  \"pkts_dropped_late\": {},\n  \"rx_cpu_cores\": {:.4}\n}}\n",
        mode_str,
        total_complete,
        expected_scored,
        scored_frames.len(),
        lost_scored,
        if expected_scored > 0 { 100.0 * scored_frames.len() as f64 / expected_scored as f64 } else { 0.0 },
        pct(&lats, 0.50),
        pct(&lats, 0.95),
        pct(&lats, 0.99),
        pct(&lats, 1.00),
        max_stall_ms,
        freeze_count,
        freeze_total_ms,
        s.pkts_recv,
        s.bytes_recv,
        s.pkts_fec_recovered,
        s.pkts_dropped,
        cpu_cores
    );
    if let Some(p) = summary_path {
        fs::write(p, json)?;
    } else {
        print!("{}", json);
    }
    Ok(())
}
