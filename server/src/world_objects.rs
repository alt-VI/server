//! S4: Broken and looted world objects persisted for late joiners (`vimp_object_sync`, off by default).
//!
//! Players who announce `KIND_HELLO_OBJECTS` receive all currently tracked broken/looted objects on join,
//! and any new `KIND_OBJ_STATE` reported by a player (within reach and rate limit) is deduplicated by
//! `(model_hash, decimetre_pos)` and broadcast to all other capable players.

use std::collections::{BTreeMap, HashMap, VecDeque};

use crate::combat::Bucket;

/// Maximum broken/looted objects kept in memory (oldest evicted beyond this).
pub const MAX_OBJECTS: usize = 2048;
/// Maximum distance (m) from the reporting player to accept an object state change.
pub const OBJECT_REACH_M: f32 = 150.0;
/// Rate limit per player (objects/sec and burst).
pub const OBJECT_RATE: f64 = 8.0;
pub const OBJECT_BURST: f64 = 16.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ObjRecord {
    pub model: u32,
    pub pos: [f32; 3],
    pub state: u8,
    pub frag_idx: u8,
    pub flags: u16,
    pub at: u64,
}

type Key = (u32, i32, i32, i32);

fn quant_key(model: u32, pos: [f32; 3]) -> Key {
    (
        model,
        (pos[0] * 2.0).round() as i32,
        (pos[1] * 2.0).round() as i32,
        (pos[2] * 2.0).round() as i32,
    )
}

#[derive(Debug, Default)]
pub struct WorldObjects {
    items: BTreeMap<Key, ObjRecord>,
    order: VecDeque<Key>,
    limits: HashMap<u16, Bucket>,
    pub accepted: u64,
    pub deduped: u64,
    pub refused: u64,
}

impl WorldObjects {
    /// Records an object state update from player `from` (at `player_pos`).
    /// Returns `Some(record)` if it is new or changed and should be broadcast to other players.
    #[allow(clippy::too_many_arguments)]
    pub fn report(
        &mut self,
        from: u16,
        player_pos: Option<[f32; 3]>,
        model: u32,
        pos: [f32; 3],
        state: u8,
        frag_idx: u8,
        flags: u16,
        now: u64,
    ) -> Option<ObjRecord> {
        if model == 0 || !pos.iter().all(|v| v.is_finite()) {
            self.refused += 1;
            return None;
        }
        if let Some(p) = player_pos {
            let d2 = (p[0] - pos[0]).powi(2) + (p[1] - pos[1]).powi(2) + (p[2] - pos[2]).powi(2);
            if d2 > OBJECT_REACH_M * OBJECT_REACH_M {
                self.refused += 1;
                return None;
            }
        }
        let b = self.limits.entry(from).or_insert_with(|| Bucket::new(OBJECT_BURST));
        if !b.take(now, OBJECT_RATE, OBJECT_BURST) {
            self.refused += 1;
            return None;
        }
        let key = quant_key(model, pos);
        if let Some(prev) = self.items.get_mut(&key) {
            let merged_state = prev.state | state;
            let merged_flags = prev.flags | flags;
            if merged_state == prev.state && merged_flags == prev.flags && prev.frag_idx == frag_idx {
                self.deduped += 1;
                return None;
            }
            prev.state = merged_state;
            prev.flags = merged_flags;
            prev.frag_idx = frag_idx;
            prev.at = now;
            self.accepted += 1;
            return Some(*prev);
        }
        let rec = ObjRecord { model, pos, state, frag_idx, flags, at: now };
        self.items.insert(key, rec);
        self.order.push_back(key);
        while self.items.len() > MAX_OBJECTS {
            if let Some(old) = self.order.pop_front() {
                self.items.remove(&old);
            } else {
                break;
            }
        }
        self.accepted += 1;
        Some(rec)
    }

    pub fn all(&self) -> impl Iterator<Item = &ObjRecord> {
        self.items.values()
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn forget(&mut self, player: u16) {
        self.limits.remove(&player);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vimp_proto::blob::{OBJ_BROKEN, OBJ_LOOTED};

    #[test]
    fn dedup_reach_and_merge() {
        let mut w = WorldObjects::default();
        // Out of reach is refused.
        assert!(w.report(1, Some([0.0, 0.0, 0.0]), 0x1234, [500.0, 0.0, 0.0], OBJ_BROKEN, 0, 0, 100).is_none());
        assert_eq!(w.refused, 1);
        // Valid report accepted.
        let r1 = w.report(1, Some([10.0, 0.0, 0.0]), 0x1234, [12.1, 3.0, 1.0], OBJ_BROKEN, 0, 0, 100).unwrap();
        assert_eq!(r1.state, OBJ_BROKEN);
        // Same spot from another player deduplicated.
        assert!(w.report(2, Some([11.0, 0.0, 0.0]), 0x1234, [12.2, 3.0, 1.0], OBJ_BROKEN, 0, 0, 150).is_none());
        assert_eq!(w.deduped, 1);
        // Additional flag (looted) merges and broadcasts.
        let r2 = w.report(2, Some([11.0, 0.0, 0.0]), 0x1234, [12.1, 3.0, 1.0], OBJ_LOOTED, 0, 0, 200).unwrap();
        assert_eq!(r2.state, OBJ_BROKEN | OBJ_LOOTED);
        assert_eq!(w.len(), 1);
    }
}
