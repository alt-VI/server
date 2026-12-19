//! Entities by place: a uniform grid of square cells, so who is in range of whom is looked up (the cells around a
//! player) and not scanned (every entity for every player).

use std::collections::HashMap;

/// Side of a cell, in metres: a 300 m range covers about 60 of them.
pub const CELL: f32 = 100.0;
/// Fewer entities than this are scanned as they are: the grid costs more than it saves.
pub const GRID_MIN_ENTITIES: usize = 128;

/// A cell's number along one axis.
fn cell_of(v: f32) -> i32 {
    (v / CELL).floor().clamp(-1.0e6, 1.0e6) as i32
}

#[derive(Default)]
pub struct Grid {
    cells: HashMap<(i32, i32), Vec<u16>>,
    rebuilds: u32,
}

impl Grid {
    /// Puts each `(net, [x, y, z])` in its cell, forgetting what was there (the buffers are kept). A position that is
    /// not a number is in no cell: nobody is in range of it.
    pub fn rebuild(&mut self, items: impl Iterator<Item = (u16, [f32; 3])>) {
        for v in self.cells.values_mut() {
            v.clear();
        }
        for (net, p) in items {
            if p[0].is_finite() && p[1].is_finite() {
                self.cells.entry((cell_of(p[0]), cell_of(p[1]))).or_default().push(net);
            }
        }
        self.rebuilds = self.rebuilds.wrapping_add(1);
        if self.rebuilds % 512 == 0 {
            self.cells.retain(|_, v| !v.is_empty());
        }
    }

    /// Adds to `out`, ascending, every entity that may lie within `r2` (a squared distance) of `at`: those in the cells
    /// the circle touches (flat: height only brings an entity nearer in the cells, never into one outside).
    pub fn near(&self, at: [f32; 3], r2: f32, out: &mut Vec<u16>) {
        let from = out.len();
        if !at[0].is_finite() || !at[1].is_finite() || !r2.is_finite() {
            return;
        }
        let r = r2.max(0.0).sqrt();
        let (x0, x1) = (cell_of(at[0] - r), cell_of(at[0] + r));
        let (y0, y1) = (cell_of(at[1] - r), cell_of(at[1] + r));
        for cx in x0..=x1 {
            // How far this column of cells is from the player along x.
            let dx = (cx as f32 * CELL - at[0]).max(at[0] - (cx as f32 + 1.0) * CELL).max(0.0);
            for cy in y0..=y1 {
                let dy = (cy as f32 * CELL - at[1]).max(at[1] - (cy as f32 + 1.0) * CELL).max(0.0);
                if dx * dx + dy * dy > r2 {
                    continue;
                }
                if let Some(v) = self.cells.get(&(cx, cy)) {
                    out.extend_from_slice(v);
                }
            }
        }
        out[from..].sort_unstable();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_finds_what_a_scan_finds_and_in_the_same_order() {
        let mut g = Grid::default();
        let mut s = 12345u64;
        let mut rnd = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s % 100_000) as f32 / 100.0 - 500.0
        };
        let pts: Vec<(u16, [f32; 3])> = (1..=600u16).map(|n| (n, [rnd(), rnd(), rnd() / 10.0])).collect();
        g.rebuild(pts.iter().copied());
        for _ in 0..200 {
            let at = [rnd(), rnd(), 0.0];
            let r2 = 350.0f32 * 350.0;
            let mut got = Vec::new();
            g.near(at, r2, &mut got);
            let want: Vec<u16> = pts
                .iter()
                .filter(|(_, p)| (p[0] - at[0]).powi(2) + (p[1] - at[1]).powi(2) + (p[2] - at[2]).powi(2) <= r2)
                .map(|(n, _)| *n)
                .collect();
            for n in &want {
                assert!(got.contains(n), "{n} is in range and not found");
            }
            assert!(got.windows(2).all(|w| w[0] < w[1]), "ascending, once each");
            assert!(got.len() < pts.len(), "not all of them");
        }
    }

    #[test]
    fn a_position_that_is_not_a_number_is_nowhere() {
        let mut g = Grid::default();
        g.rebuild([(1u16, [f32::NAN, 0.0, 0.0]), (2, [1.0e30, 0.0, 0.0]), (3, [5.0, 5.0, 0.0])].into_iter());
        let mut v = Vec::new();
        g.near([0.0, 0.0, 0.0], 100.0 * 100.0, &mut v);
        assert_eq!(v, vec![3]);
        g.rebuild(std::iter::empty());
        v.clear();
        g.near([0.0, 0.0, 0.0], 1.0e4, &mut v);
        assert!(v.is_empty());
    }
}
