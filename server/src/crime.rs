//! S17–S21: Wanted level coordination, store robberies, cash registers, safes and alarms (`vimp_crime_sync`, off by default).
//!
//! Tracks authoritative state of active store robberies, looted registers, cracked safes, and active alarms
//! so late joiners see the same crime state and two players cannot double-loot the same register/safe within cooldown.

use std::collections::BTreeMap;

use vimp_proto::blob::{
    CRIME_ALARM, CRIME_REGISTER_LOOTED, CRIME_ROBBERY_END, CRIME_ROBBERY_PROGRESS, CRIME_ROBBERY_START, CRIME_SAFE_CRACKED,
};

/// Cooldown (ms) before a looted register or cracked safe can be looted again (5 minutes).
pub const LOOT_COOLDOWN_MS: u64 = 5 * 60_000;
/// Maximum tracked crime locations kept in memory.
pub const MAX_CRIME_LOCS: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CrimeRecord {
    pub kind: u8,
    pub loc_hash: u32,
    pub pos: [f32; 3],
    pub state: u8,
    pub actor_net: u16,
    pub updated_at: u64,
}

#[derive(Debug, Default)]
pub struct CrimeState {
    /// `(kind_group, loc_hash)` -> record.
    records: BTreeMap<(u8, u32), CrimeRecord>,
    pub accepted: u64,
    pub refused: u64,
}

fn kind_group(kind: u8) -> u8 {
    match kind {
        CRIME_ROBBERY_START | CRIME_ROBBERY_PROGRESS | CRIME_ROBBERY_END => 1,
        CRIME_REGISTER_LOOTED => 2,
        CRIME_SAFE_CRACKED => 3,
        CRIME_ALARM => 4,
        _ => 0,
    }
}

impl CrimeState {
    /// Applies a crime event from `actor_net`. Returns `Some(record)` if accepted and should broadcast.
    pub fn on_event(
        &mut self,
        kind: u8,
        loc_hash: u32,
        pos: [f32; 3],
        state: u8,
        actor_net: u16,
        now: u64,
    ) -> Option<CrimeRecord> {
        let grp = kind_group(kind);
        if grp == 0 || loc_hash == 0 || !pos.iter().all(|v| v.is_finite()) {
            self.refused += 1;
            return None;
        }
        let key = (grp, loc_hash);
        if let Some(prev) = self.records.get(&key) {
            // Prevent double-looting a register or safe during cooldown.
            if matches!(kind, CRIME_REGISTER_LOOTED | CRIME_SAFE_CRACKED)
                && prev.state != 0
                && now.saturating_sub(prev.updated_at) < LOOT_COOLDOWN_MS
            {
                self.refused += 1;
                return None;
            }
            // Prevent two players starting the same robbery simultaneously.
            if kind == CRIME_ROBBERY_START && prev.kind == CRIME_ROBBERY_START && prev.actor_net != actor_net {
                self.refused += 1;
                return None;
            }
        }
        let rec = CrimeRecord { kind, loc_hash, pos, state, actor_net, updated_at: now };
        if self.records.len() >= MAX_CRIME_LOCS && !self.records.contains_key(&key) {
            if let Some(oldest_k) = self.records.iter().min_by_key(|(_, v)| v.updated_at).map(|(&k, _)| k) {
                self.records.remove(&oldest_k);
            }
        }
        self.records.insert(key, rec);
        self.accepted += 1;
        Some(rec)
    }

    pub fn all(&self) -> impl Iterator<Item = &CrimeRecord> {
        self.records.values()
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn robbery_and_register_cooldown() {
        let mut c = CrimeState::default();
        // Start robbery at store 0x1111.
        assert!(c.on_event(CRIME_ROBBERY_START, 0x1111, [1.0, 2.0, 3.0], 1, 1, 1000).is_some());
        // Second player cannot hijack active robbery.
        assert!(c.on_event(CRIME_ROBBERY_START, 0x1111, [1.0, 2.0, 3.0], 1, 2, 2000).is_none());
        // End robbery.
        assert!(c.on_event(CRIME_ROBBERY_END, 0x1111, [1.0, 2.0, 3.0], 0, 1, 5000).is_some());
        // Register looted once; second attempt within cooldown refused.
        assert!(c.on_event(CRIME_REGISTER_LOOTED, 0x2222, [1.0, 2.0, 3.0], 1, 1, 6000).is_some());
        assert!(c.on_event(CRIME_REGISTER_LOOTED, 0x2222, [1.0, 2.0, 3.0], 1, 2, 7000).is_none());
        // After cooldown expires, looting works again.
        assert!(c.on_event(CRIME_REGISTER_LOOTED, 0x2222, [1.0, 2.0, 3.0], 1, 2, 6000 + LOOT_COOLDOWN_MS + 1).is_some());
    }
}
