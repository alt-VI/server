//! Weapons on the ground (blob::KIND_DROP, KIND_DROPPED, KIND_PICKUP, KIND_PICKED). The server holds the list and
//! decides: a player's game says it dropped a weapon (it died, or let it go) and where; the server checks it and
//! tells every player who takes part (HELLO_DROPS) that it lies there; the first player near enough who asks for it
//! gets it, and everyone is told it is gone. A weapon that lies [`TTL_MS`] goes by itself. A player who joins late is
//! sent the whole list after its HELLO_DROPS.
//!
//! The checks: at most [`DROP_RATE`] drops a second per player (burst [`DROP_BURST`]) and [`PICKUP_RATE`] pickups;
//! a drop no farther than [`DROP_REACH_M`] from the player's last known position, a pickup no farther than
//! [`PICKUP_REACH_M`] (both skipped while the position is not known); weapon 0 is no weapon; at most [`MAX_DROPS`]
//! on the ground (the oldest goes first) and [`MAX_PER_PLAYER`] of one player's.
//!
//! No game here: the clients make what the players see (`client/drops.h`). VI:MP's own design.

use crate::combat::{dist, Bucket};
use vimp_proto::blob::Dropped;
use std::collections::BTreeMap;

/// A weapon lies this long (milliseconds) before it goes by itself.
pub const TTL_MS: u64 = 300_000;
/// A drop farther than this from where its player is (metres) is refused.
pub const DROP_REACH_M: f32 = 10.0;
/// A pickup farther than this from the weapon (metres) is refused.
pub const PICKUP_REACH_M: f32 = 4.0;
/// Weapons on the ground at most; past it the oldest goes.
pub const MAX_DROPS: usize = 128;
/// Weapons of one player on the ground at most; past it its oldest goes.
pub const MAX_PER_PLAYER: usize = 8;
pub const DROP_RATE: f64 = 2.0;
pub const DROP_BURST: f64 = 4.0;
pub const PICKUP_RATE: f64 = 4.0;
pub const PICKUP_BURST: f64 = 8.0;

/// What became of a drop or a pickup.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// The weapon lies there now; `gone` are the ids that went to make room (tell everyone they are gone).
    Dropped { drop: Dropped, gone: Vec<u32> },
    /// The player gets it: tell everyone it is gone, taken by the player.
    Picked { drop: Dropped },
    /// Refused, and why (for the log and tests).
    Refused(&'static str),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DropStats {
    pub dropped: u64,
    pub picked: u64,
    pub expired: u64,
    pub refused: u64,
}

/// The weapons on the ground and the players' rate limits.
#[derive(Debug, Default)]
pub struct Drops {
    next: u32,
    /// id -> the weapon and when it was dropped (server ms).
    ground: BTreeMap<u32, (Dropped, u64)>,
    drops: BTreeMap<u16, Bucket>,
    pickups: BTreeMap<u16, Bucket>,
    pub stats: DropStats,
}

impl Drops {
    pub fn new() -> Self {
        Self::default()
    }

    /// Everything on the ground, oldest first (for a player who joins late).
    pub fn all(&self) -> Vec<Dropped> {
        self.ground.values().map(|(d, _)| *d).collect()
    }

    pub fn len(&self) -> usize {
        self.ground.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ground.is_empty()
    }

    fn refuse(&mut self, why: &'static str) -> Verdict {
        self.stats.refused += 1;
        Verdict::Refused(why)
    }

    /// Player `by` (last seen at `at`, if known) dropped `weapon` with `ammo` rounds at `pos`.
    pub fn drop(&mut self, by: u16, at: Option<[f32; 3]>, weapon: u64, ammo: u16, pos: [f32; 3], now: u64) -> Verdict {
        if weapon == 0 {
            return self.refuse("no weapon");
        }
        if !pos.iter().all(|c| c.is_finite()) {
            return self.refuse("not a place");
        }
        if at.is_some_and(|p| dist(p, pos) > DROP_REACH_M) {
            return self.refuse("too far from its player");
        }
        if !self.drops.entry(by).or_insert_with(|| Bucket::new(DROP_BURST)).take(now, DROP_RATE, DROP_BURST) {
            return self.refuse("too many drops");
        }
        let mut gone = Vec::new();
        let mine: Vec<u32> = self.ground.iter().filter(|(_, (d, _))| d.by == by).map(|(k, _)| *k).collect();
        if mine.len() >= MAX_PER_PLAYER {
            if let Some(oldest) = mine.first() {
                self.ground.remove(oldest);
                gone.push(*oldest);
            }
        }
        while self.ground.len() >= MAX_DROPS {
            let Some(oldest) = self.ground.keys().next().copied() else { break };
            self.ground.remove(&oldest);
            gone.push(oldest);
        }
        self.next = self.next.wrapping_add(1).max(1);
        while self.ground.contains_key(&self.next) {
            self.next = self.next.wrapping_add(1).max(1);
        }
        let d = Dropped { id: self.next, by, weapon, ammo, pos };
        self.ground.insert(d.id, (d, now));
        self.stats.dropped += 1;
        Verdict::Dropped { drop: d, gone }
    }

    /// Player `by` (last seen at `at`, if known) picks up weapon `id`. The first who asks gets it.
    pub fn pickup(&mut self, by: u16, at: Option<[f32; 3]>, id: u32, now: u64) -> Verdict {
        if !self.pickups.entry(by).or_insert_with(|| Bucket::new(PICKUP_BURST)).take(now, PICKUP_RATE, PICKUP_BURST) {
            return self.refuse("too many pickups");
        }
        let Some((d, _)) = self.ground.get(&id).copied() else {
            return self.refuse("not on the ground (taken or gone)");
        };
        if at.is_some_and(|p| dist(p, d.pos) > PICKUP_REACH_M) {
            return self.refuse("too far from it");
        }
        self.ground.remove(&id);
        self.stats.picked += 1;
        Verdict::Picked { drop: d }
    }

    /// The weapons that lay [`TTL_MS`]: gone (tell everyone).
    pub fn expire(&mut self, now: u64) -> Vec<u32> {
        let old: Vec<u32> = self.ground.iter().filter(|(_, (_, t))| now.saturating_sub(*t) >= TTL_MS).map(|(k, _)| *k).collect();
        for k in &old {
            self.ground.remove(k);
        }
        self.stats.expired += old.len() as u64;
        old
    }

    /// A player left: its rate limits go (its weapons stay on the ground).
    pub fn forget(&mut self, id: u16) {
        self.drops.remove(&id);
        self.pickups.remove(&id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PISTOL: u64 = 0x1B06_D571;

    fn dropped(v: Verdict) -> Dropped {
        match v {
            Verdict::Dropped { drop, .. } => drop,
            other => panic!("not dropped: {other:?}"),
        }
    }

    #[test]
    fn drop_then_first_pickup_wins() {
        let mut d = Drops::new();
        let w = dropped(d.drop(1, Some([0.0; 3]), PISTOL, 60, [1.0, 0.0, 0.0], 0));
        assert!(w.id != 0 && w.by == 1 && w.weapon == PISTOL && w.ammo == 60);
        assert_eq!(d.all(), vec![w], "the list a late player is sent");
        assert_eq!(d.pickup(2, Some([2.0, 0.0, 0.0]), w.id, 10), Verdict::Picked { drop: w });
        assert!(matches!(d.pickup(3, Some([1.0, 0.0, 0.0]), w.id, 11), Verdict::Refused(_)), "the second asker gets nothing");
        assert!(d.is_empty());
        assert_eq!((d.stats.dropped, d.stats.picked, d.stats.refused), (1, 1, 1));
    }

    #[test]
    fn bad_drops_are_refused() {
        let mut d = Drops::new();
        assert!(matches!(d.drop(1, None, 0, 0, [0.0; 3], 0), Verdict::Refused("no weapon")));
        assert!(matches!(d.drop(1, None, PISTOL, 0, [f32::NAN, 0.0, 0.0], 0), Verdict::Refused("not a place")));
        assert!(matches!(d.drop(1, Some([0.0; 3]), PISTOL, 0, [50.0, 0.0, 0.0], 0), Verdict::Refused("too far from its player")));
        assert!(matches!(d.drop(1, None, PISTOL, 0, [50.0, 0.0, 0.0], 0), Verdict::Dropped { .. }), "position not known: taken");
    }

    #[test]
    fn pickups_need_to_be_near() {
        let mut d = Drops::new();
        let w = dropped(d.drop(1, None, PISTOL, 0, [0.0; 3], 0));
        assert!(matches!(d.pickup(2, Some([10.0, 0.0, 0.0]), w.id, 1), Verdict::Refused("too far from it")));
        assert!(matches!(d.pickup(2, Some([3.0, 0.0, 0.0]), w.id, 2), Verdict::Picked { .. }));
    }

    #[test]
    fn rates_are_limited() {
        let mut d = Drops::new();
        let n = (0..10).filter(|i| matches!(d.drop(1, None, PISTOL, 0, [*i as f32, 0.0, 0.0], 0), Verdict::Dropped { .. })).count();
        assert_eq!(n, DROP_BURST as usize, "a burst, then refused");
        assert!(matches!(d.drop(1, None, PISTOL, 0, [0.0; 3], 600), Verdict::Dropped { .. }), "half a second later: one more");
        let mut p = Drops::new();
        let refused = (0..20).filter(|_| matches!(p.pickup(2, None, 99, 0), Verdict::Refused("too many pickups"))).count();
        assert_eq!(refused, 20 - PICKUP_BURST as usize);
    }

    #[test]
    fn caps_make_room_by_taking_the_oldest() {
        let mut d = Drops::new();
        let mut ids = Vec::new();
        for i in 0..MAX_PER_PLAYER as u64 {
            ids.push(dropped(d.drop(1, None, PISTOL, 0, [0.0; 3], i * 1000)).id);
        }
        match d.drop(1, None, PISTOL, 0, [0.0; 3], 100_000) {
            Verdict::Dropped { gone, .. } => assert_eq!(gone, vec![ids[0]], "one player's oldest goes"),
            v => panic!("{v:?}"),
        }
        assert_eq!(d.len(), MAX_PER_PLAYER);
        let mut all = Drops::new();
        for p in 0..(MAX_DROPS as u16) {
            dropped(all.drop(p + 1, None, PISTOL, 0, [0.0; 3], 0));
        }
        match all.drop(500, None, PISTOL, 0, [0.0; 3], 0) {
            Verdict::Dropped { gone, .. } => assert_eq!(gone.len(), 1, "the oldest on the ground goes"),
            v => panic!("{v:?}"),
        }
        assert_eq!(all.len(), MAX_DROPS);
    }

    #[test]
    fn weapons_lie_five_minutes() {
        let mut d = Drops::new();
        let a = dropped(d.drop(1, None, PISTOL, 0, [0.0; 3], 0));
        let b = dropped(d.drop(1, None, PISTOL, 0, [0.0; 3], 60_000));
        assert!(d.expire(TTL_MS - 1).is_empty());
        assert_eq!(d.expire(TTL_MS), vec![a.id]);
        assert_eq!(d.all(), vec![b]);
        assert_eq!(d.expire(60_000 + TTL_MS), vec![b.id]);
        assert_eq!(d.stats.expired, 2);
    }
}
