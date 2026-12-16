//! `wavey-rt-core`: pure sans-I/O broadcast-grade real-time video transport.
//!
//! Combines:
//! - SIMD-accelerated `GF(2^8)` arithmetic ([`gf256`])
//! - Systematic sliding-window convolutional RLNC FEC + domino Gaussian elimination ([`fec`])
//! - Frame-native media framing with instant tail-loss detection & priority ([`wire`])
//! - 1-RTT X25519 + BLAKE3 + AES-128-GCM crypto with stateless retry cookies ([`crypto`])
//! - Native Connection-ID multipath bonding ([`path`])
//! - Asymmetric RTT + 1-second min-delay crystal drift ([`rtt`])
//! - Exact rational integer pacing with zero-quantum repairs ([`pacer`])

pub mod crypto;
pub mod fec;
pub mod gf256;
pub mod pacer;
pub mod path;
pub mod rtt;
pub mod session;
pub mod wire;

pub use crypto::{CookieKey, EphemeralKeypair, SessionCrypto};
pub use fec::{FecDecoder, SourceMeta};
pub use path::{PathManager, PathPolicy};
pub use session::{
    DeliveredPacket, DeliveryMode, FecMode, SendError, Session, SessionConfig, SessionStats,
};
pub use wire::{Priority, DEFAULT_MTU_PAYLOAD};
