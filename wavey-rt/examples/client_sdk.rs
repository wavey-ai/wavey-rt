//! Minimal `wavey-rt` Rust client SDK example: one contributor pushing a 4K
//! keyframe, a P-frame, and an audio frame to a local listener over 1-RTT UDP.

use std::time::Duration;
use wavey_rt::{ClientConfig, Listener, MediaLane, Sender};

fn main() -> std::io::Result<()> {
    let cfg = ClientConfig::for_lane(MediaLane::Video4k, 60);
    let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), cfg.clone())?;
    let addr = listener.local_addr();

    let sender = Sender::connect(addr, cfg)?;
    let receiver = listener.accept_timeout(Duration::from_secs(2))?.unwrap();

    sender.send_keyframe(vec![0x47; 48_000])?;
    sender.send_video(vec![0x11; 16_000], false)?;
    sender.send_audio(vec![0xAA; 160])?;

    for _ in 0..3 {
        let frame = receiver
            .recv_frame_timeout(Duration::from_secs(2))?
            .unwrap();
        println!(
            "received frame_id={} priority={:?} bytes={} fec_healed={}",
            frame.frame_id,
            frame.priority,
            frame.payload.len(),
            frame.fec_healed_frags
        );
    }

    sender.close();
    listener.close();
    Ok(())
}
