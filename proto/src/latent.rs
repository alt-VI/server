//! Latent events: a script event sent in pieces at so many bytes a second, so that a large one
//! neither floods a slow link nor holds back what the reliable lane carries after it.
//!
//! The behaviour (a rate per event, [`DEFAULT_RATE`] when none is given) is that of FiveM's
//! TriggerLatentClientEvent / TriggerLatentServerEvent (citizen-resources-core,
//! EventReassemblyComponent.cpp); the code is VI:MP's own, on top of the reliable lane.
//!
//! A [`blob::KIND_LATENT`] blob is one piece: u32 transfer number, u32 total, u32 offset, bytes.
//! The bytes of a transfer's pieces together are a [`blob::KIND_EVENT`] body. The reliable lane
//! hands pieces over once and in order, so a receiver only appends. Pieces are sent only to a
//! peer that answered [`blob::KIND_HELLO_LATENT`].

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use crate::{blob, MAX_DATA};

/// Bytes a second when a script gives none (or 0 or less), as in FiveM.
pub const DEFAULT_RATE: u32 = 25_000;
/// The most bytes of an event in one piece.
pub const MAX_PIECE: usize = 1000;
/// The least bytes in a piece at a low rate (but the last).
const MIN_PIECE: usize = 64;
/// No piece is queued while this many reliable items wait to be acked, so that ordinary events
/// are not stuck behind a latent one.
pub const WINDOW: usize = 128;
/// Transfers a sender works on at once; the others wait their turn.
pub const MAX_ACTIVE: usize = 8;
/// The bytes of all the transfers in progress: what a sender works on, and a receiver holds.
pub const MAX_ACTIVE_BYTES: usize = 2 * blob::MAX_BLOB;
/// The most a sender keeps waiting for one peer.
pub const MAX_QUEUED_BYTES: usize = 8 * blob::MAX_BLOB;
/// The bytes before a piece's data.
pub const PIECE_HEADER: usize = 12;

#[derive(Debug)]
struct Transfer {
    id: u32,
    body: Arc<Vec<u8>>,
    sent: usize,
    rate: u64,
    /// What may go now, in thousandths of a byte.
    credit: u64,
    /// When `credit` was last added to.
    last: Option<u64>,
}

impl Transfer {
    fn piece(&self) -> usize {
        (self.rate as usize / 10).clamp(MIN_PIECE, MAX_PIECE)
    }
}

/// The sending half, one per peer.
#[derive(Debug, Default)]
pub struct Outbox {
    next: u32,
    turn: usize,
    queue: VecDeque<Transfer>,
}

impl Outbox {
    /// Queues a [`blob::KIND_EVENT`] body at `rate` bytes a second (0 or less: [`DEFAULT_RATE`]).
    /// False, and nothing queued: it is empty or over [`blob::MAX_BLOB`], or too much waits already.
    pub fn push(&mut self, body: Arc<Vec<u8>>, rate: i64) -> bool {
        let queued: usize = self.queue.iter().map(|t| t.body.len()).sum();
        if body.is_empty() || body.len() > blob::MAX_BLOB || queued + body.len() > MAX_QUEUED_BYTES {
            return false;
        }
        let rate = if rate <= 0 { DEFAULT_RATE as u64 } else { rate.min(u32::MAX as i64) as u64 };
        self.next = self.next.wrapping_add(1);
        let mut t = Transfer { id: self.next, body, sent: 0, rate, credit: 0, last: None };
        // The first piece goes at once.
        t.credit = t.piece() as u64 * 1000;
        self.queue.push_back(t);
        true
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// The [`blob::KIND_LATENT`] bodies to send now. `unacked`: reliable items in flight to this peer.
    pub fn pump(&mut self, now: u64, unacked: usize) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        // The active ones are the first, and those after it while they fit.
        let (mut active, mut bytes) = (0, 0);
        for t in &self.queue {
            if active == MAX_ACTIVE || (active > 0 && bytes + t.body.len() > MAX_ACTIVE_BYTES) {
                break;
            }
            active += 1;
            bytes += t.body.len();
        }
        if active == 0 {
            return out;
        }
        for t in self.queue.iter_mut().take(active) {
            let elapsed = t.last.map_or(0, |l| now.saturating_sub(l));
            t.last = Some(now);
            // No more than 200 ms of the rate saved up (two pieces at least): no burst after a stall.
            let most = (2 * t.piece() as u64).max(t.rate / 5) * 1000;
            t.credit = t.credit.saturating_add(elapsed.saturating_mul(t.rate)).min(most);
        }
        // Each in turn, a piece at a time; the one that goes first changes from call to call.
        self.turn = self.turn.wrapping_add(1);
        let first = self.turn % active;
        let mut items = unacked;
        loop {
            let mut any = false;
            for k in 0..active {
                if items >= WINDOW {
                    break;
                }
                let t = &mut self.queue[(first + k) % active];
                let n = t.piece().min(t.body.len() - t.sent);
                if n == 0 || t.credit < n as u64 * 1000 {
                    continue;
                }
                let mut b = Vec::with_capacity(PIECE_HEADER + n);
                b.extend_from_slice(&t.id.to_le_bytes());
                b.extend_from_slice(&(t.body.len() as u32).to_le_bytes());
                b.extend_from_slice(&(t.sent as u32).to_le_bytes());
                b.extend_from_slice(&t.body[t.sent..t.sent + n]);
                t.sent += n;
                t.credit -= n as u64 * 1000;
                items += (PIECE_HEADER + n).div_ceil(MAX_DATA);
                out.push(b);
                any = true;
            }
            if !any || items >= WINDOW {
                break;
            }
        }
        self.queue.retain(|t| t.sent < t.body.len());
        out
    }
}

/// The receiving half, one per peer.
#[derive(Debug, Default)]
pub struct Inbox {
    /// transfer number -> (total, what is in).
    parts: HashMap<u32, (usize, Vec<u8>)>,
}

impl Inbox {
    /// A [`blob::KIND_LATENT`] body; the event body once its last piece is in. A piece that does
    /// not follow, or a transfer past the limits, is dropped.
    pub fn push(&mut self, piece: &[u8]) -> Option<Vec<u8>> {
        if piece.len() <= PIECE_HEADER {
            return None;
        }
        let word = |i: usize| u32::from_le_bytes([piece[i], piece[i + 1], piece[i + 2], piece[i + 3]]);
        let (id, total, offset) = (word(0), word(4) as usize, word(8) as usize);
        let data = &piece[PIECE_HEADER..];
        if total > blob::MAX_BLOB {
            self.parts.remove(&id);
            return None;
        }
        if offset == 0 {
            self.parts.remove(&id);
            let held: usize = self.parts.values().map(|p| p.0).sum();
            if self.parts.len() >= 2 * MAX_ACTIVE || held + total > MAX_ACTIVE_BYTES {
                return None;
            }
            self.parts.insert(id, (total, Vec::new()));
        }
        let p = self.parts.get_mut(&id)?;
        if p.0 != total || p.1.len() != offset || offset + data.len() > total {
            self.parts.remove(&id);
            return None;
        }
        p.1.extend_from_slice(data);
        if p.1.len() == total {
            return self.parts.remove(&id).map(|p| p.1);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(n: usize, seed: u8) -> Arc<Vec<u8>> {
        Arc::new((0..n).map(|i| (i as u8).wrapping_add(seed)).collect())
    }

    /// Pumps every 50 ms with everything acked at once; (bodies received, ms taken).
    fn run(out: &mut Outbox, inbox: &mut Inbox) -> (Vec<Vec<u8>>, u64) {
        let (mut got, mut now) = (Vec::new(), 0u64);
        while !out.is_empty() {
            for p in out.pump(now, 0) {
                got.extend(inbox.push(&p));
            }
            now += 50;
            assert!(now < 3_600_000, "never finished");
        }
        (got, now)
    }

    #[test]
    fn arrives_whole_at_the_rate() {
        let (mut out, mut inbox) = (Outbox::default(), Inbox::default());
        let b = body(50_000, 3);
        assert!(out.push(b.clone(), 10_000));
        let (got, ms) = run(&mut out, &mut inbox);
        assert_eq!(got, vec![(*b).clone()]);
        assert!((4_800..=5_200).contains(&ms), "50 000 bytes at 10 000/s took {ms} ms");
    }

    #[test]
    fn no_rate_means_the_default() {
        let (mut out, mut inbox) = (Outbox::default(), Inbox::default());
        assert!(out.push(body(100_000, 0), 0));
        let (got, ms) = run(&mut out, &mut inbox);
        assert_eq!(got.len(), 1);
        assert!((3_800..=4_200).contains(&ms), "100 000 bytes at {DEFAULT_RATE}/s took {ms} ms");
    }

    #[test]
    fn several_at_once_each_at_its_rate() {
        let (mut out, mut inbox) = (Outbox::default(), Inbox::default());
        let (a, b, c) = (body(30_000, 1), body(2_000, 2), body(700, 3));
        assert!(out.push(a.clone(), 10_000) && out.push(b.clone(), 10_000) && out.push(c.clone(), 100));
        let (got, ms) = run(&mut out, &mut inbox);
        assert_eq!(got, vec![(*b).clone(), (*a).clone(), (*c).clone()], "the small fast one first");
        assert!(ms < 8_000, "{ms} ms");
    }

    #[test]
    fn waits_while_the_lane_is_full() {
        let mut out = Outbox::default();
        assert!(out.push(body(100_000, 0), 1_000_000));
        assert!(out.pump(0, WINDOW).is_empty());
        let first = out.pump(1000, 0);
        let items: usize = first.iter().map(|p| p.len().div_ceil(MAX_DATA)).sum();
        assert!(items >= WINDOW && items < WINDOW + 6, "{items} items");
    }

    #[test]
    fn more_than_it_works_on_waits_its_turn() {
        let (mut out, mut inbox) = (Outbox::default(), Inbox::default());
        for i in 0..40 {
            assert!(out.push(body(3_000, i), 1_000_000));
        }
        let (got, _) = run(&mut out, &mut inbox);
        assert_eq!(got.len(), 40);
    }

    #[test]
    fn refuses_what_does_not_fit() {
        let mut out = Outbox::default();
        assert!(!out.push(Arc::new(Vec::new()), 0));
        assert!(!out.push(body(blob::MAX_BLOB + 1, 0), 0));
        for _ in 0..MAX_QUEUED_BYTES / blob::MAX_BLOB {
            assert!(out.push(body(blob::MAX_BLOB, 0), 0));
        }
        assert!(!out.push(body(1, 0), 0));
    }

    #[test]
    fn a_bad_piece_drops_its_transfer() {
        let mut out = Outbox::default();
        let mut inbox = Inbox::default();
        assert!(out.push(body(3_000, 0), 1_000_000));
        let p = out.pump(1000, 0);
        assert_eq!(p.len(), 1, "one piece saved up at first");
        let rest = out.pump(2000, 0);
        assert!(inbox.push(&p[0]).is_none());
        assert!(inbox.push(&rest[1]).is_none(), "a gap");
        assert!(inbox.push(&rest[0]).is_none(), "dropped with it");
        let mut big = vec![0u8; PIECE_HEADER + 1];
        big[4..8].copy_from_slice(&(blob::MAX_BLOB as u32 + 1).to_le_bytes());
        assert!(inbox.push(&big).is_none());
        assert!(inbox.push(&[1, 2, 3]).is_none());
    }
}
