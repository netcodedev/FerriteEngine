//! Scatter instances as they are kept and drawn: 24 bytes each instead of
//! a 4×4 matrix (64 bytes) plus the placement it was made from.
//!
//! An instance's position is stored relative to the box its block of
//! instances stands in (`Frame`, a chunk's or a detail cell's), as 16 bits
//! per axis: about half a millimetre across a detail cell and two across a
//! chunk. The rest is packed as tight as it still reads back the same to
//! the eye:
//!
//! | word | bits 0..16            | bits 16..32          |
//! |------|-----------------------|----------------------|
//! | 0    | x (unorm 16)          | z (unorm 16)         |
//! | 1    | y (unorm 16)          | yaw (turns × 65536)  |
//! | 2    | up, octahedral x (snorm 16) | up, octahedral y (snorm 16) |
//! | 3    | scale x (half)        | scale y (half)       |
//! | 4    | scale z (half)        | tint r (half)        |
//! | 5    | tint g (half)         | tint b (half)        |
//!
//! `scatter_instanced_vertex.glsl` unpacks the same words into the same
//! transform as `Placement::matrix` (see `matrix` here, its CPU twin).

use std::f32::consts::TAU;

use cgmath::{InnerSpace, Matrix4, Vector3};
use half::f16;

use super::graph::Placement;

/// One instance (see the module's table).
pub type Packed = [u32; 6];

/// The box the positions of a block of instances are stored relative to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    pub origin: [f32; 3],
    /// Edge lengths, never 0.
    pub extent: [f32; 3],
}

impl Frame {
    /// For instances placed by hand at the origin (previews).
    pub const UNIT: Frame = Frame { origin: [0.0; 3], extent: [1.0; 3] };

    /// The smallest box around where `placements` stand.
    pub fn around(placements: &[Placement]) -> Self {
        if placements.is_empty() {
            return Self::UNIT;
        }
        let mut min = [f32::MAX; 3];
        let mut max = [f32::MIN; 3];
        for p in placements {
            for axis in 0..3 {
                min[axis] = min[axis].min(p.position[axis]);
                max[axis] = max[axis].max(p.position[axis]);
            }
        }
        Frame { origin: min, extent: [0, 1, 2].map(|axis| (max[axis] - min[axis]).max(1e-3)) }
    }
}

fn unorm16(v: f32) -> u32 {
    (v.clamp(0.0, 1.0) * 65535.0).round() as u32
}

fn snorm16(v: f32) -> u32 {
    ((v.clamp(-1.0, 1.0) * 32767.0).round() as i32 as i16) as u16 as u32
}

fn from_snorm16(bits: u32) -> f32 {
    ((bits & 0xffff) as u16 as i16 as f32 / 32767.0).clamp(-1.0, 1.0)
}

fn halves(low: f32, high: f32) -> u32 {
    f16::from_f32(low).to_bits() as u32 | (f16::from_f32(high).to_bits() as u32) << 16
}

fn from_halves(word: u32) -> (f32, f32) {
    (f16::from_bits(word as u16).to_f32(), f16::from_bits((word >> 16) as u16).to_f32())
}

fn sign_not_zero(v: f32) -> f32 {
    if v < 0.0 {
        -1.0
    } else {
        1.0
    }
}

/// A unit vector folded onto the square `[-1, 1]²` (octahedral), with y
/// as the axis whose upper half lies inside.
fn octahedral(n: [f32; 3]) -> [f32; 2] {
    let l1 = n[0].abs() + n[1].abs() + n[2].abs();
    if l1 <= 0.0 {
        return [0.0, 0.0];
    }
    let (x, y, z) = (n[0] / l1, n[1] / l1, n[2] / l1);
    if y >= 0.0 {
        [x, z]
    } else {
        [(1.0 - z.abs()) * sign_not_zero(x), (1.0 - x.abs()) * sign_not_zero(z)]
    }
}

fn from_octahedral([x, z]: [f32; 2]) -> [f32; 3] {
    let y = 1.0 - x.abs() - z.abs();
    let (x, z) = if y < 0.0 {
        ((1.0 - z.abs()) * sign_not_zero(x), (1.0 - x.abs()) * sign_not_zero(z))
    } else {
        (x, z)
    };
    let v = Vector3::new(x, y, z).normalize();
    [v.x, v.y, v.z]
}

/// `placement` relative to `frame`.
pub fn pack(placement: &Placement, frame: &Frame) -> Packed {
    let Placement { position, yaw, up, scale, tint } = *placement;
    let q = |axis: usize| unorm16((position[axis] - frame.origin[axis]) / frame.extent[axis]);
    let turns = (yaw.rem_euclid(TAU) / TAU * 65536.0).round() as u32 & 0xffff;
    let up = Vector3::from(up);
    let up = if up.magnitude2() > 0.0 { up.normalize() } else { Vector3::unit_y() };
    let [ox, oy] = octahedral([up.x, up.y, up.z]);
    [
        q(0) | q(2) << 16,
        q(1) | turns << 16,
        snorm16(ox) | snorm16(oy) << 16,
        halves(scale[0], scale[1]),
        halves(scale[2], tint[0]),
        halves(tint[1], tint[2]),
    ]
}

/// What `pack` stored, as a placement again (to the precision kept).
pub fn unpack(packed: &Packed, frame: &Frame) -> Placement {
    let unorm = |bits: u32| (bits & 0xffff) as f32 / 65535.0;
    let at = |axis: usize, bits: u32| frame.origin[axis] + unorm(bits) * frame.extent[axis];
    let position = [at(0, packed[0]), at(1, packed[1]), at(2, packed[0] >> 16)];
    let yaw = (packed[1] >> 16) as f32 * (TAU / 65536.0);
    let up = from_octahedral([from_snorm16(packed[2]), from_snorm16(packed[2] >> 16)]);
    let (sx, sy) = from_halves(packed[3]);
    let (sz, r) = from_halves(packed[4]);
    let (g, b) = from_halves(packed[5]);
    Placement { position, yaw, up, scale: [sx, sy, sz], tint: [r, g, b] }
}

/// The transform (with the tint in its bottom row, as `Placement::matrix`
/// has it) the vertex shader builds from `packed`.
pub fn matrix(packed: &Packed, frame: &Frame) -> Matrix4<f32> {
    unpack(packed, frame).matrix()
}

/// Where `packed` stands (its base).
pub fn position(packed: &Packed, frame: &Frame) -> [f32; 3] {
    unpack(packed, frame).position
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placement(k: u32) -> Placement {
        let f = |s: u32| ((k.wrapping_mul(2654435761).wrapping_add(s * 40503) >> 8) % 10_000) as f32 / 10_000.0;
        let up = Vector3::new(f(1) - 0.5, 1.0, f(2) - 0.5).normalize();
        Placement {
            position: [100.0 + f(3) * 32.0, -20.0 + f(4) * 128.0, -64.0 + f(5) * 32.0],
            yaw: f(6) * 20.0 - 10.0,
            up: [up.x, up.y, up.z],
            scale: [0.3 + f(7), 0.3 + f(8) * 2.0, 0.3 + f(9)],
            tint: [0.6 + f(10) * 0.6, 0.7 + f(11) * 0.5, 0.5 + f(12)],
        }
    }

    #[test]
    fn a_packed_instance_stands_where_it_stood_to_the_millimetre() {
        let placements: Vec<Placement> = (0..2000).map(placement).collect();
        let frame = Frame::around(&placements);
        for p in &placements {
            let back = unpack(&pack(p, &frame), &frame);
            for axis in 0..3 {
                // 128 m over 16 bits: 2 mm at most, half of it rounding.
                assert!((back.position[axis] - p.position[axis]).abs() < 1.1e-3, "{p:?} {back:?}");
            }
            let a = p.matrix();
            let b = back.matrix();
            // Every corner of a 1 m box around the base lands within 2 mm.
            for corner in [[1.0, 1.0, 1.0], [-1.0, 0.0, 1.0], [0.0, 2.0, -1.0]] {
                let c = cgmath::Vector4::new(corner[0], corner[1], corner[2], 1.0);
                let (pa, pb) = (a * c, b * c);
                let d = Vector3::new(pa.x - pb.x, pa.y - pb.y, pa.z - pb.z).magnitude();
                assert!(d < 5e-3, "{d} {p:?}");
            }
            for c in 0..3 {
                assert!((back.tint[c] - p.tint[c]).abs() < 2e-3);
                assert!((back.scale[c] - p.scale[c]).abs() / p.scale[c] < 1e-3);
            }
        }
    }

    #[test]
    fn upright_untinted_instances_read_back_exactly_upright_and_untinted() {
        let p = Placement::upright([3.0, 4.0, 5.0], 1.0);
        let back = unpack(&pack(&p, &Frame::UNIT), &Frame::UNIT);
        assert_eq!(back.up, [0.0, 1.0, 0.0]);
        assert_eq!(back.tint, [1.0; 3]);
        assert_eq!(back.scale, [1.0; 3]);
        // The tint row of the matrix is zero: a plain transform.
        let m = matrix(&pack(&p, &Frame::UNIT), &Frame::UNIT);
        assert_eq!([m.x.w, m.y.w, m.z.w], [0.0; 3]);
    }

    #[test]
    fn directions_all_round_the_sphere_survive_the_folding() {
        for k in 0..500 {
            let a = k as f32 * 0.37;
            let b = (k as f32 * 0.11).sin() * std::f32::consts::FRAC_PI_2;
            let n = [a.cos() * b.cos(), b.sin(), a.sin() * b.cos()];
            let [ox, oy] = octahedral(n);
            let back = from_octahedral([from_snorm16(snorm16(ox)), from_snorm16(snorm16(oy))]);
            let dot = n[0] * back[0] + n[1] * back[1] + n[2] * back[2];
            assert!(dot > 0.99999, "{n:?} {back:?}");
        }
    }

    #[test]
    fn a_turn_wraps_around() {
        let frame = Frame::UNIT;
        for yaw in [0.0, 1.0, TAU - 1e-4, -0.5, 13.0] {
            let back = unpack(&pack(&Placement::upright([0.0; 3], yaw), &frame), &frame).yaw;
            let d = (back - yaw).rem_euclid(TAU);
            assert!(d.min(TAU - d) < 1e-3, "{yaw} {back}");
        }
    }
}
