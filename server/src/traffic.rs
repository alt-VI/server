//! S13–S16: Shared traffic & parked cars quotas and ownership helpers (`vimp_traffic_sync`, off by default).
//!
//! Driven traffic vehicles and ambient parked cars are normal `ENTITY_VEHICLE` entities tagged with
//! `NODE_TRAFFIC` (`kind`: 1 = driven traffic, 2 = parked). This module tracks per-player traffic/parked
//! quotas separately from player-owned vehicles and supports S16 handover when an owner moves away.

use std::collections::HashMap;

pub const TRAFFIC_PLAYER: u8 = 0;
pub const TRAFFIC_DRIVEN: u8 = 1;
pub const TRAFFIC_PARKED: u8 = 2;

pub const DEFAULT_TRAFFIC_MAX: usize = 12;
pub const DEFAULT_PARKED_MAX: usize = 16;
pub const MAX_TRAFFIC_CLAIMS: usize = 48;

#[derive(Debug, Default)]
pub struct TrafficState {
    /// Entity net -> traffic kind (1 driven, 2 parked).
    kinds: HashMap<u16, u8>,
    pub handovers: u64,
    pub parked_adopted: u64,
}

impl TrafficState {
    pub fn set_kind(&mut self, net: u16, kind: u8) {
        if kind == TRAFFIC_PLAYER {
            self.kinds.remove(&net);
        } else {
            self.kinds.insert(net, kind);
        }
    }

    pub fn kind(&self, net: u16) -> u8 {
        self.kinds.get(&net).copied().unwrap_or(TRAFFIC_PLAYER)
    }

    pub fn is_parked(&self, net: u16) -> bool {
        self.kind(net) == TRAFFIC_PARKED
    }

    pub fn remove(&mut self, net: u16) {
        self.kinds.remove(&net);
    }

    pub fn counts(&self) -> (usize, usize) {
        let mut driven = 0;
        let mut parked = 0;
        for &k in self.kinds.values() {
            if k == TRAFFIC_DRIVEN {
                driven += 1;
            } else if k == TRAFFIC_PARKED {
                parked += 1;
            }
        }
        (driven, parked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traffic_counts_and_promotions() {
        let mut t = TrafficState::default();
        t.set_kind(10, TRAFFIC_DRIVEN);
        t.set_kind(11, TRAFFIC_PARKED);
        t.set_kind(12, TRAFFIC_PARKED);
        assert_eq!(t.counts(), (1, 2));
        assert!(t.is_parked(11));
        // Player gets into parked car -> promoted to player vehicle.
        t.set_kind(11, TRAFFIC_PLAYER);
        assert_eq!(t.counts(), (1, 1));
        assert!(!t.is_parked(11));
    }
}
