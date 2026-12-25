//! `wavey-rt-core`: pure sans-I/O broadcast-grade real-time video transport.
//!
//! Combines:
//! - SIMD-accelerated `GF(2^8)` arithmetic ([`gf256`])
//! - Systematic sliding-window convolutional RLNC FEC + domino Gaussian elimination ([`fec`])
//! - Frame-native media framing with instant tail-loss detection & priority ([`wire`])
//! - 1-RTT hybrid X25519 + FIPS 203 ML-KEM-768 + BLAKE3 + AES-256-GCM PQC crypto with stateless retry cookies ([`crypto`])
//! - Native Connection-ID multipath bonding ([`path`])
//! - Asymmetric RTT + 1-second min-delay crystal drift ([`rtt`])
//! - Exact rational integer pacing with zero-quantum repairs ([`pacer`])

pub mod crypto;
pub mod fec;
pub mod gf256;
pub mod pacer;
pub mod path;
pub mod payload;
pub mod rtt;
pub mod session;
pub mod wire;

pub use crypto::{
    hybrid_encapsulate, hybrid_encapsulate_authenticated, CookieKey, EphemeralKeypair,
    HybridKeypair, IdentityCert, IdentityKeypair, IdentityPublicKey, RootCaKeypair,
    RootCaPublicKey, SessionCrypto, MLDSA65_PK_LEN, MLDSA65_SIG_LEN, MLKEM768_CT_LEN,
    MLKEM768_EK_LEN, SLH128S_PK_LEN, SLH128S_SIG_LEN,
};
pub use fec::{FecDecoder, SourceMeta};
pub use path::{PathManager, PathPolicy};
pub use payload::SharedPayload;
pub use session::{
    Arrival, DeliveredPacket, DeliveryMode, FecMode, FeedbackMode, OptimizeFor, SendError, Session,
    SessionConfig, SessionLimits, SessionStats,
};
pub use wire::{Priority, DEFAULT_MTU_PAYLOAD};
