//! Live MPEG-TS over `wavey-rt` CLI (`tx` / `rx`) for real 4K audience viewing.
//!
//! Usage:
//!   # Receiver (pipes recovered MPEG-TS straight to stdout -> ffmpeg LL-HLS or capture file):
//!   live_ts rx --listen 0.0.0.0:9200 --latency-ms 120 --stats-file /tmp/wrt-rx.json | ffmpeg ...
//!
//!   # Sender (loops an indexed clip.ts + clip.ts.idx at 24 fps, or reads MPEG-TS from stdin):
//!   live_ts tx --dest 1.2.3.4:9200 --ts clip.ts --idx clip.ts.idx --loop --latency-ms 120 --stats-file /tmp/wrt-tx.json

use mio::{Events, Poll, Token};
use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use wavey_rt_core::{FecMode, Priority, SessionConfig};
use wavey_rt_mio::{poll_deadline, Engine};

const TS_UNIT: usize = 1316;
const ENGINE_TOKEN: Token = Token(0);

fn arg_val(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn parse_fec(s: &str) -> FecMode {
    match s {
        "off" | "0" => FecMode::Off,
        "adaptive" => FecMode::Adaptive,
        other => other
            .strip_prefix("fixed:")
            .and_then(|v| v.parse::<u32>().ok())
            .map(FecMode::FixedPpm)
            .unwrap_or(FecMode::Adaptive),
    }
}

fn main() -> io::Result<()> {
    let args: Vec<String> = env::args().collect();
    let mode = args.get(1).map(String::as_str).unwrap_or("");
    let latency_ms: u64 = arg_val(&args, "--latency-ms")
        .and_then(|v| v.parse().ok())
        .unwrap_or(120);
    let fec = arg_val(&args, "--fec")
        .map(|s| parse_fec(&s))
        .unwrap_or(FecMode::Adaptive);
    let stats_file = arg_val(&args, "--stats-file").map(PathBuf::from);
    let max_bw_bps: u64 = arg_val(&args, "--maxbw")
        .and_then(|v| v.parse().ok())
        .unwrap_or(500_000_000);
    let duration_s: Option<u64> = arg_val(&args, "--duration-s").and_then(|v| v.parse().ok());

    let cfg = SessionConfig {
        latency_us: latency_ms * 1_000,
        max_payload: TS_UNIT,
        max_bw_bps,
        ring_slots: 32_768,
        fec_mode: fec,
        fec_window: 64,
        protect_critical_frames: true,
        ..SessionConfig::default()
    };

    match mode {
        "tx" => run_tx(&args, cfg, stats_file, duration_s),
        "rx" => run_rx(&args, cfg, stats_file, duration_s),
        _ => {
            eprintln!("Usage: live_ts <tx|rx> [--dest IP:PORT | --listen IP:PORT] [--ts FILE --idx FILE] [--loop] [--latency-ms N] [--stats-file FILE]");
            std::process::exit(2);
        }
    }
}

fn run_tx(
    args: &[String],
    cfg: SessionConfig,
    stats_file: Option<PathBuf>,
    duration_s: Option<u64>,
) -> io::Result<()> {
    let dest: SocketAddr = arg_val(args, "--dest")
        .expect("--dest IP:PORT required")
        .parse()
        .expect("invalid --dest");
    let fps: u64 = arg_val(args, "--fps")
        .and_then(|v| v.parse().ok())
        .unwrap_or(24);
    let do_loop = has_flag(args, "--loop");
    let ts_path = arg_val(args, "--ts");
    let idx_path = arg_val(args, "--idx");

    let mut poll = Poll::new()?;
    let mut events = Events::with_capacity(64);
    let bind: SocketAddr = if dest.is_ipv4() {
        "0.0.0.0:0".parse().unwrap()
    } else {
        "[::]:0".parse().unwrap()
    };
    let mut engine = Engine::bind(poll.registry(), ENGINE_TOKEN, bind, false)?;
    let cid = engine.connect(Instant::now(), dest, cfg);

    // Wait for 1-RTT handshake
    let hs_deadline = Instant::now() + Duration::from_secs(30);
    while !engine.is_connected(cid) && Instant::now() < hs_deadline {
        let now = Instant::now();
        engine.service(now)?;
        let _ = poll.poll(&mut events, Some(Duration::from_millis(5)));
    }
    if !engine.is_connected(cid) {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "wavey-rt handshake timed out",
        ));
    }
    engine.service(Instant::now())?;

    let frames: Vec<Vec<Vec<u8>>> = if let Some(tp) = ts_path {
        let data = fs::read(&tp)?;
        if let Some(ip) = idx_path {
            let idx_str = fs::read_to_string(&ip)?;
            let offs: Vec<usize> = idx_str
                .lines()
                .filter_map(|l| l.split_whitespace().nth(1)?.parse().ok())
                .collect();
            let mut f = Vec::with_capacity(offs.len());
            for (i, &start) in offs.iter().enumerate() {
                let s = if i == 0 { 0 } else { start };
                let e = offs.get(i + 1).copied().unwrap_or(data.len());
                f.push(data[s..e].chunks(TS_UNIT).map(|c| c.to_vec()).collect());
            }
            f
        } else {
            // Chunk into ~24 fps buckets evenly
            let chunks: Vec<Vec<u8>> = data.chunks(TS_UNIT).map(|c| c.to_vec()).collect();
            let per_frame = (chunks.len() / (20 * fps as usize)).max(1);
            chunks.chunks(per_frame).map(|c| c.to_vec()).collect()
        }
    } else {
        // Stdin mode: read 1316-byte chunks continuously
        return run_tx_stdin(
            &mut engine,
            &mut poll,
            &mut events,
            cid,
            stats_file,
            duration_s,
        );
    };

    let t0 = Instant::now();
    let end_at = duration_s.map(|s| t0 + Duration::from_secs(s));
    let mut frame_no = 0u32;
    let mut last_stat = Instant::now();
    let mut last_bytes = 0u64;

    loop {
        for frame_units in &frames {
            if let Some(end) = end_at {
                if Instant::now() >= end {
                    // Linger briefly for final repairs
                    let linger_end = Instant::now() + Duration::from_millis(800);
                    while Instant::now() < linger_end {
                        engine.service(Instant::now())?;
                        let limit = Duration::from_millis(2);
                        poll_deadline(
                            &mut poll,
                            &mut events,
                            engine
                                .next_timeout(Instant::now())
                                .unwrap_or(limit)
                                .min(limit),
                        )?;
                    }
                    return Ok(());
                }
            }
            let due = t0 + Duration::from_nanos(frame_no as u64 * 1_000_000_000 / fps);
            while Instant::now() < due {
                let now = Instant::now();
                engine.service(now)?;
                let left = due.saturating_duration_since(Instant::now());
                let wait = engine
                    .next_timeout(Instant::now())
                    .unwrap_or(left)
                    .min(left);
                if !wait.is_zero() {
                    poll_deadline(&mut poll, &mut events, wait)?;
                }
            }
            let parts = u16::try_from(frame_units.len()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "too many fragments in frame")
            })?;
            let prio = if frame_no.is_multiple_of(24) {
                Priority::Idr
            } else {
                Priority::Ref
            };
            for (p, u) in frame_units.iter().enumerate() {
                while engine
                    .send_unit(Instant::now(), cid, frame_no, p as u16, parts, prio, u)
                    .is_none()
                {
                    engine.service(Instant::now())?;
                    let wait = engine
                        .next_timeout(Instant::now())
                        .unwrap_or(Duration::from_millis(1));
                    poll_deadline(&mut poll, &mut events, wait)?;
                }
                if (p + 1) % 32 == 0 || p + 1 == frame_units.len() {
                    engine.service(Instant::now())?;
                }
            }
            frame_no = frame_no.wrapping_add(1);

            if let Some(ref sf) = stats_file {
                let now = Instant::now();
                if now.duration_since(last_stat) >= Duration::from_millis(500) {
                    if let Some(s) = engine.stats(cid) {
                        let dt = now.duration_since(last_stat).as_secs_f64();
                        let mbps =
                            (s.bytes_sent.saturating_sub(last_bytes)) as f64 * 8.0 / 1e6 / dt;
                        let extra =
                            s.pkts_rexmit + s.repairs_proactive_sent + s.repairs_coded_arq_sent;
                        let ovh = 100.0 * extra as f64 / s.pkts_sent.max(1) as f64;
                        let js = format!(
                            "{{\"role\":\"tx\",\"uptime_s\":{:.1},\"frames\":{},\"pkts_sent\":{},\"pkts_rexmit\":{},\"fec_pro\":{},\"fec_carq\":{},\"overhead_pct\":{:.2},\"rtt_ms\":{:.2},\"bitrate_mbps\":{:.2},\"loss_ppm\":{}}}\n",
                            t0.elapsed().as_secs_f64(),
                            frame_no,
                            s.pkts_sent,
                            s.pkts_rexmit,
                            s.repairs_proactive_sent,
                            s.repairs_coded_arq_sent,
                            ovh,
                            s.srtt_us as f64 / 1000.0,
                            mbps,
                            s.loss_ppm,
                        );
                        let tmp = sf.with_extension("tmp");
                        if fs::write(&tmp, js).is_ok() {
                            let _ = fs::rename(&tmp, sf);
                        }
                        last_bytes = s.bytes_sent;
                        last_stat = now;
                    }
                }
            }
        }
        if !do_loop {
            break;
        }
    }
    let linger_end = Instant::now() + Duration::from_millis(1200);
    while Instant::now() < linger_end {
        engine.service(Instant::now())?;
        let limit = Duration::from_millis(2);
        poll_deadline(
            &mut poll,
            &mut events,
            engine
                .next_timeout(Instant::now())
                .unwrap_or(limit)
                .min(limit),
        )?;
    }
    Ok(())
}

fn run_tx_stdin(
    engine: &mut Engine,
    poll: &mut Poll,
    events: &mut Events,
    cid: u32,
    _stats_file: Option<PathBuf>,
    duration_s: Option<u64>,
) -> io::Result<()> {
    let mut stdin = io::stdin().lock();
    let mut buf = [0u8; TS_UNIT];
    let t0 = Instant::now();
    let end_at = duration_s.map(|s| t0 + Duration::from_secs(s));
    let mut frame_no = 0u32;
    loop {
        if let Some(end) = end_at {
            if Instant::now() >= end {
                break;
            }
        }
        let n = stdin.read(&mut buf)?;
        if n == 0 {
            break;
        }
        while engine
            .send_unit(
                Instant::now(),
                cid,
                frame_no,
                0,
                1,
                Priority::Ref,
                &buf[..n],
            )
            .is_none()
        {
            engine.service(Instant::now())?;
            let wait = engine
                .next_timeout(Instant::now())
                .unwrap_or(Duration::from_millis(1));
            poll_deadline(poll, events, wait)?;
        }
        frame_no = frame_no.wrapping_add(1);
        engine.service(Instant::now())?;
    }
    Ok(())
}

fn run_rx(
    args: &[String],
    cfg: SessionConfig,
    stats_file: Option<PathBuf>,
    duration_s: Option<u64>,
) -> io::Result<()> {
    let listen: SocketAddr = arg_val(args, "--listen")
        .expect("--listen IP:PORT required")
        .parse()
        .expect("invalid --listen");
    let out_path = arg_val(args, "--out").map(PathBuf::from);
    let mut poll = Poll::new()?;
    let mut events = Events::with_capacity(64);
    let mut engine = Engine::bind(poll.registry(), ENGINE_TOKEN, listen, false)?;
    engine.set_listen_config(cfg);

    let mut out_writer: Box<dyn Write> = if let Some(p) = out_path {
        Box::new(io::BufWriter::with_capacity(
            256 * 1024,
            fs::File::create(p)?,
        ))
    } else {
        Box::new(io::BufWriter::with_capacity(64 * 1024, io::stdout().lock()))
    };

    let t0 = Instant::now();
    let end_at = duration_s.map(|s| t0 + Duration::from_secs(s));
    let mut conns: Vec<u32> = Vec::new();
    let mut delivered_pkts = 0u64;
    let mut delivered_bytes = 0u64;
    let mut last_bytes = 0u64;
    let mut last_stat = Instant::now();

    loop {
        let now = Instant::now();
        if let Some(end) = end_at {
            if now >= end {
                break;
            }
        }
        engine.service(now)?;
        while let Some(cid) = engine.pop_accepted() {
            conns.push(cid);
        }
        let mut wrote = false;
        while engine
            .recv_any_with(Instant::now(), |_cid, _meta, data| {
                let _ = out_writer.write_all(data);
                delivered_pkts += 1;
                delivered_bytes += data.len() as u64;
                wrote = true;
            })
            .is_some()
        {}
        if wrote {
            let _ = out_writer.flush();
        }

        if let Some(ref sf) = stats_file {
            let now = Instant::now();
            if now.duration_since(last_stat) >= Duration::from_millis(500) {
                let mut rx_pkts = 0u64;
                let mut fec_rec = 0u64;
                let mut dropped = 0u64;
                let mut rtt_us = 0u32;
                let mut loss_ppm = 0u32;
                for &cid in &conns {
                    if let Some(s) = engine.stats(cid) {
                        rx_pkts += s.pkts_recv;
                        fec_rec += s.pkts_fec_recovered;
                        dropped += s.pkts_dropped;
                        rtt_us = rtt_us.max(s.srtt_us);
                        loss_ppm = loss_ppm.max(s.loss_ppm);
                    }
                }
                let dt = now.duration_since(last_stat).as_secs_f64();
                let mbps = (delivered_bytes.saturating_sub(last_bytes)) as f64 * 8.0 / 1e6 / dt;
                let js = format!(
                    "{{\"role\":\"rx\",\"uptime_s\":{:.1},\"connections\":{},\"delivered_pkts\":{},\"delivered_bytes\":{},\"pkts_recv\":{},\"fec_recovered\":{},\"dropped_pkts\":{},\"rtt_ms\":{:.2},\"bitrate_mbps\":{:.2},\"loss_ppm\":{}}}\n",
                    t0.elapsed().as_secs_f64(),
                    conns.len(),
                    delivered_pkts,
                    delivered_bytes,
                    rx_pkts,
                    fec_rec,
                    dropped,
                    rtt_us as f64 / 1000.0,
                    mbps,
                    loss_ppm,
                );
                let tmp = sf.with_extension("tmp");
                if fs::write(&tmp, js).is_ok() {
                    let _ = fs::rename(&tmp, sf);
                }
                last_bytes = delivered_bytes;
                last_stat = now;
            }
        }

        let wait = engine
            .next_timeout(Instant::now())
            .unwrap_or(Duration::from_millis(10))
            .min(Duration::from_millis(10));
        poll_deadline(&mut poll, &mut events, wait)?;
    }
    let _ = out_writer.flush();
    Ok(())
}
