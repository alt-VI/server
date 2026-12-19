//! Recordings: the client's `record=1` CSV (t_ms,x,y,z,heading,vx,vy,vz,flags,model).

use crate::Pose;

/// A recording's rows as (ms from its first row, pose with flags), and the model of its first row.
pub fn parse(text: &str) -> (Vec<(u64, Pose)>, Option<u64>) {
    let mut rows = Vec::new();
    let mut model = None;
    let mut t0 = None;
    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split(',').map(str::trim).collect();
        if f.len() < 9 {
            continue;
        }
        let n: Vec<Option<f32>> = f[1..8].iter().map(|v| v.parse::<f32>().ok()).collect();
        let (Some(t), true) = (f[0].parse::<u64>().ok(), n.iter().all(Option::is_some)) else {
            continue;
        };
        let n: Vec<f32> = n.into_iter().flatten().collect();
        let flags = f[8].parse::<u8>().unwrap_or(0);
        if model.is_none() {
            model = f.get(9).and_then(|m| u64::from_str_radix(m.trim_start_matches("0x"), 16).ok());
        }
        let t0 = *t0.get_or_insert(t);
        if t < t0 {
            continue;
        }
        rows.push((t - t0, Pose { pos: [n[0], n[1], n[2]], heading: n[3], vel: [n[4], n[5], n[6]], flags, rot: [0.0; 2], spin: None }));
    }
    (rows, model)
}

/// The recorded pose at `t` ms from the start, between the rows around it.
pub fn at(rows: &[(u64, Pose)], t: u64) -> Pose {
    let i = rows.partition_point(|(rt, _)| *rt <= t);
    if i == 0 {
        return rows[0].1;
    }
    if i >= rows.len() {
        return rows[rows.len() - 1].1;
    }
    let (ta, a) = rows[i - 1];
    let (tb, b) = rows[i];
    let f = (t - ta) as f32 / (tb - ta).max(1) as f32;
    let mut out = a;
    for k in 0..3 {
        out.pos[k] = a.pos[k] + (b.pos[k] - a.pos[k]) * f;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recording_is_read_with_its_flags_and_model() {
        let (rows, model) = parse(
            "t_ms,x,y,z,heading,vx,vy,vz,flags,model\n\
             1000,1.0,2.0,3.0,90.0,0.5,0.0,0.0,2,0x6B13B6B43F959856\n\
             1050,1.1,2.0,3.0,91.0,0.5,0.0,0.0,6,0x6B13B6B43F959856\n\
             garbage line\n",
        );
        assert_eq!(model, Some(0x6B13_B6B4_3F95_9856));
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].0, rows[1].0), (0, 50));
        assert_eq!(rows[1].1.flags, 6);
        assert!((at(&rows, 25).pos[0] - 1.05).abs() < 1e-5);
    }
}
