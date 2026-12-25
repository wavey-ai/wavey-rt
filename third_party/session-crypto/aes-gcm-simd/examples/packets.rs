//! Seals and opens a stream of datagrams the way a transport does: the nonce is
//! the direction and a counter, each direction has its own key, and the header
//! that carries the counter is authenticated.
//!
//! `cargo run -p aes-gcm-simd --example packets`

use aes_gcm_simd::{Aes256Gcm, NONCE_LEN, TAG_LEN};
use std::pin::Pin;

const HEADER: usize = 8;

/// The sending side. It owns the counter, so it cannot use a nonce twice.
struct Sender {
    key: Pin<Box<Aes256Gcm>>,
    next: u64,
}

impl Sender {
    /// Turns `datagram`, a payload with room for the header before it and the
    /// tag after it, into a sealed datagram, in place.
    fn seal(&mut self, datagram: &mut [u8]) {
        let number = self.next;
        // A counter that ran out must not start again under the same key.
        self.next = number.checked_add(1).expect("time for a new key");
        let (header, rest) = datagram.split_at_mut(HEADER);
        let (payload, tag) = rest.split_at_mut(rest.len() - TAG_LEN);
        header.copy_from_slice(&number.to_be_bytes());
        let t = self.key.seal_in_place(nonce(number), header, payload);
        tag.copy_from_slice(&t);
    }
}

struct Receiver {
    key: Pin<Box<Aes256Gcm>>,
    /// GCM does not notice a datagram that arrives twice; this does. (A real
    /// receiver keeps a window, to accept packets that arrive out of order.)
    next: u64,
}

impl Receiver {
    /// Decrypts into `payload` and returns the packet's number, or `None` if
    /// the datagram is too short, not authentic, or a replay.
    fn open(&mut self, datagram: &[u8], payload: &mut Vec<u8>) -> Option<u64> {
        let (header, rest) = datagram.split_first_chunk::<HEADER>()?;
        let (cipher, tag) = rest.split_last_chunk::<TAG_LEN>()?;
        let number = u64::from_be_bytes(*header);
        if number < self.next {
            return None;
        }
        payload.resize(cipher.len(), 0);
        self.key
            .open(nonce(number), header, cipher, payload, tag)
            .ok()?;
        // Only now is the number known to come from the sender.
        self.next = number.checked_add(1)?;
        Some(number)
    }
}

/// 96 bits: four fixed bytes and the packet number.
fn nonce(number: u64) -> [u8; NONCE_LEN] {
    let mut nonce = [0; NONCE_LEN];
    nonce[4..].copy_from_slice(&number.to_be_bytes());
    nonce
}

fn main() {
    // From a key exchange, in a real program; a fixed key is for examples only.
    let secret = [0x42; 32];
    let mut sender = Sender {
        key: Aes256Gcm::new(&secret),
        next: 0,
    };
    let mut receiver = Receiver {
        key: Aes256Gcm::new(&secret),
        next: 0,
    };

    let mut opened = Vec::new();
    for text in ["first", "second", "and a longer third datagram"] {
        let mut datagram = vec![0; HEADER + text.len() + TAG_LEN];
        datagram[HEADER..][..text.len()].copy_from_slice(text.as_bytes());
        sender.seal(&mut datagram);

        let mut damaged = datagram.clone();
        damaged[HEADER] ^= 1;
        assert_eq!(receiver.open(&damaged, &mut opened), None);

        let number = receiver.open(&datagram, &mut opened).expect("authentic");
        println!("{number}: {:?}", String::from_utf8_lossy(&opened));
        assert_eq!(receiver.open(&datagram, &mut opened), None, "a replay");
    }
}
