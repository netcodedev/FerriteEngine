//! A coarser tier made from a model of alpha cards (grass, ferns): each
//! card, a connected piece of a few triangles cut around its texture,
//! becomes one quad of four of its own corners, so its look (the texture,
//! cut out) stays and only the trim around it gets coarser.
//!
//! Grass costs the GPU by its triangles, not its pixels (measured
//! 2026-12-16: a quarter of the pixels, nearly the same time), and far off
//! a card is a few pixels whatever its trim. The quad keeps four of the
//! card's own vertices (position, normal, texture coordinates, colour),
//! the four whose texture coordinates span the most: nothing new is
//! sampled from the atlas, and the wind's mask (the colours) is as it was.

use std::collections::HashMap;

use crate::core::model::SubmeshData;

/// A card with more triangles than this is no card: kept as it is.
const MAX_CARD_TRIANGLES: usize = 12;

/// The coarser tier of a tier's submeshes: each with its cards as quads
/// (or as it was, where that saves nothing). `None` if no submesh gets
/// fewer triangles.
pub(super) fn far_tier(submeshes: &[SubmeshData]) -> Option<Vec<SubmeshData>> {
    let mut saved = false;
    let tier = submeshes
        .iter()
        .map(|submesh| match cards_to_quads(submesh) {
            Some(quads) => {
                saved = true;
                quads
            }
            None => SubmeshData {
                positions: submesh.positions.clone(),
                normals: submesh.normals.clone(),
                uvs: submesh.uvs.clone(),
                colors: submesh.colors.clone(),
                indices: submesh.indices.clone(),
                material_index: submesh.material_index,
            },
        })
        .collect();
    saved.then_some(tier)
}

/// `submesh` with each card as a quad (see the module), or `None` when that
/// would not save anything.
pub(super) fn cards_to_quads(submesh: &SubmeshData) -> Option<SubmeshData> {
    let triangles = submesh.indices.len() / 3;
    if triangles == 0 || submesh.uvs.len() != submesh.positions.len() {
        return None;
    }
    let mut out = SubmeshData {
        positions: Vec::new(),
        normals: Vec::new(),
        uvs: Vec::new(),
        colors: Vec::new(),
        indices: Vec::new(),
        material_index: submesh.material_index,
    };
    // Each source vertex once in the result.
    let mut taken: HashMap<u32, u32> = HashMap::new();
    let mut take = |out: &mut SubmeshData, v: u32| -> u32 {
        *taken.entry(v).or_insert_with(|| {
            let i = v as usize;
            out.positions.push(submesh.positions[i]);
            out.normals.push(submesh.normals.get(i).copied().unwrap_or([0.0, 1.0, 0.0]));
            out.uvs.push(submesh.uvs[i]);
            out.colors.push(submesh.colors.get(i).copied().unwrap_or(u32::MAX));
            (out.positions.len() - 1) as u32
        })
    };
    for card in cards(&submesh.indices, submesh.positions.len()) {
        let quad = (card.len() > 2 && card.len() <= MAX_CARD_TRIANGLES)
            .then(|| quad_of(submesh, &card))
            .flatten();
        match quad {
            Some(corners) => {
                for &v in &[corners[0], corners[1], corners[2], corners[0], corners[2], corners[3]] {
                    let at = take(&mut out, v);
                    out.indices.push(at);
                }
            }
            None => {
                for &t in &card {
                    for k in 0..3 {
                        let at = take(&mut out, submesh.indices[t * 3 + k]);
                        out.indices.push(at);
                    }
                }
            }
        }
    }
    (out.indices.len() < submesh.indices.len()).then_some(out)
}

/// The triangles of each card (connected by shared vertices), in the order
/// they first appear.
fn cards(indices: &[u32], vertices: usize) -> Vec<Vec<usize>> {
    let mut parent: Vec<usize> = (0..vertices).collect();
    fn root(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }
    for t in indices.chunks_exact(3) {
        let a = root(&mut parent, t[0] as usize);
        for &v in &t[1..] {
            let b = root(&mut parent, v as usize);
            parent[b] = a;
        }
    }
    let mut order: HashMap<usize, usize> = HashMap::new();
    let mut out: Vec<Vec<usize>> = Vec::new();
    for (t, tri) in indices.chunks_exact(3).enumerate() {
        let r = root(&mut parent, tri[0] as usize);
        let at = *order.entry(r).or_insert_with(|| {
            out.push(Vec::new());
            out.len() - 1
        });
        out[at].push(t);
    }
    out
}

/// Four corners of `card` (vertex indices, in order around), facing as its
/// triangles do: of the vertices on the hull of its texture coordinates,
/// the four spanning the most there. `None` if they span (next to)
/// nothing.
fn quad_of(submesh: &SubmeshData, card: &[usize]) -> Option<[u32; 4]> {
    let mut vertices: Vec<u32> = card.iter().flat_map(|&t| submesh.indices[t * 3..t * 3 + 3].iter().copied()).collect();
    vertices.sort_unstable();
    vertices.dedup();
    let uv = |v: u32| submesh.uvs[v as usize];
    let hull = hull(&vertices, uv);
    if hull.len() < 4 {
        return None;
    }
    // The hulls of cards are small (six or so): every four of them.
    let area = |q: [u32; 4]| -> f32 {
        let p = q.map(uv);
        let mut sum = 0.0;
        for i in 0..4 {
            let (a, b) = (p[i], p[(i + 1) % 4]);
            sum += a[0] * b[1] - b[0] * a[1];
        }
        sum.abs() * 0.5
    };
    let n = hull.len();
    let mut best: Option<([u32; 4], f32)> = None;
    for a in 0..n {
        for b in a + 1..n {
            for c in b + 1..n {
                for d in c + 1..n {
                    let q = [hull[a], hull[b], hull[c], hull[d]];
                    let s = area(q);
                    if best.is_none_or(|(_, top)| s > top) {
                        best = Some((q, s));
                    }
                }
            }
        }
    }
    let (mut quad, spanned) = best?;
    let full = {
        let mut sum = 0.0;
        for i in 0..n {
            let (a, b) = (uv(hull[i]), uv(hull[(i + 1) % n]));
            sum += a[0] * b[1] - b[0] * a[1];
        }
        sum.abs() * 0.5
    };
    if spanned <= full * 0.25 || spanned < 1e-8 {
        return None;
    }
    // Facing: the card's own (its triangles' summed normals, as wound).
    let p = |v: u32| submesh.positions[v as usize];
    let normal_of = |a: [f32; 3], b: [f32; 3], c: [f32; 3]| {
        let (u, w) = ([b[0] - a[0], b[1] - a[1], b[2] - a[2]], [c[0] - a[0], c[1] - a[1], c[2] - a[2]]);
        [u[1] * w[2] - u[2] * w[1], u[2] * w[0] - u[0] * w[2], u[0] * w[1] - u[1] * w[0]]
    };
    let mut facing = [0.0f32; 3];
    for &t in card {
        let i = &submesh.indices[t * 3..t * 3 + 3];
        let n = normal_of(p(i[0]), p(i[1]), p(i[2]));
        for k in 0..3 {
            facing[k] += n[k];
        }
    }
    let mut quad_facing = [0.0f32; 3];
    for tri in [[quad[0], quad[1], quad[2]], [quad[0], quad[2], quad[3]]] {
        let n = normal_of(p(tri[0]), p(tri[1]), p(tri[2]));
        for k in 0..3 {
            quad_facing[k] += n[k];
        }
    }
    if (0..3).map(|k| facing[k] * quad_facing[k]).sum::<f32>() < 0.0 {
        quad.reverse();
    }
    Some(quad)
}

/// The vertices on the convex hull of their texture coordinates, in order
/// around (Andrew's monotone chain).
fn hull(vertices: &[u32], uv: impl Fn(u32) -> [f32; 2]) -> Vec<u32> {
    let mut points: Vec<u32> = vertices.to_vec();
    points.sort_by(|&a, &b| {
        let (p, q) = (uv(a), uv(b));
        p[0].total_cmp(&q[0]).then(p[1].total_cmp(&q[1]))
    });
    points.dedup_by(|a, b| uv(*a) == uv(*b));
    if points.len() < 3 {
        return points;
    }
    let cross = |o: u32, a: u32, b: u32| {
        let (o, a, b) = (uv(o), uv(a), uv(b));
        (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0])
    };
    let mut lower: Vec<u32> = Vec::new();
    for &p in &points {
        while lower.len() >= 2 && cross(lower[lower.len() - 2], lower[lower.len() - 1], p) <= 0.0 {
            lower.pop();
        }
        lower.push(p);
    }
    let mut upper: Vec<u32> = Vec::new();
    for &p in points.iter().rev() {
        while upper.len() >= 2 && cross(upper[upper.len() - 2], upper[upper.len() - 1], p) <= 0.0 {
            upper.pop();
        }
        upper.push(p);
    }
    lower.pop();
    upper.pop();
    lower.extend(upper);
    lower
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A card: a hexagon in the x-y plane, fanned from its first corner,
    /// texture coordinates = position (scaled), moved by `at`.
    fn hexagon(out: &mut SubmeshData, at: [f32; 3]) {
        let base = out.positions.len() as u32;
        let corners = [[0.0, 0.0], [1.0, 0.0], [1.5, 0.8], [1.0, 1.6], [0.0, 1.6], [-0.5, 0.8]];
        for c in corners {
            out.positions.push([c[0] + at[0], c[1] + at[1], at[2]]);
            out.normals.push([0.0, 0.0, 1.0]);
            out.uvs.push([c[0] * 0.1 + 0.2, c[1] * 0.1]);
            out.colors.push(0xFF00_00FF);
        }
        for k in 1..5 {
            out.indices.extend_from_slice(&[base, base + k, base + k + 1]);
        }
    }

    fn empty() -> SubmeshData {
        SubmeshData { positions: vec![], normals: vec![], uvs: vec![], colors: vec![], indices: vec![], material_index: 3 }
    }

    fn facing(s: &SubmeshData, t: usize) -> f32 {
        let p = |k: usize| s.positions[s.indices[t * 3 + k] as usize];
        let (a, b, c) = (p(0), p(1), p(2));
        (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
    }

    #[test]
    fn each_card_becomes_a_quad_of_its_own_corners_facing_as_it_did() {
        let mut card = empty();
        hexagon(&mut card, [0.0, 0.0, 0.0]);
        hexagon(&mut card, [5.0, 0.0, 1.0]);
        let quads = cards_to_quads(&card).expect("fewer triangles");
        assert_eq!(quads.indices.len(), 2 * 6, "two triangles a card");
        assert_eq!(quads.positions.len(), 8);
        assert_eq!(quads.material_index, 3);
        // Every vertex is one of the card's, with all it carried.
        for (i, p) in quads.positions.iter().enumerate() {
            let source = card.positions.iter().position(|q| q == p).expect("a source vertex");
            assert_eq!(quads.uvs[i], card.uvs[source]);
            assert_eq!(quads.normals[i], card.normals[source]);
            assert_eq!(quads.colors[i], card.colors[source]);
        }
        // Facing +z as the fan did.
        assert!(facing(&card, 0) > 0.0);
        for t in 0..4 {
            assert!(facing(&quads, t) > 0.0, "triangle {t}");
        }
    }

    #[test]
    fn the_quad_spans_most_of_the_card() {
        let mut card = empty();
        hexagon(&mut card, [0.0, 0.0, 0.0]);
        let quads = cards_to_quads(&card).unwrap();
        let area = |s: &SubmeshData| -> f32 { (0..s.indices.len() / 3).map(|t| facing(s, t).abs() * 0.5).sum() };
        // The hexagon is 2.4; its largest quad of corners 1.6.
        assert!((area(&card) - 2.4).abs() < 1e-4);
        assert!((area(&quads) - 1.6).abs() < 1e-4, "{}", area(&quads));
    }

    #[test]
    fn what_is_no_card_stays() {
        // A single quad: nothing to save.
        let mut quad = empty();
        quad.positions = vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [1.0, 1.0, 0.0], [0.0, 1.0, 0.0]];
        quad.normals = vec![[0.0, 0.0, 1.0]; 4];
        quad.uvs = vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
        quad.colors = vec![u32::MAX; 4];
        quad.indices = vec![0, 1, 2, 0, 2, 3];
        assert!(cards_to_quads(&quad).is_none());
        // No texture coordinates: nothing to keep the look by.
        let mut bare = empty();
        hexagon(&mut bare, [0.0; 3]);
        bare.uvs.clear();
        assert!(cards_to_quads(&bare).is_none());
    }
}
