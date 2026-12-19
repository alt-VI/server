//! Interest management helpers and script-visible entity summary (routing buckets, LOD).
//!
//! The server's authoritative entity list lives in [`crate::Core`]; this module holds shared
//! helpers and types scripts read through the runtime.

use std::collections::{BTreeMap, HashMap};

use vimp_proto::{ENTITY_PED, ENTITY_PLAYER, ENTITY_VEHICLE};

pub const DEFAULT_BUCKET: i32 = 0;

/// N5: Per-client priority accumulator scheduler for entity poses under a byte budget.
/// Near / fast / player entities accumulate priority every tick and get 20–60 Hz; far / stationary / parked
/// entities accumulate slower (~3–5 Hz).
#[derive(Debug, Default)]
pub struct PriorityScheduler {
    acc: HashMap<u16, f32>,
}

impl PriorityScheduler {
    /// Selects which entities from `candidates` (`(net, kind, dist_sq, speed, parked)`) should be sent this tick,
    /// respecting `budget_bytes` (0 = unlimited).
    pub fn pick(
        &mut self,
        candidates: &[(u16, u8, f32, f32, bool)],
        entry_bytes: usize,
        budget_bytes: usize,
    ) -> Vec<u16> {
        let mut scored: Vec<(f32, u16)> = Vec::with_capacity(candidates.len());
        for &(net, kind, dist_sq, speed, parked) in candidates {
            let base: f32 = if parked {
                0.20
            } else {
                match kind {
                    ENTITY_PLAYER => 1.0,
                    ENTITY_VEHICLE => 1.0,
                    ENTITY_PED => 0.55,
                    _ => 0.4,
                }
            };
            let dist_f = if dist_sq <= 35.0 * 35.0 {
                1.0
            } else if dist_sq <= 100.0 * 100.0 {
                0.55
            } else if dist_sq <= 200.0 * 200.0 {
                0.25
            } else {
                0.15
            };
            let speed_f = if speed > 8.0 {
                1.35
            } else if speed > 1.0 {
                1.0
            } else {
                0.5
            };
            let delta: f32 = (base * dist_f * speed_f).max(0.05);
            let e = self.acc.entry(net).or_insert(1.0);
            *e = (*e + delta).min(10.0);
            if *e >= 1.0 {
                scored.push((*e, net));
            }
        }
        // Keep accumulator bounded to currently visible entities.
        if self.acc.len() > candidates.len() + 64 {
            let live: std::collections::HashSet<u16> = candidates.iter().map(|c| c.0).collect();
            self.acc.retain(|k, _| live.contains(k));
        }
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let max_entries = if budget_bytes == 0 {
            usize::MAX
        } else {
            (budget_bytes / entry_bytes.max(1)).max(1)
        };
        let mut chosen = Vec::with_capacity(scored.len().min(max_entries));
        for (_, net) in scored.into_iter().take(max_entries) {
            if let Some(a) = self.acc.get_mut(&net) {
                *a = 0.0;
            }
            chosen.push(net);
        }
        chosen
    }

    pub fn forget(&mut self, net: u16) {
        self.acc.remove(&net);
    }
}

/// Snapshot of one networked entity for server Lua (`GetEntityCoords`, routing buckets...).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EntityView {
    pub net: u16,
    pub kind: u8,
    pub owner: u16,
    pub bucket: i32,
    pub pos: Option<[f32; 3]>,
}

/// Distance rates (always on, vehicles too): the least time between two poses of one entity that go
/// on to a player this far (squared metres) from it, in ms of the shared clock the poses carry. 0: every pose.
/// Within 50 m a player gets everything its sender sends (30 a second from a game with someone that near, after 0.3.3-beta.3);
/// to 150 m 20 a second, to 300 m 10, past it (up to the 350 m where it stops seeing the entity) 5.
pub fn rate_interval_ms(dist_sq: f32) -> u32 {
    if dist_sq <= 50.0 * 50.0 {
        0
    } else if dist_sq <= 150.0 * 150.0 {
        50
    } else if dist_sq <= 300.0 * 300.0 {
        100
    } else {
        200
    }
}

/// Whether a pose taken at `t` goes, when the next one was due at `next` (None: none went yet), one every `every`
/// ms on average whatever the sender's own rate (30 a second thinned to 20 sends two of each three, not one of
/// two); and when the one after is due. Times wrap (u32 ms).
pub fn rate_due(next: Option<u32>, t: u32, every: u32) -> (bool, u32) {
    let Some(next) = next else { return (true, t.wrapping_add(every)) };
    if (t.wrapping_sub(next) as i32) < 0 {
        return (false, next);
    }
    let (a, b) = (next.wrapping_add(every), t.wrapping_add(every / 2));
    (true, if (b.wrapping_sub(a) as i32) > 0 { b } else { a })
}

pub fn entity_type_label(kind: u8) -> &'static str {
    match kind {
        ENTITY_PLAYER => "ped",
        ENTITY_VEHICLE => "vehicle",
        _ => "object",
    }
}

/// Maps `vimp_world_mode` to replicated client convars (`players_only`, `empty_world`).
pub fn world_mode_convars(mode: &str) -> (&'static str, &'static str) {
    match mode.trim().to_ascii_lowercase().as_str() {
        "local" => ("0", "0"),
        _ => ("1", "1"), // `empty` and anything else: players only, empty world sphere
    }
}

#[derive(Debug, Default)]
pub struct ScriptEntities(BTreeMap<u16, EntityView>);

impl ScriptEntities {
    pub fn replace(&mut self, rows: impl IntoIterator<Item = EntityView>) {
        self.0.clear();
        for r in rows {
            self.0.insert(r.net, r);
        }
    }

    pub fn get(&self, net: u16) -> Option<&EntityView> {
        self.0.get(&net)
    }

    pub fn nets(&self) -> impl Iterator<Item = u16> + '_ {
        self.0.keys().copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_bands() {
        assert_eq!(rate_interval_ms(10.0 * 10.0), 0);
        assert_eq!(rate_interval_ms(50.0 * 50.0), 0);
        assert_eq!(rate_interval_ms(100.0 * 100.0), 50);
        assert_eq!(rate_interval_ms(250.0 * 250.0), 100);
        assert_eq!(rate_interval_ms(320.0 * 320.0), 200);
    }

    /// Poses every `gap` ms thinned to one every `every`: how many go in 3 s.
    fn thinned(gap: u32, every: u32, start: u32) -> usize {
        let (mut next, mut n) = (None, 0);
        let mut t = start;
        while t.wrapping_sub(start) < 3000 {
            let (go, nx) = rate_due(next, t, every);
            next = Some(nx);
            n += go as usize;
            t = t.wrapping_add(gap);
        }
        n
    }

    #[test]
    fn rate_due_keeps_the_average() {
        // One every `every` ms on average (within one in 3 s): 30 a second to 20; 20 to 10; 20 to 20: all; 10 a
        // second (an NPC) under a 20 a second cap: all; 20 to 5; and across the clock's wrap.
        let near = |got: usize, want: usize| assert!(got.abs_diff(want) <= 1, "{got} poses, about {want} wanted");
        near(thinned(33, 50, 0), 60);
        near(thinned(50, 100, 0), 30);
        near(thinned(50, 50, 0), 60);
        near(thinned(100, 50, 0), 30);
        near(thinned(50, 200, 0), 15);
        near(thinned(50, 100, u32::MAX - 1000), 30);
    }

    #[test]
    fn world_mode_maps() {
        assert_eq!(world_mode_convars("empty"), ("1", "1"));
        assert_eq!(world_mode_convars("local"), ("0", "0"));
    }
}