//! End-to-end tests for the `wavey-rt` Rust client SDK (`Sender`, `Listener`, `Receiver`).

use std::time::Duration;
use wavey_rt::{
    ClientConfig, FeedbackMode, Listener, MediaLane, Priority, RepairTiming, Sender,
};

#[test]
fn sdk_1rtt_contributor_delivers_video_and_audio_frames() {
    let cfg = ClientConfig::for_lane(MediaLane::Video4k, 40);
    let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), cfg.clone()).unwrap();
    let addr = listener.local_addr();

    let sender = Sender::connect(addr, cfg).unwrap();
    let receiver = listener
        .accept_timeout(Duration::from_secs(2))
        .unwrap()
        .expect("listener accepted contributor");

    let keyframe: Vec<u8> = (0..45_000).map(|i| (i * 31 + 7) as u8).collect();
    let pframe: Vec<u8> = (0..18_000).map(|i| (i * 17 + 3) as u8).collect();
    let audio: Vec<u8> = (0..240).map(|i| (i * 5 + 1) as u8).collect();

    let k_id = sender.send_keyframe(keyframe.clone()).unwrap();
    let p_id = sender.send_video(pframe.clone(), false).unwrap();
    let a_id = sender.send_audio(audio.clone()).unwrap();

    let mut got = std::collections::HashMap::new();
    for _ in 0..3 {
        let obj = receiver
            .recv_frame_timeout(Duration::from_secs(2))
            .unwrap()
            .expect("frame delivered");
        got.insert(obj.frame_id, obj);
    }

    let got_k = got.get(&k_id).expect("keyframe");
    assert_eq!(got_k.priority, Priority::Idr);
    assert_eq!(got_k.payload, keyframe);

    let got_p = got.get(&p_id).expect("p-frame");
    assert_eq!(got_p.priority, Priority::Ref);
    assert_eq!(got_p.payload, pframe);

    let got_a = got.get(&a_id).expect("audio frame");
    assert_eq!(got_a.priority, Priority::Audio);
    assert_eq!(got_a.payload, audio);

    sender.close();
    listener.close();
}

#[test]
fn sdk_receiver_reports_as_told() {
    let default = ClientConfig::for_lane(MediaLane::Video4k, 40);
    assert_eq!(default.to_session_config().feedback, FeedbackMode::OnChange);
    let steady = default.with_feedback(FeedbackMode::Steady);
    assert_eq!(steady.to_session_config().feedback, FeedbackMode::Steady);
    let cfg = steady.clone().with_feedback(FeedbackMode::OnChange);
    assert_eq!(cfg.to_session_config().feedback, FeedbackMode::OnChange);

    // Only the receiving end knows.
    let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), cfg).unwrap();
    let sender = Sender::connect(listener.local_addr(), steady).unwrap();
    let receiver = listener
        .accept_timeout(Duration::from_secs(2))
        .unwrap()
        .expect("listener accepted contributor");
    for i in 0..8u8 {
        let id = sender.send_video(vec![i; 9_000], i == 0).unwrap();
        let got = receiver
            .recv_frame_timeout(Duration::from_secs(2))
            .unwrap()
            .expect("frame delivered");
        assert_eq!((got.frame_id, got.payload), (id, vec![i; 9_000]));
    }
    sender.close();
    listener.close();
}

#[test]
fn sdk_repairs_go_where_told() {
    let spread = ClientConfig::for_lane(MediaLane::Video4k, 40);
    assert_eq!(spread.to_session_config().repair_timing, RepairTiming::Spread);
    let frame_end = spread.clone().with_repair_timing(RepairTiming::FrameEnd);
    assert_eq!(
        frame_end.to_session_config().repair_timing,
        RepairTiming::FrameEnd
    );

    // Either end may have it alone.
    for (rx_cfg, tx_cfg) in [(&frame_end, &spread), (&spread, &frame_end)] {
        let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), rx_cfg.clone()).unwrap();
        let sender = Sender::connect(listener.local_addr(), tx_cfg.clone()).unwrap();
        let receiver = listener
            .accept_timeout(Duration::from_secs(2))
            .unwrap()
            .expect("listener accepted contributor");
        for i in 0..8u8 {
            let id = sender.send_video(vec![i; 9_000], i == 0).unwrap();
            let got = receiver
                .recv_frame_timeout(Duration::from_secs(2))
                .unwrap()
                .expect("frame delivered");
            assert_eq!((got.frame_id, got.payload), (id, vec![i; 9_000]));
        }
        sender.close();
        listener.close();
    }
}

#[test]
fn sdk_listener_demuxes_multiple_contributors() {
    let cfg = ClientConfig::for_lane(MediaLane::AudioOpus1ms, 20);
    let listener = Listener::bind("127.0.0.1:0".parse().unwrap(), cfg.clone()).unwrap();
    let addr = listener.local_addr();

    let s1 = Sender::connect(addr, cfg.clone()).unwrap();
    let r1 = listener
        .accept_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    let s2 = Sender::connect(addr, cfg).unwrap();
    let r2 = listener
        .accept_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();

    assert_ne!(r1.conn_id(), r2.conn_id());

    s1.send_audio(b"contributor-one-opus".to_vec()).unwrap();
    s2.send_audio(b"contributor-two-opus".to_vec()).unwrap();

    let f1 = r1
        .recv_frame_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();
    let f2 = r2
        .recv_frame_timeout(Duration::from_secs(2))
        .unwrap()
        .unwrap();

    assert_eq!(f1.payload, b"contributor-one-opus");
    assert_eq!(f2.payload, b"contributor-two-opus");

    s1.close();
    s2.close();
    listener.close();
}
