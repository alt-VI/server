//! How many events a client may send (TriggerServerEvent), with FiveM's limiters, defaults, convars
//! and drop messages.
//!
//! Ported from FiveM (https://github.com/citizenfx/fivem), commit 3853323:
//! code/components/citizen-server-instance/include/KeyedRateLimiter.h (the keyed token buckets), and
//! the limits of code/components/citizen-server-impl/src/packethandlers/ServerEventPacketHandler.cpp
//! and src/ServerResources.cpp (LimitEvent).
//! Copyright (c) the CitizenFX contributors. FiveM publishes these files under the GNU Library General
//! Public License, version 2; they are taken here, as its section 3 allows, under the GNU General
//! Public License, version 3 or later.
//!
//! Modified for VI:MP: written in Rust; the token bucket (folly::TokenBucket there) is VI:MP's own;
//! the cooldown mode, the key mangling of addresses and the LRU of 4000 keys are left out (a key is
//! a player here, forgotten when it leaves).

use std::collections::HashMap;
use std::hash::Hash;
use std::net::IpAddr;

/// Tokens a second and the most saved up.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rate {
    pub rate: f64,
    pub burst: f64,
}

#[derive(Debug)]
struct Bucket {
    tokens: f64,
    /// When `tokens` was last added to, in ms.
    at: u64,
}

/// One token bucket per key, all at the same rate.
#[derive(Debug)]
pub struct KeyedRateLimiter<K> {
    rate: Rate,
    buckets: HashMap<K, Bucket>,
}

impl<K: Hash + Eq + Copy> KeyedRateLimiter<K> {
    pub fn new(rate: f64, burst: f64) -> Self {
        KeyedRateLimiter { rate: Rate { rate, burst }, buckets: HashMap::new() }
    }

    pub fn rate(&self) -> Rate {
        self.rate
    }

    /// A new rate and burst (the convars): 0.01 or less is ignored; a change starts every bucket full.
    pub fn update(&mut self, rate: f64, burst: f64) {
        if !(rate > 0.01 && burst > 0.01) || (Rate { rate, burst }) == self.rate {
            return;
        }
        self.rate = Rate { rate, burst };
        self.buckets.clear();
    }

    /// Takes `n` tokens of `key`'s bucket; false (and nothing taken) when it holds fewer.
    pub fn consume(&mut self, key: K, n: f64, now: u64) -> bool {
        let r = self.rate;
        // A bucket starts full.
        let b = self.buckets.entry(key).or_insert(Bucket { tokens: r.burst, at: now });
        b.tokens = (b.tokens + now.saturating_sub(b.at) as f64 / 1000.0 * r.rate).min(r.burst);
        b.at = now;
        if b.tokens < n {
            return false;
        }
        b.tokens -= n;
        true
    }

    pub fn forget(&mut self, key: K) {
        self.buckets.remove(&key);
    }

    /// Forgets the buckets not used for `idle_ms` (they would be full again).
    pub fn prune(&mut self, now: u64, idle_ms: u64) {
        self.buckets.retain(|_, b| now.saturating_sub(b.at) < idle_ms);
    }
}

/// What to do with an event a client sent.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    Take,
    /// Over its rate: this event is thrown away.
    Ignore,
    /// Far over it: the client is put out with this reason.
    Drop(String),
}

/// FiveM's three limiters of events from clients: `netEvent`, `netEventFlood` and `netEventSize`
/// (bytes of name and arguments). Each is set with `rateLimiter_<name>_rate` and `_burst`.
#[derive(Debug)]
pub struct EventLimits {
    event: KeyedRateLimiter<u16>,
    flood: KeyedRateLimiter<u16>,
    size: KeyedRateLimiter<u16>,
}

impl Default for EventLimits {
    fn default() -> Self {
        EventLimits {
            event: KeyedRateLimiter::new(50.0, 200.0),
            flood: KeyedRateLimiter::new(75.0, 300.0),
            size: KeyedRateLimiter::new(128.0 * 1024.0, 384.0 * 1024.0),
        }
    }
}

impl EventLimits {
    /// Applies a convar when it is one of the limiters'; false when it is not.
    pub fn set_convar(&mut self, name: &str, value: &str) -> bool {
        let Some((which, what)) = name.strip_prefix("rateLimiter_").and_then(|n| n.rsplit_once('_')) else { return false };
        let limiter = match which {
            "netEvent" => &mut self.event,
            "netEventFlood" => &mut self.flood,
            "netEventSize" => &mut self.size,
            _ => return false,
        };
        let Ok(v) = value.trim().parse::<f64>() else { return false };
        let now = limiter.rate();
        match what {
            "rate" => limiter.update(v, now.burst),
            "burst" => limiter.update(now.rate, v),
            _ => return false,
        }
        true
    }

    /// The event limits of one that came whole (TriggerServerEvent): its number, then its size.
    pub fn event(&mut self, from: u16, name: &str, args: usize, now: u64) -> Verdict {
        if !self.event.consume(from, 1.0, now) {
            return if self.flood.consume(from, 1.0, now) { Verdict::Ignore } else { Verdict::Drop("Reliable network event overflow.".into()) };
        }
        if !self.size.consume(from, (name.len() + args) as f64, now) {
            return Verdict::Drop(format!("Reliable network event size overflow: {name}"));
        }
        Verdict::Take
    }

    /// The limits of a latent one once it is whole: its number only (FiveM's LimitEvent).
    pub fn latent_event(&mut self, from: u16, now: u64) -> Verdict {
        if !self.event.consume(from, 1.0, now) {
            return if self.flood.consume(from, 1.0, now) { Verdict::Ignore } else { Verdict::Drop("Unreliable network event overflow.".into()) };
        }
        Verdict::Take
    }

    pub fn forget(&mut self, id: u16) {
        self.event.forget(id);
        self.flood.forget(id);
        self.size.forget(id);
    }
}

/// What the flood limits let through (server.cfg: `vimp_flood_*`, `vimp_unauth_reply_*`). A rate of 0 is no limit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FloodConfig {
    /// MOVE datagrams a second from one player, over all it owns (its own entity, its vehicle, the people it shares).
    pub move_rate: f64,
    /// MOVE datagrams a second for one entity: more than the 128 poses a second a client may send is a flood.
    pub move_entity_rate: f64,
    /// NODE items a second from one player.
    pub node_rate: f64,
    /// NODE items a second for one (entity, node): a node changes a few times a second at most.
    pub node_key_rate: f64,
    /// Bytes a second of replies (PING, INFO, repeated REFUSE) to one address that is not in a session.
    pub unauth_ip_bps: f64,
    /// Bytes a second of such replies, to everyone together.
    pub unauth_total_bps: f64,
}

impl Default for FloodConfig {
    fn default() -> Self {
        FloodConfig {
            move_rate: 1000.0,
            move_entity_rate: 150.0,
            node_rate: 600.0,
            node_key_rate: 30.0,
            unauth_ip_bps: 4096.0,
            unauth_total_bps: 262_144.0,
        }
    }
}

/// How long drops are counted before they are told in the log: once for each player and window.
pub const FLOOD_LOG_MS: u64 = 10_000;
/// A bucket idle this long is forgotten (it would be full again).
const FLOOD_IDLE_MS: u64 = 60_000;

/// Anti-flood: token buckets for MOVE and NODE, and for what is answered to addresses that are not in a session
/// (a spoofed source would have the reply sent to its victim: a reply no bigger than the request is free, a bigger
/// one is paid for in bytes).
#[derive(Debug)]
pub struct Flood {
    cfg: FloodConfig,
    moves: KeyedRateLimiter<u16>,
    move_entity: KeyedRateLimiter<u16>,
    nodes: KeyedRateLimiter<u16>,
    node_key: KeyedRateLimiter<(u16, u8)>,
    unauth_ip: KeyedRateLimiter<IpAddr>,
    unauth_all: KeyedRateLimiter<()>,
    /// Dropped since the window began, by player: (moves, nodes).
    dropped: HashMap<u16, (u32, u32)>,
    unauth_dropped: u32,
    window_at: u64,
    pruned_at: u64,
    /// All drops so far, for the stats and the tests.
    pub moves_dropped: u64,
    pub nodes_dropped: u64,
    pub unauth_refused: u64,
}

impl Default for Flood {
    fn default() -> Self {
        Flood::new(FloodConfig::default())
    }
}

fn burst_of(rate: f64, secs: f64, least: f64) -> f64 {
    (rate * secs).max(least)
}

impl Flood {
    pub fn new(cfg: FloodConfig) -> Flood {
        let mut f = Flood {
            cfg,
            moves: KeyedRateLimiter::new(1.0, 1.0),
            move_entity: KeyedRateLimiter::new(1.0, 1.0),
            nodes: KeyedRateLimiter::new(1.0, 1.0),
            node_key: KeyedRateLimiter::new(1.0, 1.0),
            unauth_ip: KeyedRateLimiter::new(1.0, 1.0),
            unauth_all: KeyedRateLimiter::new(1.0, 1.0),
            dropped: HashMap::new(),
            unauth_dropped: 0,
            window_at: 0,
            pruned_at: 0,
            moves_dropped: 0,
            nodes_dropped: 0,
            unauth_refused: 0,
        };
        f.apply();
        f
    }

    fn apply(&mut self) {
        let c = self.cfg;
        self.moves.update(c.move_rate.max(0.02), burst_of(c.move_rate, 0.5, 50.0));
        self.move_entity.update(c.move_entity_rate.max(0.02), burst_of(c.move_entity_rate, 0.25, 30.0));
        self.nodes.update(c.node_rate.max(0.02), burst_of(c.node_rate, 0.5, 100.0));
        self.node_key.update(c.node_key_rate.max(0.02), burst_of(c.node_key_rate, 1.0, 20.0));
        self.unauth_ip.update(c.unauth_ip_bps.max(0.02), burst_of(c.unauth_ip_bps, 1.0, 512.0));
        self.unauth_all.update(c.unauth_total_bps.max(0.02), burst_of(c.unauth_total_bps, 1.0, 4096.0));
    }

    /// Takes new limits (a no-op while they are what it has).
    pub fn set(&mut self, cfg: FloodConfig) {
        if cfg != self.cfg {
            self.cfg = cfg;
            self.apply();
        }
    }

    /// Whether `from` may send a MOVE for entity `net` now.
    pub fn mov(&mut self, from: u16, net: u16, now: u64) -> bool {
        let ok = (self.cfg.move_rate <= 0.0 || self.moves.consume(from, 1.0, now))
            && (self.cfg.move_entity_rate <= 0.0 || self.move_entity.consume(net, 1.0, now));
        if !ok {
            self.moves_dropped += 1;
            self.dropped.entry(from).or_default().0 += 1;
        }
        ok
    }

    /// Whether `from` may send a NODE of entity `net` now.
    pub fn node(&mut self, from: u16, net: u16, node: u8, now: u64) -> bool {
        let ok = (self.cfg.node_rate <= 0.0 || self.nodes.consume(from, 1.0, now))
            && (self.cfg.node_key_rate <= 0.0 || self.node_key.consume((net, node), 1.0, now));
        if !ok {
            self.nodes_dropped += 1;
            self.dropped.entry(from).or_default().1 += 1;
        }
        ok
    }

    /// Whether a reply of `reply` bytes to a request of `request` bytes goes to an address not in a session.
    pub fn unauth(&mut self, ip: IpAddr, request: usize, reply: usize, now: u64) -> bool {
        // No bigger than what came: nothing to amplify.
        if reply <= request || (self.cfg.unauth_ip_bps <= 0.0 && self.cfg.unauth_total_bps <= 0.0) {
            return true;
        }
        let n = reply as f64;
        let ok = (self.cfg.unauth_ip_bps <= 0.0 || self.unauth_ip.consume(ip, n, now))
            && (self.cfg.unauth_total_bps <= 0.0 || self.unauth_all.consume((), n, now));
        if !ok {
            self.unauth_refused += 1;
            self.unauth_dropped += 1;
        }
        ok
    }

    /// A player left: its counters and the buckets of its entity go.
    pub fn forget(&mut self, id: u16) {
        self.moves.forget(id);
        self.nodes.forget(id);
        self.move_entity.forget(id);
        self.dropped.remove(&id);
    }

    /// Once a window: what was dropped, for the log (player, moves, nodes), and how many replies were refused to
    /// addresses outside a session. Forgets idle buckets now and then.
    pub fn report(&mut self, now: u64) -> Option<(Vec<(u16, u32, u32)>, u32)> {
        if now.saturating_sub(self.pruned_at) >= FLOOD_IDLE_MS {
            self.pruned_at = now;
            self.moves.prune(now, FLOOD_IDLE_MS);
            self.move_entity.prune(now, FLOOD_IDLE_MS);
            self.nodes.prune(now, FLOOD_IDLE_MS);
            self.node_key.prune(now, FLOOD_IDLE_MS);
            self.unauth_ip.prune(now, FLOOD_IDLE_MS);
        }
        if now.saturating_sub(self.window_at) < FLOOD_LOG_MS {
            return None;
        }
        self.window_at = now;
        if self.dropped.is_empty() && self.unauth_dropped == 0 {
            return None;
        }
        let mut v: Vec<(u16, u32, u32)> = self.dropped.drain().map(|(id, (m, n))| (id, m, n)).collect();
        v.sort_unstable();
        Some((v, std::mem::take(&mut self.unauth_dropped)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bucket_holds_its_burst_and_fills_at_its_rate() {
        let mut l = KeyedRateLimiter::new(10.0, 5.0);
        for _ in 0..5 {
            assert!(l.consume(1, 1.0, 1000));
        }
        assert!(!l.consume(1, 1.0, 1000));
        assert!(l.consume(2, 5.0, 1000), "each key its own");
        assert!(!l.consume(1, 1.0, 1099));
        assert!(l.consume(1, 1.0, 1100));
        assert!(!l.consume(1, 6.0, 60_000), "never more than the burst");
        assert!(l.consume(1, 5.0, 60_000));
        l.update(0.0, 100.0);
        assert!(!l.consume(1, 1.0, 60_000), "a rate of 0 is ignored");
        l.update(10.0, 100.0);
        assert!(l.consume(1, 100.0, 60_000));
    }

    #[test]
    fn events_over_the_rate_are_ignored_and_far_over_it_drop_the_client() {
        let mut l = EventLimits::default();
        for _ in 0..200 {
            assert_eq!(l.event(1, "a", 10, 0), Verdict::Take);
        }
        // The next 300 are thrown away (the flood bucket), then the client goes.
        for _ in 0..300 {
            assert_eq!(l.event(1, "a", 10, 0), Verdict::Ignore);
        }
        assert_eq!(l.event(1, "a", 10, 0), Verdict::Drop("Reliable network event overflow.".into()));
        assert_eq!(l.latent_event(1, 0), Verdict::Drop("Unreliable network event overflow.".into()));
        assert_eq!(l.event(2, "a", 10, 0), Verdict::Take);
        l.forget(1);
        assert_eq!(l.event(1, "a", 10, 0), Verdict::Take);
    }

    #[test]
    fn too_many_bytes_drop_the_client_and_convars_change_the_limits() {
        let mut l = EventLimits::default();
        assert_eq!(l.event(1, "big", 384 * 1024 - 3, 0), Verdict::Take);
        assert_eq!(l.event(1, "big", 1, 0), Verdict::Drop("Reliable network event size overflow: big".into()));
        assert!(l.set_convar("rateLimiter_netEventSize_burst", "1000000"));
        assert_eq!(l.event(1, "big", 900_000, 0), Verdict::Take);
        assert!(l.set_convar("rateLimiter_netEvent_burst", "1"));
        assert_eq!(l.event(3, "a", 0, 0), Verdict::Take);
        assert_eq!(l.event(3, "a", 0, 0), Verdict::Ignore);
        assert!(!l.set_convar("rateLimiter_stateBag_rate", "1"));
        assert!(!l.set_convar("sv_hostname", "x"));
    }

    #[test]
    fn moves_over_the_rate_are_dropped_and_counted_once_a_window() {
        let mut f = Flood::default();
        // 150 a second for one entity, a burst of 37.
        let mut taken = 0;
        for i in 0..1000u64 {
            if f.mov(1, 5, i / 10) {
                taken += 1;
            }
        }
        assert!((37..=37 + 16).contains(&taken), "{taken}");
        assert_eq!(f.moves_dropped, 1000 - taken);
        // Another entity of the same player is not held back by it.
        assert!(f.mov(1, 6, 100));
        // At the pace of a client's 128 Hz, nothing is dropped.
        let mut f = Flood::default();
        for i in 0..2000u64 {
            assert!(f.mov(1, 5, i * 1000 / 128));
        }
        let mut f = Flood::default();
        for i in 0..2000u64 {
            f.node(2, 9, 1, i / 100);
        }
        assert!(f.nodes_dropped > 1900);
        assert_eq!(f.report(0), None, "a window has not ended");
        let (v, _) = f.report(FLOOD_LOG_MS + 1).unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].0, 2);
        assert_eq!(f.report(FLOOD_LOG_MS * 3), None, "told once");
    }

    #[test]
    fn a_player_cannot_spread_a_flood_over_nodes() {
        let mut f = Flood::default();
        let mut taken = 0;
        for i in 0..3000u64 {
            // Many (net, node) keys, one player: its own bucket holds.
            if f.node(1, (i % 200) as u16, (i % 7) as u8, i / 100) {
                taken += 1;
            }
        }
        assert!(taken < 400, "{taken}");
        f.forget(1);
        assert!(f.node(1, 1, 1, 10_000));
    }

    #[test]
    fn replies_outside_a_session_are_paid_for_by_the_byte_when_they_are_bigger_than_the_request() {
        let mut f = Flood::default();
        let ip: IpAddr = "192.0.2.7".parse().unwrap();
        let other: IpAddr = "192.0.2.8".parse().unwrap();
        // A reply no bigger than the request is free.
        for _ in 0..1000 {
            assert!(f.unauth(ip, 64, 64, 0));
        }
        let mut sent = 0;
        for _ in 0..1000 {
            if f.unauth(ip, 11, 60, 0) {
                sent += 1;
            }
        }
        assert!((66..=70).contains(&sent), "a burst of 4096 bytes: {sent}");
        assert!(f.unauth(other, 11, 60, 0), "another address has its own");
        // It fills again at 4096 bytes a second.
        assert!(f.unauth(ip, 11, 60, 1000));
        assert!(f.unauth_refused > 900);
    }
}
