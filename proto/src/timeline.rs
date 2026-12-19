//! Where a remote entity is, on the shared clock: the reference for the client's playback
//! (client/vimp.cpp does the same in C++), and what the tests measure.

use std::collections::VecDeque;

use crate::{tdiff, Pose};

/// The poses of one entity by the shared-clock time they were taken. A receiver plays them a
/// fixed delay behind the clock: between two samples it interpolates; past the last one it
/// carries it forward by its velocity, for at most `max_extrapolate_ms`.
#[derive(Debug, Clone)]
pub struct Timeline {
    samples: VecDeque<(u32, Pose)>,
    pub max_extrapolate_ms: u32,
    /// N7: cubic Hermite position interpolation using velocity tangents (mirrors client/interp.h).
    pub hermite: bool,
    cap: usize,
}

impl Default for Timeline {
    fn default() -> Self {
        Timeline { samples: VecDeque::new(), max_extrapolate_ms: 250, hermite: false, cap: 64 }
    }
}

impl Timeline {
    /// Adds a pose taken at `t`, in time order whatever order it arrived in; a repeat is ignored.
    pub fn push(&mut self, t: u32, p: Pose) {
        let i = self.samples.partition_point(|(s, _)| tdiff(*s, t) < 0);
        if self.samples.get(i).is_some_and(|(s, _)| *s == t) {
            return;
        }
        // Older than everything kept and the buffer is full: of no use.
        if i == 0 && self.samples.len() >= self.cap {
            return;
        }
        self.samples.insert(i, (t, p));
        while self.samples.len() > self.cap {
            self.samples.pop_front();
        }
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    pub fn last_t(&self) -> Option<u32> {
        self.samples.back().map(|s| s.0)
    }

    /// The `i`-th pose kept, oldest first, with its time.
    pub fn nth(&self, i: usize) -> Option<(u32, Pose)> {
        self.samples.get(i).copied()
    }

    /// The pose at shared-clock time `t`.
    pub fn at(&self, t: u32) -> Option<Pose> {
        let (first_t, first) = *self.samples.front()?;
        let (last_t, last) = *self.samples.back()?;
        if tdiff(t, last_t) >= 0 {
            let dt = (tdiff(t, last_t) as u32).min(self.max_extrapolate_ms) as f32 / 1000.0;
            let mut out = last;
            for k in 0..3 {
                out.pos[k] += last.vel[k] * dt;
            }
            return Some(out);
        }
        if tdiff(t, first_t) <= 0 {
            return Some(first);
        }
        let i = self.samples.partition_point(|(s, _)| tdiff(*s, t) <= 0);
        let (ta, a) = self.samples[i - 1];
        let (tb, b) = self.samples[i];
        let span_ms = tdiff(tb, ta).max(1) as f32;
        let span_s = span_ms / 1000.0;
        let f = (tdiff(t, ta) as f32 / span_ms).clamp(0.0, 1.0);
        let mut out = b;
        let mut curved = false;
        if self.hermite && span_s > 0.0 && span_s <= 0.4 {
            let mut d2 = 0.0f32;
            for k in 0..3 {
                let d = b.pos[k] - a.pos[k];
                d2 += d * d;
            }
            if d2 <= 64.0 {
                let mut sec = [0.0f32; 3];
                let mut s2 = 0.0f32;
                for k in 0..3 {
                    sec[k] = (b.pos[k] - a.pos[k]) / span_s;
                    s2 += sec[k] * sec[k];
                }
                let slack = 3.0 + s2.sqrt();
                let fit = |v: [f32; 3]| -> [f32; 3] {
                    let mut dd = 0.0f32;
                    for k in 0..3 {
                        let d = v[k] - sec[k];
                        dd += d * d;
                    }
                    if dd.is_finite() && dd <= slack * slack { v } else { sec }
                };
                let m0 = fit(a.vel);
                let m1 = fit(b.vel);
                let f2 = f * f;
                let f3 = f2 * f;
                let (h00, h10, h01, h11) = (2.0 * f3 - 3.0 * f2 + 1.0, f3 - 2.0 * f2 + f, -2.0 * f3 + 3.0 * f2, f3 - f2);
                let (d00, d10, d01, d11) = (6.0 * f2 - 6.0 * f, 3.0 * f2 - 4.0 * f + 1.0, -6.0 * f2 + 6.0 * f, 3.0 * f2 - 2.0 * f);
                for k in 0..3 {
                    out.pos[k] = h00 * a.pos[k] + h10 * span_s * m0[k] + h01 * b.pos[k] + h11 * span_s * m1[k];
                    out.vel[k] = (d00 * a.pos[k] + d10 * span_s * m0[k] + d01 * b.pos[k] + d11 * span_s * m1[k]) / span_s;
                }
                curved = true;
            }
        }
        if !curved {
            for k in 0..3 {
                out.pos[k] = a.pos[k] + (b.pos[k] - a.pos[k]) * f;
                out.vel[k] = a.vel[k] + (b.vel[k] - a.vel[k]) * f;
            }
        }
        let d = (b.heading - a.heading + 540.0).rem_euclid(360.0) - 180.0;
        out.heading = (a.heading + d * f).rem_euclid(360.0);
        for k in 0..2 {
            out.rot[k] = a.rot[k] + (b.rot[k] - a.rot[k]) * f;
        }
        // A state (jumping, in a car) shows from the sample that has it.
        out.flags = if f < 0.5 { a.flags } else { b.flags };
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at_x(x: f32, vx: f32) -> Pose {
        Pose { pos: [x, 0.0, 0.0], vel: [vx, 0.0, 0.0], ..Pose::default() }
    }

    #[test]
    fn interpolates_in_time_order_whatever_the_arrival_order() {
        let mut tl = Timeline::default();
        tl.push(100, at_x(1.0, 0.0));
        tl.push(0, at_x(0.0, 0.0));
        tl.push(100, at_x(9.0, 0.0)); // a repeat
        assert_eq!(tl.len(), 2);
        assert!((tl.at(50).unwrap().pos[0] - 0.5).abs() < 1e-5);
        assert_eq!(tl.at(0).unwrap().pos[0], 0.0);
    }

    #[test]
    fn extrapolates_a_little_past_the_last_sample() {
        let mut tl = Timeline::default();
        tl.push(1000, at_x(0.0, 2.0));
        assert!((tl.at(1100).unwrap().pos[0] - 0.2).abs() < 1e-5);
        assert!((tl.at(5000).unwrap().pos[0] - 0.5).abs() < 1e-5); // capped at 250 ms
    }

    #[test]
    fn heading_takes_the_short_way_round() {
        let mut tl = Timeline::default();
        tl.push(0, Pose { heading: 350.0, ..Pose::default() });
        tl.push(100, Pose { heading: 10.0, ..Pose::default() });
        let h = tl.at(50).unwrap().heading;
        assert!(h < 0.01 || h > 359.99, "{h}");
    }

    #[test]
    fn works_across_the_clock_wrap() {
        let mut tl = Timeline::default();
        tl.push(u32::MAX - 49, at_x(0.0, 0.0));
        tl.push(50, at_x(1.0, 0.0));
        assert!((tl.at(0).unwrap().pos[0] - 0.5).abs() < 0.02);
    }

    #[test]
    fn hermite_curves_through_turns() {
        let mut tl = Timeline { hermite: true, ..Timeline::default() };
        // Quarter-circle turn: starts at (1, 0) moving +y, ends at (0, 1) moving -x.
        tl.push(0, Pose { pos: [1.0, 0.0, 0.0], vel: [0.0, 15.7, 0.0], ..Pose::default() });
        tl.push(100, Pose { pos: [0.0, 1.0, 0.0], vel: [-15.7, 0.0, 0.0], ..Pose::default() });
        let mid = tl.at(50).unwrap();
        // Straight line midpoint is (0.5, 0.5); Hermite bulges outward toward (0.707, 0.707).
        assert!(mid.pos[0] > 0.6 && mid.pos[1] > 0.6, "pos={:?}", mid.pos);
    }
}
