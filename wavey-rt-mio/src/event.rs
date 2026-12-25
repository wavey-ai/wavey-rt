//! Events of an engine and its limits.

use crate::room::Refusal;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;
use wavey_rt_core::CloseReason;

/// Unread events that the engine keeps. It drops the oldest event above this
/// number, so an application that reads no events has bounded memory.
const MAX_EVENTS: usize = 16_384;
/// Unread `HelloRefused` and `SendFailed` events. The engine drops a new one
/// above this number. They are counts, and they must not take the place of an
/// event that ends a session.
const MAX_NOTES: usize = 1_024;
/// Different refused callers that the engine reports in one second.
const REFUSED_PER_SECOND: usize = 16;
const SECOND_US: u64 = 1_000_000;
/// Source addresses that the hello limit follows in one second.
const MAX_SOURCES: usize = 4_096;

/// Change in the life of a session. The number is the local connection ID.
///
/// Each dialed or accepted session ends with one `Closed`, unless the
/// application calls `remove_session`. An event before it gives the reason,
/// unless the application called `close`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// The listener made a session for a caller. In a room, the caller has
    /// not yet proved that it has the session keys.
    Accepted(u32),
    /// The session is open. A dial of this node was successful, or the first
    /// authenticated packet of the peer arrived. In a room, the event of a
    /// dial shows that the peer has the open session too. A dial that answered
    /// the hello of the peer is the exception. Its end opens first, and the
    /// peer needs one more packet.
    Connected(u32),
    /// The listener of a room refused the dial.
    Refused(u32, Refusal),
    /// The engine removed the session. The connection ID is not valid now.
    Closed(u32),
    /// The peer closed the session. The media that arrived before stays
    /// readable. `Closed` follows when the application has read it and the
    /// reports of `pop_given_up`, or after twice the recovery budget plus 2 s.
    /// In a room, this event comes without `Connected` if the peer closed the
    /// session before it was open.
    ClosedByPeer(u32, CloseReason),
    /// No new authenticated packet arrived for the idle timeout. In a room,
    /// packets that somebody held do not count as new. `Closed` follows.
    PeerLost(u32),
    /// The session did not open. `Closed` follows. In a room, the engine first
    /// tells the peer, for twice the recovery budget plus 2 s at most.
    ConnectFailed(u32, ConnectError),
    /// The socket did not accept datagrams for this peer. The session
    /// continues. The engine reports this once per second at most.
    SendFailed(u32, io::ErrorKind),
    /// The listener ignored or refused a hello from this address. The engine
    /// reports each address once per second at most.
    HelloRefused(SocketAddr, HelloError),
}

/// Why a session did not open.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ConnectError {
    /// No answer arrived. A listener with a different hello key also gives
    /// no answer.
    NoAnswer,
    /// The peer sent a hello, but no authenticated packet. It has a different
    /// `psk`, it removed the session, or its packets were lost.
    Unauthenticated,
    /// The caller proved its keys when the listener had no free link.
    Full,
}

/// Why a listener did not make a session for a hello.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HelloError {
    /// The caller has no room key or a different one. A listener without a
    /// room reports this for a caller with a room.
    WrongKey,
    /// The caller has this hello version, which the listener does not support.
    Version(u8),
    /// Payload limit, FEC, delivery mode or encryption are different.
    Settings,
    /// The listener has no free link.
    Full,
    /// The source address sent more hellos than the limit.
    TooMany,
}

/// Number of client hellos for each result since the engine started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HelloStats {
    pub accepted: u64,
    /// Copies of a hello that has a session.
    pub repeated: u64,
    pub wrong_key: u64,
    pub wrong_version: u64,
    pub wrong_settings: u64,
    /// Recorded hellos, and hellos that this node sent. The listener remembers
    /// their client keys.
    pub replayed: u64,
    pub full: u64,
    /// Hellos above the limit of their source address. In a room, also hellos
    /// that arrive before a place is free. These give no event.
    pub too_many: u64,
    /// Hellos of a peer that this node dials at the same time.
    pub crossed: u64,
}

/// Time limits of each session. The default has no limit and no keepalive.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Lifecycle {
    /// A dial fails after this time. With `None`, a dial repeats its hello
    /// with no limit, and in a room it fails after 3 s.
    pub connect_timeout: Option<Duration>,
    /// A session is lost after this time without a new authenticated packet.
    /// The peer must send media or keepalives at a shorter interval.
    pub idle_timeout: Option<Duration>,
    /// The engine sends a keepalive packet when it sent nothing for this
    /// time. The packet also keeps a NAT mapping open. The minimum is 1 ms.
    pub keepalive: Option<Duration>,
}

/// Limits of a listener. The default has no limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ListenLimits {
    /// Accepted sessions without an authenticated packet. For a new caller,
    /// the listener removes the oldest one of the source that has the most.
    /// In a room, each one keeps its place for 200 ms.
    /// The same number limits the accepted sessions that are closed and that
    /// the engine still holds. In a room, `None` is the larger value of 8 and
    /// `max_links`.
    pub max_half_open: Option<usize>,
    /// Life of an accepted session without an authenticated packet. In a
    /// room, `None` is 2 s. Outside a room, a caller sends its first
    /// authenticated packet with its first media or keepalive.
    pub half_open_timeout: Option<Duration>,
    /// New sessions in one second for one IPv4 address or one IPv6 /64
    /// network. A copy of a hello that has a session is always answered.
    pub hellos_per_source: Option<u32>,
}

#[derive(Default)]
pub(crate) struct Events {
    queue: VecDeque<Event>,
    /// `HelloRefused` and `SendFailed` events in the queue.
    notes: usize,
    /// An event arrived after the last call of `mark_served`.
    is_new: bool,
    /// Refused callers of the current second.
    refused: Vec<(SocketAddr, HelloError)>,
    refused_from_us: u64,
}

fn is_note(e: &Event) -> bool {
    matches!(e, Event::HelloRefused(..) | Event::SendFailed(..))
}

impl Events {
    /// Adds an event. Returns the event that lost its place.
    pub fn push(&mut self, e: Event) -> Option<Event> {
        if is_note(&e) {
            if self.notes == MAX_NOTES {
                return Some(e);
            }
            self.notes += 1;
        }
        let dropped = if self.queue.len() == MAX_EVENTS {
            self.pop()
        } else {
            None
        };
        self.queue.push_back(e);
        self.is_new = true;
        dropped
    }

    pub fn pop(&mut self) -> Option<Event> {
        let e = self.queue.pop_front()?;
        self.notes -= usize::from(is_note(&e));
        Some(e)
    }

    /// The application reads the events after each pass.
    pub fn mark_served(&mut self) {
        self.is_new = false;
    }

    /// True while an event waits that no pass announced.
    pub fn needs_pass(&self) -> bool {
        self.is_new && !self.queue.is_empty()
    }

    /// Reports a refused hello. A flood gives a bounded number of events.
    /// Returns the event that lost its place.
    pub fn refused(&mut self, now: u64, from: SocketAddr, why: HelloError) -> Option<Event> {
        if now.saturating_sub(self.refused_from_us) >= SECOND_US {
            self.refused.clear();
            self.refused_from_us = now;
        }
        if self.refused.len() < REFUSED_PER_SECOND && !self.refused.contains(&(from, why)) {
            self.refused.push((from, why));
            return self.push(Event::HelloRefused(from, why));
        }
        None
    }

    pub fn forget(&mut self, conn_id: u32) {
        self.queue.retain(|e| match *e {
            Event::Accepted(id)
            | Event::Connected(id)
            | Event::Refused(id, _)
            | Event::Closed(id)
            | Event::ClosedByPeer(id, _)
            | Event::PeerLost(id)
            | Event::ConnectFailed(id, _)
            | Event::SendFailed(id, _) => id != conn_id,
            Event::HelloRefused(..) => true,
        });
        self.notes = self.queue.iter().filter(|e| is_note(e)).count();
    }
}

/// One IPv4 address, or one IPv6 /64 network.
pub(crate) fn network(from: IpAddr) -> IpAddr {
    match from.to_canonical() {
        IpAddr::V6(a) => {
            let mut o = a.octets();
            o[8..].fill(0);
            IpAddr::from(o)
        }
        v4 => v4,
    }
}

/// Counts the new sessions of each source address in one second.
#[derive(Default)]
pub(crate) struct Sources {
    from_us: u64,
    count: HashMap<IpAddr, u32>,
}

impl Sources {
    /// Counts one hello. Returns false above `limit`.
    pub fn admit(&mut self, now: u64, from: IpAddr, limit: u32) -> bool {
        if now.saturating_sub(self.from_us) >= SECOND_US {
            self.count.clear();
            self.from_us = now;
        }
        let source = network(from);
        // A flood from very many addresses needs `max_half_open`.
        if self.count.len() == MAX_SOURCES && !self.count.contains_key(&source) {
            return true;
        }
        let n = self.count.entry(source).or_default();
        *n = n.saturating_add(1);
        *n <= limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_queue_keeps_the_newest_events() {
        let mut q = Events::default();
        for i in 0..MAX_EVENTS as u32 + 10 {
            let dropped = q.push(Event::Closed(i));
            let first = (i as usize) < MAX_EVENTS;
            assert_eq!(dropped.is_none(), first, "each lost event has a report");
        }
        assert!(matches!(q.pop(), Some(Event::Closed(10))));
        assert_eq!(std::iter::from_fn(|| q.pop()).count(), MAX_EVENTS - 1);
    }

    #[test]
    fn notes_do_not_take_the_place_of_other_events() {
        let mut q = Events::default();
        q.push(Event::Closed(1));
        for i in 0..3 * MAX_EVENTS as u32 {
            q.push(Event::SendFailed(i, io::ErrorKind::Other));
        }
        assert_eq!(q.queue.len(), 1 + MAX_NOTES);
        assert!(q.needs_pass());
        q.mark_served();
        assert!(!q.needs_pass());
        assert_eq!(q.pop(), Some(Event::Closed(1)));
        assert!(matches!(q.pop(), Some(Event::SendFailed(0, _))));
        q.forget(5);
        q.push(Event::Closed(2));
        q.push(Event::SendFailed(9, io::ErrorKind::Other));
        assert_eq!(std::iter::from_fn(|| q.pop()).count(), MAX_NOTES);
        assert_eq!((q.notes, q.needs_pass()), (0, false));
    }

    #[test]
    fn a_flood_of_refused_hellos_gives_few_events() {
        let mut q = Events::default();
        let addr = |port| SocketAddr::from(([10, 0, 0, 1], port));
        for i in 0..5_000u32 {
            q.refused(1, addr(i as u16), HelloError::WrongKey);
            q.refused(1, addr(1), HelloError::WrongKey);
        }
        assert_eq!(std::iter::from_fn(|| q.pop()).count(), 16);
        q.refused(1_000_001, addr(1), HelloError::WrongKey);
        assert!(q.pop().is_some());
    }

    #[test]
    fn the_source_limit_uses_one_address_or_one_network() {
        let ip = |s: &str| s.parse().unwrap();
        let mut s = Sources::default();
        assert!(s.admit(0, ip("10.0.0.1"), 2));
        assert!(s.admit(1, ip("::ffff:10.0.0.1"), 2));
        assert!(!s.admit(2, ip("10.0.0.1"), 2));
        assert!(s.admit(3, ip("10.0.0.2"), 2));
        assert!(s.admit(4, ip("2001:db8::1"), 1));
        assert!(!s.admit(5, ip("2001:db8::2"), 1));
        assert!(s.admit(6, ip("2001:db8:0:1::1"), 1));
        assert!(s.admit(1_000_000, ip("10.0.0.1"), 2));
    }
}
