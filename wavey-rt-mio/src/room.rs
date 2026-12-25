//! Room key of a group of peers: the proof in each hello, the REJECT
//! datagram and the memory of client keys. `docs/PROTOCOL.md`, section 7,
//! gives the bytes.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use subtle::ConstantTimeEq;
use wavey_rt_core::wire::{COMMON_HDR_LEN, HANDSHAKE_PAYLOAD_LEN};
use wavey_rt_core::SessionConfig;

/// Version of the hello that this revision sends.
pub(crate) const VERSION: u8 = 1;
/// Smallest limit for accepted sessions without an authenticated packet.
pub(crate) const MIN_HALF_OPEN: usize = 8;
/// Life of an accepted session without an authenticated packet.
pub(crate) const HALF_OPEN_US: u64 = 2_000_000;
/// Limit for one dial in a room.
pub(crate) const DIAL_US: u64 = 3_000_000;
/// Time in which no other hello takes the place of a hello. The first encrypted
/// packet of the caller needs one round trip.
pub(crate) const HOLD_US: u64 = 200_000;
/// Client public keys that a node remembers. One recorded hello makes one
/// session at most while the node remembers its key.
const MEMORY: usize = 16_384;
/// New sessions in one interval. Each one needs about 0.2 ms, and the media of
/// all sessions waits for it. A caller sends its hello again.
const NEW_SESSIONS: u32 = 8;
const NEW_SESSIONS_US: u64 = 5_000;

const HELLO_LEN: usize = COMMON_HDR_LEN + HANDSHAKE_PAYLOAD_LEN;
const VERSION_AT: usize = COMMON_HDR_LEN + 33;
const PROOF_AT: usize = COMMON_HDR_LEN + 40;
const PROOF_LEN: usize = 24;

const REJECT: u8 = 0xC1;
pub(crate) const REJECT_LEN: usize = 24;

/// Keys of a room. The application derives both from its room secret.
#[derive(Clone)]
pub struct RoomKeys {
    /// Goes into the key derivation of the session handshake.
    pub psk: [u8; 32],
    /// Proves in each hello that the sender is a member of the room.
    pub hello: [u8; 32],
}

impl std::fmt::Debug for RoomKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RoomKeys(<redacted>)")
    }
}

impl RoomKeys {
    /// Session settings that all nodes of a room share. A listener uses a
    /// `latency_us` of 5,000. A session uses the larger value of its two ends.
    pub fn session_config(latency_us: u64) -> SessionConfig {
        SessionConfig {
            max_payload: 1_176,
            max_bw_bps: 0,
            ..SessionConfig::mesh_audio(latency_us)
        }
    }
}

/// Why a listener refused a dial.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refusal {
    /// The listener supports the hello versions `low` to `high`.
    Version { low: u8, high: u8 },
    /// The listener has no free link.
    Full,
}

fn proof(key: &[u8; 32], hello: &[u8]) -> [u8; PROOF_LEN] {
    let mut h = blake3::Hasher::new_keyed(key);
    h.update(&hello[..PROOF_AT]);
    h.update(&[0; PROOF_LEN]);
    h.update(&hello[PROOF_AT + PROOF_LEN..]);
    let mut out = [0; PROOF_LEN];
    out.copy_from_slice(&h.finalize().as_bytes()[..PROOF_LEN]);
    out
}

/// Writes the version and the proof into a complete hello datagram.
pub(crate) fn sign(key: &[u8; 32], version: u8, hello: &mut [u8]) {
    hello[VERSION_AT] = version;
    hello[VERSION_AT + 1..PROOF_AT].fill(0);
    let p = proof(key, hello);
    hello[PROOF_AT..PROOF_AT + PROOF_LEN].copy_from_slice(&p);
}

pub(crate) fn verify(key: &[u8; 32], hello: &[u8]) -> bool {
    hello.len() >= HELLO_LEN
        && bool::from(proof(key, hello).ct_eq(&hello[PROOF_AT..PROOF_AT + PROOF_LEN]))
}

pub(crate) fn version(hello: &[u8]) -> u8 {
    hello[VERSION_AT]
}

/// True for a hello that has a version or a proof in the reserved bytes.
pub(crate) fn is_room_hello(cookie: &[u8; 32]) -> bool {
    cookie[1..].iter().any(|&b| b != 0)
}

fn reject_mac(key: &[u8; 32], head: &[u8], client: &[u8; 32]) -> [u8; 16] {
    let mut h = blake3::Hasher::new_keyed(key);
    h.update(head);
    h.update(client);
    let mut out = [0; 16];
    out.copy_from_slice(&h.finalize().as_bytes()[..16]);
    out
}

/// REJECT for the caller with connection ID `caller` and X25519 key `client`.
pub(crate) fn reject(
    key: &[u8; 32],
    versions: (u8, u8),
    why: Refusal,
    caller: u32,
    client: &[u8; 32],
) -> [u8; REJECT_LEN] {
    let mut d = [0; REJECT_LEN];
    d[0] = REJECT;
    d[1] = match why {
        Refusal::Version { .. } => 1,
        Refusal::Full => 2,
    };
    (d[2], d[3]) = versions;
    d[4..8].copy_from_slice(&caller.to_be_bytes());
    let mac = reject_mac(key, &d[..8], client);
    d[8..].copy_from_slice(&mac);
    d
}

pub(crate) fn is_reject(d: &[u8]) -> bool {
    d.len() == REJECT_LEN && d[0] == REJECT
}

/// Connection ID of the caller in a REJECT.
pub(crate) fn reject_caller(d: &[u8]) -> u32 {
    u32::from_be_bytes([d[4], d[5], d[6], d[7]])
}

/// The reason in a REJECT with a correct MAC.
pub(crate) fn open_reject(key: &[u8; 32], d: &[u8], client: &[u8; 32]) -> Option<Refusal> {
    if !is_reject(d) || !bool::from(reject_mac(key, &d[..8], client).ct_eq(&d[8..])) {
        return None;
    }
    match d[1] {
        1 => Some(Refusal::Version {
            low: d[2],
            high: d[3],
        }),
        2 => Some(Refusal::Full),
        _ => None,
    }
}

/// Newest client public keys.
#[derive(Default)]
struct Memory {
    keys: HashSet<[u8; 32]>,
    /// The same keys, oldest first.
    order: VecDeque<[u8; 32]>,
}

impl Memory {
    fn contains(&self, key: &[u8; 32]) -> bool {
        self.keys.contains(key)
    }
    fn add(&mut self, key: [u8; 32]) {
        if !self.keys.insert(key) {
            return;
        }
        if self.order.len() == MEMORY {
            if let Some(old) = self.order.pop_front() {
                self.keys.remove(&old);
            }
        }
        self.order.push_back(key);
    }
}

/// Room state of an engine.
pub(crate) struct Room {
    pub keys: Arc<RoomKeys>,
    pub max_links: usize,
    /// Lowest and highest hello version that this node accepts.
    pub versions: (u8, u8),
    /// Version in the hellos of this node.
    pub version: u8,
    memory: Memory,
    /// Start of the interval and its new sessions.
    new_sessions: (u64, u32),
}

impl Room {
    pub fn new(keys: RoomKeys, max_links: usize) -> Self {
        Self {
            keys: Arc::new(keys),
            max_links,
            versions: (VERSION, VERSION),
            version: VERSION,
            memory: Memory::default(),
            new_sessions: (0, 0),
        }
    }

    pub fn has_keys(&self, keys: &RoomKeys) -> bool {
        bool::from(self.keys.psk.ct_eq(&keys.psk) & self.keys.hello.ct_eq(&keys.hello))
    }

    pub fn supports(&self, version: u8) -> bool {
        (self.versions.0..=self.versions.1).contains(&version)
    }

    pub fn has_seen(&self, client: &[u8; 32]) -> bool {
        self.memory.contains(client)
    }

    /// Counts one new session. Returns false above the limit.
    pub fn admit(&mut self, now: u64) -> bool {
        let (from, count) = &mut self.new_sessions;
        if now.saturating_sub(*from) >= NEW_SESSIONS_US {
            (*from, *count) = (now, 0);
        }
        *count += 1;
        *count <= NEW_SESSIONS
    }

    /// Limit for accepted sessions without an authenticated packet. All links
    /// of a node can start at the same time.
    pub fn half_open_limit(&self) -> usize {
        self.max_links.max(MIN_HALF_OPEN)
    }

    pub fn remember(&mut self, client: [u8; 32]) {
        self.memory.add(client);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex<const N: usize>(s: &str) -> [u8; N] {
        assert_eq!(s.len(), 2 * N);
        std::array::from_fn(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
    }

    /// `hello` and `reject` of the room protocol vectors.
    const KEY: &str = "1d3d826e843b676e1eda534086c4df355416c5787e91821260396c7619eb05b8";
    const HEAD: &str = "580004ec00000000000000000001e240404142434445464748494a4b4c4d4e4f\
        505152535455565758595a5b5c5d5e5f01010000000000000000000000000000\
        00000000000000000000000000000000000013880498000301020304";
    const PROOF: &str = "ff2b9a0bc7bb196296f74bf032320c661d7565c54c7df75d";
    const REJECT_HEX: &str = "c101010101020304eb0f2671c257a45e142a7bd4db039006";

    fn vector() -> Vec<u8> {
        let mut d = hex::<92>(HEAD).to_vec();
        d.extend((92..1_276).map(|i| (i % 251) as u8));
        d
    }

    #[test]
    fn the_hello_vector_is_equal() {
        let key = hex::<32>(KEY);
        let plain = vector();
        let mut d = plain.clone();
        // The caller of `sign` leaves other values in the reserved bytes.
        d[49..80].fill(0xAA);
        sign(&key, 1, &mut d);
        assert_eq!(d[..56], plain[..56]);
        assert_eq!(d[56..80], hex::<24>(PROOF));
        assert_eq!(d[80..], plain[80..]);
        assert!(verify(&key, &d));
        assert_eq!(version(&d), 1);
        for at in 0..d.len() {
            d[at] ^= 1;
            assert!(!verify(&key, &d), "byte {at}");
            d[at] ^= 1;
        }
        for len in 0..d.len() {
            assert!(!verify(&key, &d[..len]), "length {len}");
        }
        let mut other = key;
        other[31] ^= 1;
        assert!(!verify(&other, &d));
    }

    #[test]
    fn the_reject_vector_is_equal() {
        let key = hex::<32>(KEY);
        let client: [u8; 32] = std::array::from_fn(|i| 0x40 + i as u8);
        assert_eq!(vector()[16..48], client);
        let why = Refusal::Version { low: 1, high: 1 };
        let mut d = reject(&key, (1, 1), why, 0x0102_0304, &client);
        assert_eq!(d, hex::<24>(REJECT_HEX));
        assert!(is_reject(&d));
        assert_eq!(d[0] >> 6, 0b11);
        assert_eq!(reject_caller(&d), 0x0102_0304);
        assert_eq!(open_reject(&key, &d, &client), Some(why));
        for at in 0..d.len() {
            d[at] ^= 1;
            assert_eq!(open_reject(&key, &d, &client), None, "byte {at}");
            d[at] ^= 1;
        }
        for len in 0..d.len() {
            assert_eq!(open_reject(&key, &d[..len], &client), None);
        }
        assert_eq!(open_reject(&key, &d, &[0; 32]), None);
        let full = reject(&key, (1, 1), Refusal::Full, 7, &client);
        assert_eq!(full[1..4], [2, 1, 1]);
        assert_eq!(open_reject(&key, &full, &client), Some(Refusal::Full));
    }

    #[test]
    fn the_memory_keeps_the_newest_keys() {
        let key = |i: usize| {
            let mut k = [0; 32];
            k[..8].copy_from_slice(&i.to_be_bytes());
            k
        };
        let mut m = Memory::default();
        for i in 0..MEMORY + 300 {
            m.add(key(i));
            // A key that is known takes no place.
            m.add(key(i));
        }
        assert_eq!((m.order.len(), m.keys.len()), (MEMORY, MEMORY));
        assert!(!m.contains(&key(299)));
        assert!((300..MEMORY + 300).all(|i| m.contains(&key(i))));
    }

    #[test]
    fn the_limit_of_new_sessions_starts_again_after_its_interval() {
        let keys = RoomKeys {
            psk: [1; 32],
            hello: [2; 32],
        };
        let mut r = Room::new(keys, 16);
        for now in [0, 60_000_000, 60_005_000] {
            assert!((0..8).all(|i| r.admit(now + i * 600)));
            assert!(!r.admit(now + 4_999));
        }
    }

    #[test]
    fn the_keys_do_not_appear_in_debug_text() {
        let k = RoomKeys {
            psk: [0x5A; 32],
            hello: [0x5A; 32],
        };
        assert_eq!(format!("{k:?}"), "RoomKeys(<redacted>)");
    }
}
