//! A simulated network for tests: datagrams between numbered nodes that may be lost, delayed,
//! reordered (by jitter) or duplicated, all from a seeded generator so a failure repeats.

/// xorshift64*: small, no dependencies, the same sequence on every machine.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.max(1))
    }
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    /// Uniform in [0, 1).
    pub fn f(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
    pub fn chance(&mut self, p: f64) -> bool {
        self.f() < p
    }
}

/// How bad the network is.
#[derive(Debug, Clone, Copy)]
pub struct Conditions {
    pub loss: f64,
    pub duplicate: f64,
    pub delay_ms: u64,
    /// Up to this much more delay, at random: datagrams overtake each other.
    pub jitter_ms: u64,
}

impl Conditions {
    pub const PERFECT: Conditions = Conditions { loss: 0.0, duplicate: 0.0, delay_ms: 0, jitter_ms: 0 };
    pub fn bad(loss: f64) -> Conditions {
        Conditions { loss, duplicate: 0.05, delay_ms: 40, jitter_ms: 80 }
    }
}

#[derive(Debug)]
struct InFlight {
    at: u64,
    order: u64,
    from: usize,
    to: usize,
    bytes: Vec<u8>,
}

/// Datagrams in flight between nodes 0..n.
#[derive(Debug)]
pub struct SimNet {
    pub cond: Conditions,
    rng: Rng,
    flight: Vec<InFlight>,
    order: u64,
    pub sent: u64,
    pub lost: u64,
}

impl SimNet {
    pub fn new(cond: Conditions, seed: u64) -> SimNet {
        SimNet { cond, rng: Rng::new(seed), flight: Vec::new(), order: 0, sent: 0, lost: 0 }
    }

    pub fn send(&mut self, now: u64, from: usize, to: usize, bytes: Vec<u8>) {
        self.sent += 1;
        if self.rng.chance(self.cond.loss) {
            self.lost += 1;
            return;
        }
        let copies = if self.rng.chance(self.cond.duplicate) { 2 } else { 1 };
        for _ in 0..copies {
            let jitter = if self.cond.jitter_ms > 0 { self.rng.next_u64() % (self.cond.jitter_ms + 1) } else { 0 };
            self.order += 1;
            self.flight.push(InFlight { at: now + self.cond.delay_ms + jitter, order: self.order, from, to, bytes: bytes.clone() });
        }
    }

    /// The datagrams that have arrived by `now`, in arrival order: (from, to, bytes).
    pub fn deliver(&mut self, now: u64) -> Vec<(usize, usize, Vec<u8>)> {
        let mut due: Vec<InFlight> = Vec::new();
        let mut i = 0;
        while i < self.flight.len() {
            if self.flight[i].at <= now {
                due.push(self.flight.swap_remove(i));
            } else {
                i += 1;
            }
        }
        due.sort_by_key(|d| (d.at, d.order));
        due.into_iter().map(|d| (d.from, d.to, d.bytes)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Item, Msg, RelRecv, RelSend};

    /// One reliable channel, node 0 to node 1, over a bad network: every item arrives exactly
    /// once and in order, and the acks (over the same bad network) let the sender forget them.
    fn channel(loss: f64, seed: u64) -> (u64, u64) {
        let mut net = SimNet::new(Conditions::bad(loss), seed);
        let (mut tx, mut rx) = (RelSend::default(), RelRecv::default());
        let mut got = Vec::new();
        let total = 500u16;
        let mut pushed = 0u16;
        let mut now = 0u64;
        while now < 120_000 && (got.len() < total as usize || tx.unacked() > 0) {
            // A burst of items now and then, as nodes and events would come.
            if pushed < total && now % 30 == 0 {
                for _ in 0..3.min(total - pushed) {
                    pushed += 1;
                    tx.push(Item::Event { net: 1, t: now as u32, event: 1, data: pushed.to_le_bytes().to_vec() });
                }
            }
            for m in tx.due(now, 64) {
                net.send(now, 0, 1, m.encode());
            }
            for (_, to, b) in net.deliver(now) {
                match (to, Msg::decode(&b).unwrap()) {
                    (1, Msg::Rel { seq, item }) => got.extend(rx.on_rel(seq, item)),
                    (0, Msg::Ack { upto, mask }) => tx.on_ack(upto, mask),
                    _ => unreachable!(),
                }
            }
            if now % 50 == 0 {
                if let Some(a) = rx.take_ack() {
                    net.send(now, 1, 0, a.encode());
                }
            }
            now += 10;
        }
        let order: Vec<u16> = got
            .iter()
            .map(|it| match it {
                Item::Event { data, .. } => u16::from_le_bytes([data[0], data[1]]),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(order, (1..=total).collect::<Vec<_>>(), "loss {loss}, seed {seed}");
        assert_eq!(tx.unacked(), 0, "loss {loss}: acked in the end");
        (now, tx.resent)
    }

    #[test]
    fn reliable_items_arrive_once_and_in_order_with_10_percent_loss() {
        for seed in 1..=5 {
            let (ms, _) = channel(0.10, seed);
            assert!(ms < 30_000, "took {ms} ms");
        }
    }

    #[test]
    fn reliable_items_arrive_once_and_in_order_with_30_percent_loss() {
        for seed in 1..=5 {
            let (ms, resent) = channel(0.30, seed);
            assert!(ms < 60_000, "took {ms} ms");
            assert!(resent > 0);
        }
    }

    #[test]
    fn the_network_is_repeatable() {
        let run = |seed| {
            let mut n = SimNet::new(Conditions::bad(0.3), seed);
            for i in 0..100u64 {
                n.send(i, 0, 1, vec![i as u8]);
            }
            n.deliver(10_000).into_iter().map(|d| d.2[0]).collect::<Vec<_>>()
        };
        assert_eq!(run(7), run(7));
        assert_ne!(run(7), run(8));
    }
}
