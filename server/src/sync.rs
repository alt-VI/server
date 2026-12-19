//! The sync audit: what the server relayed against what each client says it drew.
//!
//! Each client sends a KIND_SYNC_REPORT every few seconds: how many SHOOT events of its own it sent, and for each
//! other player how many of that player's shots arrived and were drawn, which weapon its copy of that player holds,
//! and whether that copy aims. The server knows the other half: the shots it took from each player and relayed to
//! each one who sees them, and every player's WEAPON node. The differences go to the console as `sync:` lines:
//!
//! - a shot a client sent that never reached the server, or that the server refused (rate, range);
//! - a shot relayed to a client that never arrived there, or that arrived and was not drawn;
//! - a copy that holds another weapon than its player, or does not aim while its player does, for two reports
//!   in a row (one report may catch a change on its way);
//! - a copy whose aim order the game did not take.
//!
//! Counts are compared one report late: what the server had relayed when the previous report came must have
//! arrived by this one. A client that sends no report (a bot, an older client) is listed as such, never as a loss.

use std::collections::{BTreeMap, HashMap};

use vimp_proto::blob::{
    SYNC_AIM_ON, SYNC_COMPARABLE, SYNC_GUN_TASK_MISS, SYNC_PLAYER_AIMS, SYNC_SPAWNED, SYNC_WEAPON_FAILED, SyncReport,
};

/// WEAPON_UNARMED and what the game says for empty hands: no weapon (the client's `arm::normalize`).
const UNARMED: u32 = 0xA271_9263;
const HANDS: u32 = 0x5595_784F;

/// A WEAPON node's weapon as an item hash, 0 for none.
pub fn normalize(weapon: u64) -> u32 {
    let h = weapon as u32;
    if h == UNARMED || h == HANDS { 0 } else { h }
}

/// What the server knows of a player's weapon (its WEAPON node).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Held {
    pub weapon: u32,
    pub aiming: bool,
}

/// A WEAPON node's body: u64 weapon, u8 flags (bit 0 aiming).
pub fn read_weapon_node(d: &[u8]) -> Option<Held> {
    let weapon = u64::from_le_bytes(d.get(0..8)?.try_into().ok()?);
    Some(Held { weapon: normalize(weapon), aiming: d.get(8).is_some_and(|f| f & 1 != 0) })
}

/// Where a WEAPON node says its player aims (u64 weapon, u8 flags with bit 0 aiming, then f32 x, y, z): None when it
/// does not aim or says no point.
pub fn aim_point(d: &[u8]) -> Option<[f32; 3]> {
    if d.get(8)? & 1 == 0 {
        return None;
    }
    let f = |o: usize| d.get(o..o + 4).and_then(|b| b.try_into().ok()).map(f32::from_le_bytes);
    let p = [f(9)?, f(13)?, f(17)?];
    p.iter().all(|v| v.is_finite()).then_some(p)
}

/// One player's shots as another sees them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Pair {
    /// SHOOT events relayed to the seer, and how many that was when its previous report came.
    pub relayed: u64,
    snap: u64,
    /// What the seer reported: arrived, drawn, not drawn.
    pub got: u64,
    pub shown: u64,
    pub skipped: u64,
    /// Relayed and never arrived (already said).
    pub lost: u64,
    /// The seer reports at all.
    pub reports: bool,
    weapon_off: u8,
    weapon_told: bool,
    aim_off: u8,
    aim_told: bool,
    pub gun_task_misses: u64,
    pub aim_failed: u64,
}

/// One player's own shots.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Shooter {
    /// SHOOT events that reached the server: taken and relayed, or refused (rate, range).
    pub taken: u64,
    pub refused: u64,
    /// What its client says it sent, and how many that was at its previous report.
    pub reported: u64,
    reported_prev: u64,
    /// Sent and never arrived (already said).
    pub lost: u64,
    refused_told: u64,
}

#[derive(Debug, Default)]
pub struct Audit {
    /// (shooter, seer).
    pairs: BTreeMap<(u16, u16), Pair>,
    shooters: HashMap<u16, Shooter>,
    changed: bool,
    summary_at: u64,
}

/// At most one summary per this long (ms), and only when something was counted.
pub const SUMMARY_EVERY_MS: u64 = 60_000;

impl Audit {
    /// A SHOOT event of `shooter` reached the server; `seers` are the players it was relayed to (none if refused).
    pub fn shot(&mut self, shooter: u16, taken: bool, seers: impl Iterator<Item = u16>) {
        let s = self.shooters.entry(shooter).or_default();
        if taken {
            s.taken += 1;
            for seer in seers {
                self.pairs.entry((shooter, seer)).or_default().relayed += 1;
            }
        } else {
            s.refused += 1;
        }
        self.changed = true;
    }

    /// A player left: its counts go (its id may be given to another).
    pub fn forget(&mut self, id: u16) {
        self.shooters.remove(&id);
        self.pairs.retain(|(a, b), _| *a != id && *b != id);
    }

    pub fn pair(&self, shooter: u16, seer: u16) -> Option<&Pair> {
        self.pairs.get(&(shooter, seer))
    }

    pub fn shooter(&self, id: u16) -> Option<&Shooter> {
        self.shooters.get(&id)
    }

    /// A report from `seer`. `name` names a player; `held` is what the server knows of a player's weapon (None: no
    /// such player). Returns the console lines for what does not match.
    pub fn report(&mut self, seer: u16, r: &SyncReport, name: &dyn Fn(u16) -> String, held: &dyn Fn(u16) -> Option<Held>) -> Vec<String> {
        let mut out = Vec::new();
        let me = name(seer);
        // Its own shots: what it had sent by its previous report must be here by now.
        let s = self.shooters.entry(seer).or_default();
        let arrived = s.taken + s.refused;
        if s.reported_prev > arrived + s.lost {
            let n = s.reported_prev - arrived - s.lost;
            s.lost += n;
            out.push(format!("sync: LOST {n} shot(s) of {me} on the way to the server (its client sent {}, {arrived} arrived)", s.reported_prev));
        }
        if s.refused > s.refused_told {
            out.push(format!(
                "sync: the server refused {} shot(s) of {me} (faster than the rate cap, or a target out of range; {} in all)",
                s.refused - s.refused_told,
                s.refused
            ));
            s.refused_told = s.refused;
        }
        s.reported += u64::from(r.sent);
        s.reported_prev = s.reported;
        if r.sent > 0 {
            self.changed = true;
        }
        // The others, as it draws them.
        for e in &r.entries {
            let Some(theirs) = held(e.id) else { continue };
            let them = name(e.id);
            let p = self.pairs.entry((e.id, seer)).or_default();
            p.reports = true;
            p.got += u64::from(e.got);
            p.shown += u64::from(e.shown);
            p.skipped += u64::from(e.skipped);
            p.aim_failed += u64::from(e.aim_failed);
            if e.got > 0 || e.skipped > 0 || e.aim_failed > 0 {
                self.changed = true;
            }
            if e.skipped > 0 {
                out.push(format!(
                    "sync: {me} did not draw {} shot(s) of {them} that arrived (copy dead, in a vehicle, or the shot came too late; {} of {} drawn in all)",
                    e.skipped, p.shown, p.got
                ));
            }
            if e.aim_failed > 0 {
                out.push(format!("sync: {me}'s game refused {} aim order(s) for its copy of {them}", e.aim_failed));
            }
            if e.flags & SYNC_GUN_TASK_MISS != 0 {
                p.gun_task_misses += 1;
                out.push(format!("sync: on {me}'s game the copy of {them} had an aim order but was not aiming (given again; {} time(s) so far)", p.gun_task_misses));
            }
            if e.flags & SYNC_SPAWNED == 0 || e.flags & SYNC_COMPARABLE == 0 {
                p.weapon_off = 0;
                p.aim_off = 0;
                continue;
            }
            // The weapon in the copy's hand against its player's, two reports in a row.
            if e.held != theirs.weapon {
                p.weapon_off = p.weapon_off.saturating_add(1);
                if p.weapon_off >= 2 && !p.weapon_told {
                    p.weapon_told = true;
                    out.push(format!(
                        "sync: MISMATCH {me} sees {them} holding {} but {them} holds {}{}",
                        hex(e.held),
                        hex(theirs.weapon),
                        if e.flags & SYNC_WEAPON_FAILED != 0 { " (its game could not give that weapon to the copy)" } else { "" }
                    ));
                }
            } else {
                if p.weapon_told {
                    out.push(format!("sync: {me} sees {them} holding {} again, as {them} does", hex(e.held)));
                }
                p.weapon_off = 0;
                p.weapon_told = false;
            }
            // Aiming: the copy has an aim order while its player aims. The other way round is fine (it lingers).
            let aims_here = e.flags & SYNC_AIM_ON != 0;
            if theirs.aiming && theirs.weapon != 0 && e.flags & SYNC_PLAYER_AIMS != 0 && !aims_here {
                p.aim_off = p.aim_off.saturating_add(1);
                if p.aim_off >= 2 && !p.aim_told {
                    p.aim_told = true;
                    out.push(format!("sync: MISMATCH {them} aims but {me}'s copy of {them} has no aim order"));
                }
            } else {
                p.aim_off = 0;
                p.aim_told = false;
            }
        }
        // What was relayed to it by its previous report must have arrived by now; then this report's mark.
        for ((shooter, to), p) in self.pairs.iter_mut() {
            if *to != seer {
                continue;
            }
            p.reports = true;
            if p.snap > p.got + p.lost {
                let n = p.snap - p.got - p.lost;
                p.lost += n;
                out.push(format!(
                    "sync: LOST {n} shot(s) of {} on the way to {me} (relayed {}, arrived {})",
                    name(*shooter),
                    p.snap,
                    p.got
                ));
            }
            p.snap = p.relayed;
        }
        out
    }

    /// One line per player who fired, at most once a minute and only when something was counted.
    pub fn summary(&mut self, now: u64, name: &dyn Fn(u16) -> String) -> Vec<String> {
        if !self.changed || now.saturating_sub(self.summary_at) < SUMMARY_EVERY_MS {
            return Vec::new();
        }
        self.changed = false;
        self.summary_at = now;
        let mut ids: Vec<u16> = self.shooters.iter().filter(|(_, s)| s.taken + s.refused + s.reported > 0).map(|(id, _)| *id).collect();
        ids.sort_unstable();
        let mut out = Vec::new();
        for id in ids {
            let s = self.shooters[&id];
            let seers: Vec<String> = self
                .pairs
                .iter()
                .filter(|((a, _), p)| *a == id && p.relayed > 0)
                .map(|((_, b), p)| {
                    if !p.reports {
                        format!("{} {} relayed (sends no report)", name(*b), p.relayed)
                    } else {
                        let extra = if p.lost + p.skipped > 0 { format!(" ({} lost, {} not drawn)", p.lost, p.skipped) } else { String::new() };
                        format!("{} {}/{}{extra}", name(*b), p.shown, p.relayed)
                    }
                })
                .collect();
            let sent = if s.reported > 0 { format!("its client sent {}, ", s.reported) } else { String::new() };
            out.push(format!(
                "sync: shots of {}: {sent}the server took {} (refused {}, lost {}); drawn by: {}",
                name(id),
                s.taken,
                s.refused,
                s.lost,
                if seers.is_empty() { "nobody in range".to_string() } else { seers.join(", ") }
            ));
        }
        out
    }
}

fn hex(w: u32) -> String {
    if w == 0 { "nothing".to_string() } else { format!("0x{w:08X}") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vimp_proto::blob::SyncEntry;

    fn name(id: u16) -> String {
        format!("p{id}")
    }

    fn held_of(w: u32, aiming: bool) -> impl Fn(u16) -> Option<Held> {
        move |_| Some(Held { weapon: w, aiming })
    }

    fn entry(id: u16, got: u16, shown: u16, skipped: u16, held: u32, flags: u8) -> SyncEntry {
        SyncEntry { id, got, shown, skipped, held, flags, aim_failed: 0 }
    }

    const OK: u8 = SYNC_SPAWNED | SYNC_COMPARABLE;

    #[test]
    fn five_shots_north_all_drawn_is_quiet() {
        let mut a = Audit::default();
        for _ in 0..5 {
            a.shot(1, true, [2u16, 3].into_iter());
        }
        // The shooter says it sent 5; player 2 says it got and drew 5; player 3 (a bot) says nothing.
        let none = a.report(1, &SyncReport { sent: 5, entries: vec![] }, &name, &held_of(7, false));
        assert!(none.is_empty(), "{none:?}");
        let r = SyncReport { sent: 0, entries: vec![entry(1, 5, 5, 0, 7, OK)] };
        assert!(a.report(2, &r, &name, &held_of(7, false)).is_empty());
        // The next reports confirm it: still nothing to say.
        assert!(a.report(1, &SyncReport::default(), &name, &held_of(7, false)).is_empty());
        assert!(a.report(2, &SyncReport { sent: 0, entries: vec![entry(1, 0, 0, 0, 7, OK)] }, &name, &held_of(7, false)).is_empty());
        let s = a.summary(SUMMARY_EVERY_MS, &name);
        assert_eq!(s.len(), 1);
        assert!(s[0].contains("shots of p1: its client sent 5, the server took 5 (refused 0, lost 0)"), "{}", s[0]);
        assert!(s[0].contains("p2 5/5") && s[0].contains("p3 5 relayed (sends no report)"), "{}", s[0]);
        assert!(a.summary(2 * SUMMARY_EVERY_MS, &name).is_empty(), "nothing new: no line");
    }

    #[test]
    fn a_shot_lost_on_the_way_down_is_said_one_report_late() {
        let mut a = Audit::default();
        for _ in 0..5 {
            a.shot(1, true, [2u16].into_iter());
        }
        // 3 of 5 arrived when the first report came: they may still be on their way.
        let first = a.report(2, &SyncReport { sent: 0, entries: vec![entry(1, 3, 3, 0, 0, OK)] }, &name, &held_of(0, false));
        assert!(first.is_empty(), "{first:?}");
        // The next report brings one more: one is lost. Said once.
        let second = a.report(2, &SyncReport { sent: 0, entries: vec![entry(1, 1, 1, 0, 0, OK)] }, &name, &held_of(0, false));
        assert_eq!(second, vec!["sync: LOST 1 shot(s) of p1 on the way to p2 (relayed 5, arrived 4)".to_string()]);
        assert!(a.report(2, &SyncReport { sent: 0, entries: vec![entry(1, 0, 0, 0, 0, OK)] }, &name, &held_of(0, false)).is_empty());
        assert_eq!(a.pair(1, 2).unwrap().lost, 1);
    }

    #[test]
    fn a_shot_lost_on_the_way_up_and_a_refused_one() {
        let mut a = Audit::default();
        a.shot(1, true, [2u16].into_iter());
        a.shot(1, false, std::iter::empty());
        // The client sent 4: 2 reached the server (one refused).
        let first = a.report(1, &SyncReport { sent: 4, entries: vec![] }, &name, &held_of(0, false));
        assert_eq!(first.len(), 1);
        assert!(first[0].contains("refused 1 shot(s) of p1"), "{}", first[0]);
        let second = a.report(1, &SyncReport::default(), &name, &held_of(0, false));
        assert_eq!(second, vec!["sync: LOST 2 shot(s) of p1 on the way to the server (its client sent 4, 2 arrived)".to_string()]);
        assert!(a.report(1, &SyncReport::default(), &name, &held_of(0, false)).is_empty(), "said once");
    }

    #[test]
    fn a_shot_that_arrived_and_was_not_drawn() {
        let mut a = Audit::default();
        a.shot(1, true, [2u16].into_iter());
        let l = a.report(2, &SyncReport { sent: 0, entries: vec![entry(1, 1, 0, 1, 0, OK)] }, &name, &held_of(0, false));
        assert_eq!(l.len(), 1);
        assert!(l[0].contains("p2 did not draw 1 shot(s) of p1"), "{}", l[0]);
    }

    #[test]
    fn a_wrong_weapon_is_said_after_two_reports_and_when_fixed() {
        let mut a = Audit::default();
        let flash = 0xEBA4_BBDE;
        let r = |held: u32, flags: u8| SyncReport { sent: 0, entries: vec![entry(1, 0, 0, 0, held, flags)] };
        assert!(a.report(2, &r(0, OK | SYNC_WEAPON_FAILED), &name, &held_of(flash, false)).is_empty(), "one report: may be changing");
        let l = a.report(2, &r(0, OK | SYNC_WEAPON_FAILED), &name, &held_of(flash, false));
        assert_eq!(l, vec!["sync: MISMATCH p2 sees p1 holding nothing but p1 holds 0xEBA4BBDE (its game could not give that weapon to the copy)".to_string()]);
        assert!(a.report(2, &r(0, OK | SYNC_WEAPON_FAILED), &name, &held_of(flash, false)).is_empty(), "said once");
        let fixed = a.report(2, &r(flash, OK), &name, &held_of(flash, false));
        assert_eq!(fixed, vec!["sync: p2 sees p1 holding 0xEBA4BBDE again, as p1 does".to_string()]);
        // In a vehicle the hand is not compared.
        assert!(a.report(2, &r(0, SYNC_SPAWNED), &name, &held_of(flash, false)).is_empty());
        assert!(a.report(2, &r(0, SYNC_SPAWNED), &name, &held_of(flash, false)).is_empty());
    }

    #[test]
    fn a_copy_that_does_not_aim_and_a_gun_task_miss() {
        let mut a = Audit::default();
        let r = |flags: u8| SyncReport { sent: 0, entries: vec![entry(1, 0, 0, 0, 7, flags)] };
        assert!(a.report(2, &r(OK | SYNC_PLAYER_AIMS), &name, &held_of(7, true)).is_empty());
        let l = a.report(2, &r(OK | SYNC_PLAYER_AIMS), &name, &held_of(7, true));
        assert_eq!(l, vec!["sync: MISMATCH p1 aims but p2's copy of p1 has no aim order".to_string()]);
        assert!(a.report(2, &r(OK | SYNC_PLAYER_AIMS | SYNC_AIM_ON), &name, &held_of(7, true)).is_empty());
        // The copy still aims a moment after its player stopped: fine.
        assert!(a.report(2, &r(OK | SYNC_AIM_ON), &name, &held_of(7, false)).is_empty());
        let miss = a.report(2, &r(OK | SYNC_AIM_ON | SYNC_PLAYER_AIMS | SYNC_GUN_TASK_MISS), &name, &held_of(7, true));
        assert_eq!(miss.len(), 1);
        assert!(miss[0].contains("was not aiming"), "{}", miss[0]);
    }

    #[test]
    fn a_player_who_left_is_forgotten() {
        let mut a = Audit::default();
        a.shot(1, true, [2u16].into_iter());
        a.shot(2, true, [1u16].into_iter());
        a.forget(1);
        assert!(a.pair(1, 2).is_none() && a.pair(2, 1).is_none() && a.shooter(1).is_none() && a.shooter(2).is_some());
    }

    #[test]
    fn weapon_nodes() {
        assert_eq!(normalize(0), 0);
        assert_eq!(normalize(0xA271_9263), 0);
        assert_eq!(normalize(0x5595_784F), 0);
        assert_eq!(normalize(0x8000_0000_9FCA_D864), 0x9FCA_D864);
        let mut d = 0x9FCA_D864u64.to_le_bytes().to_vec();
        assert_eq!(read_weapon_node(&d), Some(Held { weapon: 0x9FCA_D864, aiming: false }));
        d.push(1);
        assert_eq!(read_weapon_node(&d), Some(Held { weapon: 0x9FCA_D864, aiming: true }));
        assert_eq!(read_weapon_node(&[1, 2]), None);
    }
}
