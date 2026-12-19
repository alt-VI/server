//! Shots and hits. The shooter decides: the shooter's game sees its shot or blow take health from another
//! player's copy and reports a HIT; the server only applies sanity caps, the PvP rule (`pvp`) and the
//! `weaponDamageEvent` of its scripts, and hands it to the victim as a HURT.
//!
//! - SHOOT events: relayed as any event (to who sees the shooter), dropped if they come faster than
//!   [`SHOT_RATE`] (burst [`SHOT_BURST`]), have a non-finite target or a target farther than
//!   [`SHOT_TARGET_RANGE_M`] from the shooter's last known position.
//! - HIT: delivered, with the shooter's id, to its target only. Dropped if the target isn't on or doesn't take
//!   hits, is the shooter, is farther than [`HIT_RANGE_M`] from the shooter (when both positions are known), the
//!   damage is 0, or hits come faster than [`HIT_RATE`] (burst [`HIT_BURST`]). Damage above [`DAMAGE_CAP`] is
//!   cut to it.
//!
//! Ported from ReVIved-MP (https://github.com/ReVIvedMP/ReVIved-MP, commit 60ea182), server/src/combat.rs
//! (B98) and the `shot` and `hit` paths of server/src/lib.rs, GPL-3.0-or-later, Copyright (c) the ReVIvedMP
//! contributors.
//! Changed for VI:MP: times in the server's milliseconds; a SHOOT carries where the shot went (not an origin and
//! a direction), so its target is checked against the shooter instead of its origin; the ambient, wanted and
//! object limits are left out (VI:MP has none of those messages).

/// Shots per second a player may fire on average (fast automatic weapons ~15/s; a client sends at most 8/s).
pub const SHOT_RATE: f64 = 20.0;
pub const SHOT_BURST: f64 = 30.0;
/// Hits per second a player may report on average (a shotgun blast hits once per target).
pub const HIT_RATE: f64 = 20.0;
pub const HIT_BURST: f64 = 30.0;
/// A shot's target may be this far from the shooter (a sniper's reach; a shot at the sky goes 1 km).
pub const SHOT_TARGET_RANGE_M: f32 = 1500.0;
/// A hit at more than this distance between shooter and target is refused (sniper range).
pub const HIT_RANGE_M: f32 = 1000.0;
/// Most damage one hit may do; more is cut to this (a player's health here is about 200).
pub const DAMAGE_CAP: u16 = 250;

/// Token bucket: `rate` per second, at most `burst` stored.
#[derive(Clone, Debug)]
pub struct Bucket {
    tokens: f64,
    last_ms: Option<u64>,
}

impl Bucket {
    pub fn new(burst: f64) -> Self {
        Self { tokens: burst, last_ms: None }
    }

    /// Takes one token if there is one.
    pub fn take(&mut self, now_ms: u64, rate: f64, burst: f64) -> bool {
        if let Some(t) = self.last_ms {
            self.tokens = (self.tokens + now_ms.saturating_sub(t) as f64 / 1000.0 * rate).min(burst);
        }
        self.last_ms = Some(now_ms);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// What the server did with shots and hits, for the log and tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CombatStats {
    pub shots_relayed: u64,
    pub shots_dropped: u64,
    pub hits_delivered: u64,
    pub hits_dropped: u64,
    /// Hits a script's weaponDamageEvent handler cancelled.
    pub hits_canceled: u64,
    pub damage_capped: u64,
    /// Hits on shared people (NPC_HIT) passed to their owner as NPC_HURT, and dropped (not seen, too far, too fast).
    pub npc_hits_delivered: u64,
    pub npc_hits_dropped: u64,
}

pub fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

/// A shot's target is usable: finite, and within [`SHOT_TARGET_RANGE_M`] of the shooter when it is known.
pub fn shot_ok(target: [f32; 3], shooter: Option<[f32; 3]>) -> bool {
    target.iter().all(|v| v.is_finite()) && shooter.is_none_or(|p| dist(p, target) <= SHOT_TARGET_RANGE_M)
}

/// Shooter and target are near enough for a hit (true when either position is unknown).
pub fn hit_in_range(shooter: Option<[f32; 3]>, target: Option<[f32; 3]>) -> bool {
    match (shooter, target) {
        (Some(a), Some(b)) => dist(a, b) <= HIT_RANGE_M,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_allows_burst_then_rate() {
        let mut b = Bucket::new(3.0);
        assert!((0..3).all(|_| b.take(0, 10.0, 3.0)));
        assert!(!b.take(0, 10.0, 3.0));
        assert!(b.take(100, 10.0, 3.0)); // 0.1 s at 10/s = 1 token
        assert!(!b.take(100, 10.0, 3.0));
        assert!((0..3).all(|_| b.take(10_000, 10.0, 3.0)), "refills to the burst, no more");
        assert!(!b.take(10_000, 10.0, 3.0));
    }

    #[test]
    fn bad_shots() {
        assert!(shot_ok([1.0, 2.0, 3.0], Some([0.0, 0.0, 0.0])));
        assert!(shot_ok([1.0, 2.0, 3.0], None));
        assert!(!shot_ok([f32::NAN, 2.0, 3.0], None));
        assert!(!shot_ok([1.0, f32::INFINITY, 3.0], Some([0.0; 3])));
        assert!(!shot_ok([2000.0, 0.0, 0.0], Some([0.0; 3])), "farther than a sniper reaches");
    }

    #[test]
    fn hits_far_apart_are_refused() {
        assert!(hit_in_range(Some([0.0; 3]), Some([999.0, 0.0, 0.0])));
        assert!(!hit_in_range(Some([0.0; 3]), Some([1001.0, 0.0, 0.0])));
        assert!(hit_in_range(None, Some([5000.0, 0.0, 0.0])), "unknown: let through");
    }
}
