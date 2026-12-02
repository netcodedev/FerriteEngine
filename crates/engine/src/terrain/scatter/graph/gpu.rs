//! A scatter graph output worked out on the GPU: the plan a compute
//! program follows (`GpuPlan`), the ground it reads (`GroundBake`) and the
//! same steps on the CPU (`GpuPlan::run_on_cpu`), which the program mirrors
//! and the tests hold against `evaluate`.
//!
//! What the graph asks of the ground (its height, chances, biomes,
//! clearances, noise, colour) is baked on a grid of `BAKE_STEP` metres
//! around the rectangle, on the CPU: a few thousand questions instead of
//! several per point. The program then lays the points, follows every path
//! from a source to the output and reads the ground between the grid's
//! samples. The points are those `evaluate` lays (the same random numbers,
//! worked out in 64 bits as there), standing on the ground as the grid has
//! it: within millimetres of `evaluate`'s, and where a mask fades out a
//! point at its very edge may come out the other way.
//!
//! Not every graph can: `KeepAwayFrom` looks at other points, so a graph
//! with one in an output's way is worked out on the CPU (`compile` says
//! why).

use std::f32::consts::TAU;

use super::{
    eval::{band, clearance, mix, smoothstep, unit, DENSITY_RAND, MIN_SPACING},
    Ground, NodeId, NodeKind, Placement, Rect, ScatterGraph, SplitBy, MAX_SOURCE_POINTS,
};
use crate::terrain::{noise::Fractal, CHUNK_SIZE_FLOAT};

/// Metres between the ground's samples.
pub const BAKE_STEP: f32 = 0.5;
/// How far the samples reach past the rectangle: a point's normal looks
/// half a metre aside.
const BAKE_MARGIN: f32 = 1.0;

/// What the ground is baked into, one value per sample.
#[derive(Clone, Debug, PartialEq)]
pub enum Channel {
    Height,
    /// `Ground::chance`, at the ground's height.
    Chance(String),
    /// A `Filter: Biome`'s keep factor: the weighted sum of
    /// `Ground::biome_weight` (each clamped to 0..1) of its biomes
    /// (`biome_shares`), clamped to 0..1, as `evaluate` works it out.
    Biome(Vec<(String, f32)>),
    /// `Ground::distance` to a feature (`FAR` for none in reach).
    Distance(String),
    /// The `Noise` node's noise, 0..1 (before its threshold).
    Noise { wavelength: f32, seed: u64 },
    /// `Ground::tint`, one colour component.
    Tint(usize),
}

/// One step of a path (see `GpuPlan`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Op {
    /// Density times a baked channel; gone at 0.
    Mask { channel: u32 },
    /// Density times the `Clearance` factor of a distance channel.
    Clearance { channel: u32, distance: f32, soft: f32 },
    /// Density times the `Noise` node's threshold of a noise channel.
    Noise { channel: u32, threshold: f32, softness: f32 },
    /// The ground's slope (degrees) within a band; gone at 0.
    Slope { min: f32, max: f32, soft: f32 },
    /// The point's height within a band; gone at 0.
    Height { min: f32, max: f32, soft: f32 },
    DensityCut { multiplier: f32 },
    /// `k`: the node's random numbers' keys (`key`).
    Rotate { yaw_min: f32, yaw_max: f32, align: f32, tilt: f32, k: [u64; 3] },
    Scale { min: f32, max: f32, height_min: f32, height_max: f32, by_density: f32, k: [u64; 2] },
    Offset { min: f32, max: f32, k: u64 },
    /// Kept on the `above` side of a split.
    Split { random: bool, threshold: f32, above: bool, k: u64 },
}

/// Where a path's points come from, for the plan's rectangle.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Source {
    /// `SurfacePoints`: grid cells `i0..i0 + ni` by `j0..j0 + nj`.
    Surface { spacing: f32, jitter: f32, seed: u64, i0: i32, j0: i32, ni: u32, nj: u32 },
    /// `RandomPoints`: `attempts` per column of `cx0..cx0 + ncx` by
    /// `cz0..cz0 + ncz`.
    Random { seed: u64, attempts: u32, cx0: i32, cz0: i32, ncx: u32, ncz: u32 },
}

impl Source {
    /// Points it tries (one thread each).
    pub fn threads(&self) -> u32 {
        match *self {
            Source::Surface { ni, nj, .. } => ni * nj,
            Source::Random { attempts, ncx, ncz, .. } => attempts * ncx * ncz,
        }
    }
}

/// A way from a source to the output.
#[derive(Clone, Debug, PartialEq)]
pub struct Path {
    pub source: Source,
    pub ops: Vec<Op>,
}

/// An output of a graph on a rectangle, as the GPU works it out.
#[derive(Clone, Debug, PartialEq)]
pub struct GpuPlan {
    pub rect: Rect,
    /// In the order `evaluate` puts their points out.
    pub paths: Vec<Path>,
    pub channels: Vec<Channel>,
    /// The output's share of points kept and its key.
    pub density: f32,
    pub density_key: u64,
    /// How much the models take on the ground's colour; with it, the
    /// channels of the three components.
    pub tint: f32,
    pub tint_channels: [u32; 3],
}

/// The key of random number `k` of node `node` (`Point::rand_for`: the
/// number is `unit(mix(seed ^ key))`).
pub fn key(node: NodeId, k: u64) -> u64 {
    mix((node.0 as u64) << 8 | k)
}

impl GpuPlan {
    /// The plan for `output` of `graph` on `rect`; why not, if it cannot.
    pub fn compile(graph: &ScatterGraph, output: NodeId, rect: Rect) -> Result<Self, String> {
        if let Some(problem) = graph.problems().first() {
            return Err(problem.to_string());
        }
        let node = graph.node(output).ok_or("no such output")?;
        let NodeKind::SpawnMesh(spawn) = &node.kind else {
            return Err("not an output".into());
        };
        let mut plan = GpuPlan {
            rect,
            paths: Vec::new(),
            channels: vec![Channel::Height],
            density: spawn.density.high(),
            density_key: key(output, DENSITY_RAND),
            tint: spawn.tint.clamp(0.0, 1.0),
            tint_channels: [0; 3],
        };
        plan.paths = plan.paths_into(graph, output, 0, 0)?;
        if plan.tint > 0.0 {
            plan.tint_channels = [0, 1, 2].map(|c| plan.channel(Channel::Tint(c)));
        }
        let threads: u64 = plan.paths.iter().map(|p| p.source.threads() as u64).sum();
        if threads > MAX_SOURCE_POINTS as u64 {
            return Err(format!("{threads} points on one piece of ground; too many"));
        }
        Ok(plan)
    }

    /// Whether the GPU saves work: the source tries at least as many
    /// points as the ground has samples (a sparse output, a few trees on
    /// a chunk, asks the ground less often point by point than baked).
    pub fn worth_it(&self) -> bool {
        let threads: u64 = self.paths.iter().map(|p| p.source.threads() as u64).sum();
        let size = GroundBake::size_for(self.rect);
        threads >= size[0] as u64 * size[1] as u64
    }

    fn channel(&mut self, channel: Channel) -> u32 {
        match self.channels.iter().position(|c| *c == channel) {
            Some(index) => index as u32,
            None => {
                self.channels.push(channel);
                (self.channels.len() - 1) as u32
            }
        }
    }

    /// Every path into input `pin` of `node`, in wire order.
    fn paths_into(&mut self, graph: &ScatterGraph, node: NodeId, pin: u8, depth: usize) -> Result<Vec<Path>, String> {
        if depth > 256 {
            return Err("the graph is too deep".into());
        }
        let wires: Vec<_> = graph.wires_into(node, pin).copied().collect();
        let mut paths = Vec::new();
        for wire in wires {
            let from = graph.node(wire.from.node).ok_or("a wire from a missing node")?;
            paths.extend(self.paths_out_of(graph, from.id, &from.kind, wire.from.pin, depth + 1)?);
        }
        Ok(paths)
    }

    fn paths_out_of(&mut self, graph: &ScatterGraph, id: NodeId, kind: &NodeKind, pin: u8, depth: usize) -> Result<Vec<Path>, String> {
        let rect = self.rect;
        let op = match kind {
            NodeKind::SurfacePoints { spacing, jitter, seed, .. } => {
                let s = spacing.high().max(MIN_SPACING) as f64;
                let (i0, i1) = ((rect.x0 as f64 / s).floor() as i64, (rect.x1 as f64 / s).floor() as i64);
                let (j0, j1) = ((rect.z0 as f64 / s).floor() as i64, (rect.z1 as f64 / s).floor() as i64);
                let (ni, nj) = ((i1 - i0 + 1).max(0), (j1 - j0 + 1).max(0));
                if ni * nj > MAX_SOURCE_POINTS as i64 {
                    return Err(format!("{} surface points on one piece of ground; the spacing is too fine", ni * nj));
                }
                let source = Source::Surface {
                    spacing: s as f32,
                    jitter: jitter.clamp(0.0, 1.0),
                    seed: *seed,
                    i0: i0 as i32,
                    j0: j0 as i32,
                    ni: ni as u32,
                    nj: nj as u32,
                };
                return Ok(vec![Path { source, ops: Vec::new() }]);
            }
            NodeKind::RandomPoints { per_hectare, seed, .. } => {
                let attempts = (per_hectare.high().max(0.0) * CHUNK_SIZE_FLOAT * CHUNK_SIZE_FLOAT / (100.0 * 100.0)).round() as u32;
                let column = |v: f32| (v / CHUNK_SIZE_FLOAT).floor() as i32;
                let (cx0, cx1, cz0, cz1) = (column(rect.x0), column(rect.x1), column(rect.z0), column(rect.z1));
                let source = Source::Random {
                    seed: *seed,
                    attempts,
                    cx0,
                    cz0,
                    ncx: (cx1 - cx0 + 1).max(0) as u32,
                    ncz: (cz1 - cz0 + 1).max(0) as u32,
                };
                return Ok(vec![Path { source, ops: Vec::new() }]);
            }
            NodeKind::Merge => return self.paths_into(graph, id, 0, depth),
            NodeKind::KeepAwayFrom { .. } => return Err("KeepAwayFrom looks at other points (CPU only)".into()),
            NodeKind::SpawnMesh(_) => return Ok(Vec::new()),
            NodeKind::Clearance { feature, distance, soft } => Op::Clearance {
                channel: self.channel(Channel::Distance(feature.clone())),
                distance: *distance,
                soft: *soft,
            },
            NodeKind::Biome { biome, biomes } => {
                let shares = super::biome_shares(biome, biomes).into_iter().map(|(b, w)| (b.to_string(), w)).collect();
                Op::Mask { channel: self.channel(Channel::Biome(shares)) }
            }
            NodeKind::WorldChance { tag } => Op::Mask { channel: self.channel(Channel::Chance(tag.clone())) },
            NodeKind::Noise { wavelength, threshold, softness, seed, .. } => Op::Noise {
                channel: self.channel(Channel::Noise { wavelength: *wavelength, seed: *seed }),
                threshold: *threshold,
                softness: *softness,
            },
            NodeKind::Slope { min, max, soft } => Op::Slope { min: *min, max: *max, soft: *soft },
            NodeKind::Height { min, max, soft } => Op::Height { min: *min, max: *max, soft: *soft },
            NodeKind::DensityCut { multiplier } => Op::DensityCut { multiplier: multiplier.max(0.0) },
            NodeKind::Rotate { yaw_min, yaw_max, align, tilt } => Op::Rotate {
                yaw_min: *yaw_min,
                yaw_max: *yaw_max,
                align: *align,
                tilt: *tilt,
                k: [key(id, 0), key(id, 1), key(id, 2)],
            },
            NodeKind::Scale { min, max, height_min, height_max, by_density } => Op::Scale {
                min: *min,
                max: *max,
                height_min: *height_min,
                height_max: *height_max,
                by_density: *by_density,
                k: [key(id, 0), key(id, 1)],
            },
            NodeKind::Offset { min, max } => Op::Offset { min: *min, max: *max, k: key(id, 0) },
            NodeKind::Split { by, threshold } => Op::Split {
                random: matches!(by, SplitBy::Random),
                threshold: *threshold,
                above: pin == 0,
                k: key(id, 0),
            },
        };
        let mut paths = self.paths_into(graph, id, 0, depth)?;
        for path in &mut paths {
            path.ops.push(op);
        }
        Ok(paths)
    }

    /// The samples the plan reads, worked out of `ground`.
    pub fn bake<G: Ground + ?Sized>(&self, ground: &G) -> GroundBake {
        GroundBake::new(ground, self.rect, &self.channels)
    }

    /// The placements as the GPU works them out (in `evaluate`'s order),
    /// worked out here instead: what the compute program mirrors.
    pub fn run_on_cpu(&self, bake: &GroundBake) -> Vec<Placement> {
        let mut out = Vec::new();
        for path in &self.paths {
            for thread in 0..path.source.threads() {
                if let Some(p) = self.point(path, thread, bake) {
                    out.push(p);
                }
            }
        }
        out
    }

    /// What thread `thread` of `path` makes, if it is kept.
    fn point(&self, path: &Path, thread: u32, bake: &GroundBake) -> Option<Placement> {
        let rect = self.rect;
        let (x, z, rand, yaw, seed) = match path.source {
            Source::Surface { spacing, jitter, seed, i0, j0, ni, .. } => {
                let (i, j) = (i0 + (thread % ni) as i32, j0 + (thread / ni) as i32);
                let h = mix(seed ^ mix(i as i64 as u64) ^ mix((j as i64 as u64).wrapping_add(0x9E3779B97F4A7C15)));
                let r = |k: u64| unit(mix(h.wrapping_add(k)));
                let x = (i as f32 + 0.5 + jitter * (r(1) - 0.5)) * spacing;
                let z = (j as f32 + 0.5 + jitter * (r(2) - 0.5)) * spacing;
                (x, z, r(3), r(4) * TAU, mix(h.wrapping_add(5)))
            }
            Source::Random { seed, attempts, cx0, cz0, ncx, .. } => {
                let column = thread / attempts.max(1);
                let attempt = thread % attempts.max(1);
                let (cx, cz) = (cx0 + (column % ncx) as i32, cz0 + (column / ncx) as i32);
                let (x0, z0) = (cx as f32 * CHUNK_SIZE_FLOAT, cz as f32 * CHUNK_SIZE_FLOAT);
                let mut rng = random_start(cx, cz, seed);
                rng = lcg_jump(rng, 4 * attempt as u64);
                let mut next = || {
                    rng = rng.wrapping_mul(LCG_A).wrapping_add(LCG_C);
                    (rng >> 32) as u32
                };
                let unit32 = |r: u32| (r >> 8) as f32 / (1u32 << 24) as f32;
                let x = x0 + unit32(next()) * CHUNK_SIZE_FLOAT;
                let z = z0 + unit32(next()) * CHUNK_SIZE_FLOAT;
                let (grow, yaw) = (unit32(next()), unit32(next()) * TAU);
                let own = mix(seed ^ mix((x.to_bits() as u64) << 32 | z.to_bits() as u64));
                (x, z, grow, yaw, own)
            }
        };
        if !rect.contains(x, z) {
            return None;
        }
        let rand_for = |k: u64| unit(mix(seed ^ k));
        let mut position = [x, bake.sample(0, x, z), z];
        let mut density = 1.0f32;
        let mut yaw = yaw;
        let mut up = [0.0f32, 1.0, 0.0];
        let mut scale = [1.0f32; 3];
        for op in &path.ops {
            match *op {
                Op::Mask { channel } => {
                    density *= bake.sample(channel, x, z).clamp(0.0, 1.0);
                    if density <= 0.0 {
                        return None;
                    }
                }
                Op::Clearance { channel, distance, soft } => {
                    let away = bake.sample(channel, x, z);
                    density *= clearance(if away >= FAR { f32::INFINITY } else { away }, distance, soft);
                    if density <= 0.0 {
                        return None;
                    }
                }
                Op::Noise { channel, threshold, softness } => {
                    density *= noise_mask(bake.sample(channel, x, z), threshold, softness);
                    if density <= 0.0 {
                        return None;
                    }
                }
                Op::Slope { min, max, soft } => {
                    let n = bake.normal(x, z);
                    density *= band(n[1].clamp(-1.0, 1.0).acos().to_degrees(), min, max, soft);
                    if density <= 0.0 {
                        return None;
                    }
                }
                Op::Height { min, max, soft } => {
                    density *= band(position[1], min, max, soft);
                    if density <= 0.0 {
                        return None;
                    }
                }
                Op::DensityCut { multiplier } => {
                    if rand >= density * multiplier {
                        return None;
                    }
                }
                Op::Rotate { yaw_min, yaw_max, align, tilt, k } => {
                    yaw = lerp(yaw_min, yaw_max, rand_for(k[0])).to_radians();
                    let mut u = [0.0f32, 1.0, 0.0];
                    if align != 0.0 {
                        let n = bake.normal(x, z);
                        let a = align.clamp(0.0, 1.0);
                        u = normalize([n[0] * a, 1.0 + (n[1] - 1.0) * a, n[2] * a]);
                    }
                    if tilt != 0.0 {
                        let angle = (tilt * rand_for(k[1])).to_radians();
                        let turn = rand_for(k[2]) * TAU;
                        let side = [turn.cos(), 0.0, turn.sin()];
                        u = normalize([
                            u[0] * angle.cos() + side[0] * angle.sin(),
                            u[1] * angle.cos(),
                            u[2] * angle.cos() + side[2] * angle.sin(),
                        ]);
                    }
                    up = u;
                }
                Op::Scale { min, max, height_min, height_max, by_density, k } => {
                    let s = lerp(min, max, rand_for(k[0]));
                    let h = lerp(height_min, height_max, rand_for(k[1]));
                    let fade = 1.0 - by_density.clamp(0.0, 1.0) * (1.0 - density.clamp(0.0, 1.0));
                    scale = [scale[0] * s * fade, scale[1] * s * h * fade, scale[2] * s * fade];
                }
                Op::Offset { min, max, k } => position[1] += lerp(min, max, rand_for(k)),
                Op::Split { random, threshold, above, k } => {
                    let value = if random { rand_for(k) } else { density };
                    if (value >= threshold) != above {
                        return None;
                    }
                }
            }
        }
        if self.density < 1.0 && rand_for(self.density_key) >= self.density {
            return None;
        }
        let tint = if self.tint > 0.0 {
            self.tint_channels.map(|c| 1.0 + (bake.sample(c, x, z) - 1.0) * self.tint)
        } else {
            [1.0; 3]
        };
        Some(Placement { position, yaw, up, scale, tint })
    }
}

/// `scatter_spots`'s generator, for column `(cx, cz)`.
pub const LCG_A: u64 = 6364136223846793005;
pub const LCG_C: u64 = 1442695040888963407;

pub fn random_start(cx: i32, cz: i32, seed: u64) -> u64 {
    let (cx, cz) = (cx as u32 as u64, cz as u32 as u64);
    ((cx << 32 | cz) ^ seed).wrapping_mul(0x9E3779B97F4A7C15)
}

/// The generator `steps` steps on.
pub fn lcg_jump(state: u64, steps: u64) -> u64 {
    // The step as `x -> a x + c`, squared bit by bit.
    let (mut a, mut c) = (LCG_A, LCG_C);
    let (mut total_a, mut total_c) = (1u64, 0u64);
    let mut n = steps;
    while n > 0 {
        if n & 1 == 1 {
            total_a = total_a.wrapping_mul(a);
            total_c = total_c.wrapping_mul(a).wrapping_add(c);
        }
        c = c.wrapping_mul(a).wrapping_add(c);
        a = a.wrapping_mul(a);
        n >>= 1;
    }
    total_a.wrapping_mul(state).wrapping_add(total_c)
}

/// A distance as far as none: nothing in reach.
pub const FAR: f32 = 1.0e30;

/// The `Noise` node's factor for noise `n` (0..1).
fn noise_mask(n: f32, threshold: f32, softness: f32) -> f32 {
    let half = softness.max(0.0) / 2.0;
    if half > 0.0 {
        smoothstep(threshold - half, threshold + half, n)
    } else {
        (n >= threshold) as u8 as f32
    }
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn normalize(v: [f32; 3]) -> [f32; 3] {
    let l = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if l > 0.0 {
        v.map(|c| c / l)
    } else {
        [0.0, 1.0, 0.0]
    }
}

/// The ground around a rectangle, sampled every `BAKE_STEP` metres: one
/// grid per channel.
#[derive(Clone, Debug, PartialEq)]
pub struct GroundBake {
    pub origin: [f32; 2],
    pub step: f32,
    /// Samples along x and z.
    pub size: [u32; 2],
    /// Channel by channel, rows along x, first row first.
    pub values: Vec<f32>,
}

impl GroundBake {
    pub fn new<G: Ground + ?Sized>(ground: &G, rect: Rect, channels: &[Channel]) -> Self {
        let step = BAKE_STEP;
        let origin = [rect.x0 - BAKE_MARGIN, rect.z0 - BAKE_MARGIN];
        let size = Self::size_for(rect);
        let per = (size[0] * size[1]) as usize;
        let mut values = vec![0.0f32; per * channels.len()];
        let at = |i: u32, j: u32| ((origin[0] + i as f32 * step) as f64, (origin[1] + j as f32 * step) as f64);
        let mut heights = vec![0.0f32; per];
        for j in 0..size[1] {
            for i in 0..size[0] {
                let (x, z) = at(i, j);
                heights[(j * size[0] + i) as usize] = ground.height(x, z);
            }
        }
        for (c, channel) in channels.iter().enumerate() {
            let noise = match channel {
                Channel::Noise { wavelength, seed, .. } => Some(Fractal::new(*seed, "scatter noise", 3, wavelength.max(0.5) as f64)),
                _ => None,
            };
            let mut tints: Option<Vec<[f32; 3]>> = None;
            for j in 0..size[1] {
                for i in 0..size[0] {
                    let index = (j * size[0] + i) as usize;
                    let (x, z) = at(i, j);
                    values[c * per + index] = match channel {
                        Channel::Height => heights[index],
                        Channel::Chance(tag) => ground.chance(tag, x, heights[index], z).clamp(0.0, 1.0),
                        Channel::Biome(shares) => shares
                            .iter()
                            .map(|(biome, weight)| weight.max(0.0) * ground.biome_weight(biome, x, z).clamp(0.0, 1.0))
                            .sum::<f32>()
                            .clamp(0.0, 1.0),
                        Channel::Distance(feature) => ground.distance(feature, x, z).min(FAR),
                        Channel::Noise { .. } => (noise.as_ref().expect("made above").at(x, z) as f32 * 0.5 + 0.5).clamp(0.0, 1.0),
                        Channel::Tint(component) => {
                            let tints = tints.get_or_insert_with(|| vec![[f32::NAN; 3]; per]);
                            if tints[index][0].is_nan() {
                                tints[index] = ground.tint(x, z);
                            }
                            tints[index][*component]
                        }
                    };
                }
            }
        }
        GroundBake { origin, step, size, values }
    }

    /// Samples along x and z for `rect`.
    pub fn size_for(rect: Rect) -> [u32; 2] {
        let count = |w: f32| ((w + 2.0 * BAKE_MARGIN) / BAKE_STEP).ceil() as u32 + 1;
        [count(rect.x1 - rect.x0), count(rect.z1 - rect.z0)]
    }

    /// Channel `channel` at `(x, z)`, between the samples around it.
    pub fn sample(&self, channel: u32, x: f32, z: f32) -> f32 {
        let [nx, nz] = self.size;
        let fx = ((x - self.origin[0]) / self.step).clamp(0.0, (nx - 1) as f32);
        let fz = ((z - self.origin[1]) / self.step).clamp(0.0, (nz - 1) as f32);
        let (i, j) = ((fx as u32).min(nx - 2), (fz as u32).min(nz - 2));
        let (tx, tz) = (fx - i as f32, fz - j as f32);
        let base = (channel * nx * nz) as usize;
        let v = |i: u32, j: u32| self.values[base + (j * nx + i) as usize];
        let a = v(i, j) + (v(i + 1, j) - v(i, j)) * tx;
        let b = v(i, j + 1) + (v(i + 1, j + 1) - v(i, j + 1)) * tx;
        a + (b - a) * tz
    }

    /// The ground's normal at `(x, z)`, from its height half a metre
    /// around (as `evaluate` has it).
    pub fn normal(&self, x: f32, z: f32) -> [f32; 3] {
        const E: f32 = 0.5;
        let dx = self.sample(0, x + E, z) - self.sample(0, x - E, z);
        let dz = self.sample(0, x, z + E) - self.sample(0, x, z - E);
        normalize([-dx, 2.0 * E, -dz])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terrain::{
        hills::{Hills, HillsSettings},
        scatter::graph::evaluate,
        source::TerrainGenerator,
    };

    #[test]
    fn the_generator_jumps_as_it_steps() {
        let mut state = random_start(3, -7, 0xfe11);
        let start = state;
        for steps in 0..40u64 {
            assert_eq!(lcg_jump(start, steps), state, "{steps}");
            state = state.wrapping_mul(LCG_A).wrapping_add(LCG_C);
        }
    }

    fn grass_graph() -> (ScatterGraph, NodeId) {
        let mut graph = ScatterGraph::default();
        let points = graph.add(NodeKind::SurfacePoints { spacing: crate::core::graphics::Param::Fixed(0.4), jitter: 0.9, seed: 11, world_seed: false });
        let slope = graph.add(NodeKind::Slope { min: 0.0, max: 30.0, soft: 8.0 });
        let height = graph.add(NodeKind::Height { min: -50.0, max: 400.0, soft: 10.0 });
        let noise = graph.add(NodeKind::Noise { wavelength: 12.0, threshold: 0.4, softness: 0.3, seed: 5, world_seed: false });
        let cut = graph.add(NodeKind::DensityCut { multiplier: 1.0 });
        let rotate = graph.add(NodeKind::Rotate { yaw_min: 0.0, yaw_max: 360.0, align: 0.6, tilt: 10.0 });
        let scale = graph.add(NodeKind::Scale { min: 0.7, max: 1.3, height_min: 0.8, height_max: 1.2, by_density: 0.5 });
        let offset = graph.add(NodeKind::Offset { min: -0.05, max: 0.0 });
        let split = graph.add(NodeKind::Split { by: SplitBy::Random, threshold: 0.3 });
        let random = graph.add(NodeKind::RandomPoints { per_hectare: crate::core::graphics::Param::Fixed(4000.0), seed: 9, world_seed: false });
        let merge = graph.add(NodeKind::Merge);
        let mut spawn = super::super::SpawnMesh {
            variants: Vec::new(),
            asset: None,
            model: "grass".into(),
            range: super::super::SpawnRange::Detail { distance: crate::core::graphics::Param::Fixed(60.0) },
            collision: false,
            interactive: None,
            shadows: crate::core::graphics::Param::Fixed(true),
            wind: crate::core::graphics::Param::Fixed(0.5),
            tint: 0.0,
            normals_up: 0.0,
            fade: crate::core::graphics::Param::Fixed(0.2),
            fade_mode: super::super::FadeMode::Shrink,
            density: crate::core::graphics::Param::Fixed(0.8),
        };
        spawn.tint = 0.0;
        let out = graph.add(NodeKind::SpawnMesh(spawn));
        for (from, pin, to) in [
            (points, 0, slope),
            (slope, 0, height),
            (height, 0, noise),
            (noise, 0, cut),
            (cut, 0, rotate),
            (rotate, 0, scale),
            (scale, 0, offset),
            (offset, 0, split),
            (split, 1, merge),
            (random, 0, merge),
            (merge, 0, out),
        ] {
            graph.connect(from, pin, to, 0);
        }
        (graph, out)
    }

    #[test]
    fn the_gpu_plan_plants_what_the_graph_plants() {
        let source = Hills::create(5, HillsSettings::default());
        let (graph, output) = grass_graph();
        for rect in [Rect::new(32.0, -64.0, 64.0, -32.0), Rect::new(-160.0, 224.0, -128.0, 256.0)] {
            let cpu = evaluate(&graph, &*source, rect).unwrap();
            let cpu = cpu.placements(output);
            let plan = GpuPlan::compile(&graph, output, rect).unwrap();
            assert_eq!(plan.paths.len(), 2);
            let gpu = plan.run_on_cpu(&plan.bake(&*source));
            assert!(cpu.len() > 500, "{}", cpu.len());
            // Where masks fade, a point at the edge may go the other way.
            let differ = cpu.len().abs_diff(gpu.len());
            assert!(differ * 50 < cpu.len(), "{} {}", cpu.len(), gpu.len());
            // The same points, by and large, standing where they stood.
            let mut matched = 0;
            let cell = |v: f32| (v * 100.0).round() as i64;
            let mut by_spot: std::collections::HashMap<(i64, i64), Vec<&Placement>> = std::collections::HashMap::new();
            for q in &gpu {
                by_spot.entry((cell(q.position[0]), cell(q.position[2]))).or_default().push(q);
            }
            for p in cpu {
                let (cx, cz) = (cell(p.position[0]), cell(p.position[2]));
                let near = (-1..=1).flat_map(|dx| (-1..=1).map(move |dz| (cx + dx, cz + dz)));
                let Some(q) = near.filter_map(|key| by_spot.get(&key)).flatten().copied().find(|q| {
                    (q.position[0] - p.position[0]).abs() < 1e-3 && (q.position[2] - p.position[2]).abs() < 1e-3
                }) else {
                    continue;
                };
                matched += 1;
                assert!((q.position[1] - p.position[1]).abs() < 0.03, "{p:?} {q:?}");
                assert!((q.yaw - p.yaw).abs() < 1e-3, "{p:?} {q:?}");
                for c in 0..3 {
                    assert!((q.up[c] - p.up[c]).abs() < 0.02, "{p:?} {q:?}");
                    // `by_density` follows the masks, read between samples.
                    assert!((q.scale[c] - p.scale[c]).abs() < 0.1 * p.scale[c], "{p:?} {q:?}");
                }
            }
            assert!(matched * 100 > cpu.len() * 97, "{matched} of {}", cpu.len());
        }
    }

    #[test]
    fn keeping_away_stays_on_the_cpu() {
        let mut graph = ScatterGraph::default();
        let a = graph.add(NodeKind::SurfacePoints { spacing: crate::core::graphics::Param::Fixed(1.0), jitter: 0.5, seed: 1, world_seed: false });
        let away = graph.add(NodeKind::KeepAwayFrom { radius: 2.0 });
        let out = graph.add(NodeKind::SpawnMesh(grass_graph().0.outputs().next().unwrap().1.clone()));
        graph.connect(a, 0, away, 0);
        graph.connect(away, 0, out, 0);
        assert!(GpuPlan::compile(&graph, out, Rect::new(0.0, 0.0, 32.0, 32.0)).is_err());
    }
}
