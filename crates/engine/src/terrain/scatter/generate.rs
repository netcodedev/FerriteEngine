//! Scatter graph outputs worked out by a compute program (see
//! `graph::gpu`, whose `GpuPlan::run_on_cpu` this mirrors step by step).
//!
//! `start` uploads a plan and the ground it reads, runs one dispatch per
//! path (one thread per point a source tries) and asks for the results
//! back; `Generation::poll` hands out the placements once the GPU has
//! them, a frame or so later, in the order `evaluate` puts them out.
//!
//! The random numbers are `evaluate`'s, worked out in 64 bits here as
//! there (as two 32 bit halves: GLSL has no 64 bit integers everywhere).

use std::cell::RefCell;

use crate::core::gfx;

use super::graph::{
    gpu::{GpuPlan, GroundBake, Op, Source},
    Placement,
};

const BAKE_SLOT: u32 = 8;
const PLAN_SLOT: u32 = 9;
const OPS_SLOT: u32 = 10;
const OUT_SLOT: u32 = 11;

const GROUP: u32 = 64;
/// Floats of a placement put out (four vec4).
const OUT_FLOATS: usize = 16;

const SHADER: &str = r#"#version 460 core
layout(local_size_x = 64) in;

struct Path {
    uvec4 code;  // source kind (0 surface, 1 random), first op, ops, threads
    ivec4 grid;  // surface: i0, j0, ni, nj; random: cx0, cz0, ncx, attempts
    vec4 f;      // surface: spacing, jitter
    uvec4 seed;  // lo, hi
};
struct Op {
    uvec4 code;  // kind, channel, flag
    vec4 f;
    vec4 g;
    uvec4 k01;   // key 0 lo, hi, key 1 lo, hi
    uvec4 k2;    // key 2 lo, hi
};
layout(std430, binding = 8) readonly buffer Bake {
    vec4 bakeInfo;  // origin x, z, step
    uvec4 bakeSize; // samples along x, z
    float values[];
};
layout(std430, binding = 9) readonly buffer Plan {
    vec4 rect;          // x0, z0, x1, z1
    vec4 output_;       // density, tint
    uvec4 densityKey;   // lo, hi
    uvec4 tintChannels;
    Path paths[];
};
layout(std430, binding = 10) readonly buffer Ops { Op ops[]; };
layout(std430, binding = 11) buffer Out {
    uvec4 kept;
    vec4 items[];
};
uniform int pathIndex;

const float TAU = 6.2831853;
const float FAR = 1.0e30;
const float CHUNK = 128.0;

// 64 bit numbers as (lo, hi).
uvec2 add64(uvec2 a, uvec2 b) {
    uint lo = a.x + b.x;
    return uvec2(lo, a.y + b.y + (lo < a.x ? 1u : 0u));
}
uvec2 mul64(uvec2 a, uvec2 b) {
    uint hi;
    uint lo;
    umulExtended(a.x, b.x, hi, lo);
    return uvec2(lo, hi + a.x * b.y + a.y * b.x);
}
uvec2 shr64(uvec2 a, uint n) {
    return n >= 32u ? uvec2(a.y >> (n - 32u), 0u) : uvec2((a.x >> n) | (a.y << (32u - n)), a.y >> n);
}
uvec2 mix64(uvec2 z) {
    z = add64(z, uvec2(0x7F4A7C15u, 0x9E3779B9u));
    z = mul64(z ^ shr64(z, 30u), uvec2(0x1CE4E5B9u, 0xBF58476Du));
    z = mul64(z ^ shr64(z, 27u), uvec2(0x133111EBu, 0x94D049BBu));
    return z ^ shr64(z, 31u);
}
float unit64(uvec2 h) {
    return float(h.y >> 8u) / 16777216.0;
}
uvec2 of_int(int i) {
    return uvec2(uint(i), i < 0 ? 0xFFFFFFFFu : 0u);
}

// The generator of `scatter_spots`.
const uvec2 LCG_A = uvec2(0x4C957F2Du, 0x5851F42Du);
const uvec2 LCG_C = uvec2(0xF767814Fu, 0x14057B7Eu);
uvec2 lcg_jump(uvec2 state, uint steps) {
    uvec2 a = LCG_A;
    uvec2 c = LCG_C;
    uvec2 ta = uvec2(1u, 0u);
    uvec2 tc = uvec2(0u, 0u);
    uint n = steps;
    while (n > 0u) {
        if ((n & 1u) == 1u) {
            ta = mul64(ta, a);
            tc = add64(mul64(tc, a), c);
        }
        c = add64(mul64(c, a), c);
        a = mul64(a, a);
        n >>= 1u;
    }
    return add64(mul64(ta, state), tc);
}

float sample_(uint channel, float x, float z) {
    uint nx = bakeSize.x;
    uint nz = bakeSize.y;
    float fx = clamp((x - bakeInfo.x) / bakeInfo.z, 0.0, float(nx - 1u));
    float fz = clamp((z - bakeInfo.y) / bakeInfo.z, 0.0, float(nz - 1u));
    uint i = min(uint(fx), nx - 2u);
    uint j = min(uint(fz), nz - 2u);
    float tx = fx - float(i);
    float tz = fz - float(j);
    uint base = channel * nx * nz;
    float v00 = values[base + j * nx + i];
    float v10 = values[base + j * nx + i + 1u];
    float v01 = values[base + (j + 1u) * nx + i];
    float v11 = values[base + (j + 1u) * nx + i + 1u];
    float a = v00 + (v10 - v00) * tx;
    float b = v01 + (v11 - v01) * tx;
    return a + (b - a) * tz;
}
vec3 safe_normalize(vec3 v) {
    float l = length(v);
    return l > 0.0 ? v / l : vec3(0.0, 1.0, 0.0);
}
vec3 normal_at(float x, float z) {
    float dx = sample_(0u, x + 0.5, z) - sample_(0u, x - 0.5, z);
    float dz = sample_(0u, x, z + 0.5) - sample_(0u, x, z - 0.5);
    return safe_normalize(vec3(-dx, 1.0, -dz));
}
float smoothstep_(float e0, float e1, float x) {
    if (e1 <= e0) {
        return x >= e1 ? 1.0 : 0.0;
    }
    float t = clamp((x - e0) / (e1 - e0), 0.0, 1.0);
    return t * t * (3.0 - 2.0 * t);
}
float band(float v, float lo, float hi, float soft) {
    if (soft <= 0.0) {
        return (v >= lo && v <= hi) ? 1.0 : 0.0;
    }
    return smoothstep_(lo - soft, lo, v) * (1.0 - smoothstep_(hi, hi + soft, v));
}
float clearance(float away, float dist, float soft) {
    if (away >= FAR) {
        return 1.0;
    }
    if (soft <= 0.0) {
        return away >= dist ? 1.0 : 0.0;
    }
    return smoothstep_(dist, dist + soft, away);
}
float noise_mask(float n, float threshold, float softness) {
    float half_ = max(softness, 0.0) / 2.0;
    if (half_ > 0.0) {
        return smoothstep_(threshold - half_, threshold + half_, n);
    }
    return n >= threshold ? 1.0 : 0.0;
}

void main() {
    uint thread = gl_GlobalInvocationID.x;
    Path path = paths[pathIndex];
    if (thread >= path.code.w) {
        return;
    }
    precise float x;
    precise float z;
    float rand;
    float yaw;
    uvec2 seed;
    uvec2 pathSeed = path.seed.xy;
    if (path.code.x == 0u) {
        uint ni = uint(path.grid.z);
        int i = path.grid.x + int(thread % ni);
        int j = path.grid.y + int(thread / ni);
        uvec2 h = mix64(pathSeed ^ mix64(of_int(i)) ^ mix64(add64(of_int(j), uvec2(0x7F4A7C15u, 0x9E3779B9u))));
        float r1 = unit64(mix64(add64(h, uvec2(1u, 0u))));
        float r2 = unit64(mix64(add64(h, uvec2(2u, 0u))));
        float spacing = path.f.x;
        float jitter = path.f.y;
        x = (float(i) + 0.5 + jitter * (r1 - 0.5)) * spacing;
        z = (float(j) + 0.5 + jitter * (r2 - 0.5)) * spacing;
        rand = unit64(mix64(add64(h, uvec2(3u, 0u))));
        yaw = unit64(mix64(add64(h, uvec2(4u, 0u)))) * TAU;
        seed = mix64(add64(h, uvec2(5u, 0u)));
    } else {
        uint attempts = max(uint(path.grid.w), 1u);
        uint column = thread / attempts;
        uint attempt = thread % attempts;
        uint ncx = uint(path.grid.z);
        int cx = path.grid.x + int(column % ncx);
        int cz = path.grid.y + int(column / ncx);
        uvec2 start = mul64(uvec2(uint(cz), uint(cx)) ^ pathSeed, uvec2(0x7F4A7C15u, 0x9E3779B9u));
        uvec2 state = lcg_jump(start, 4u * attempt);
        float u[4];
        for (int k = 0; k < 4; k++) {
            state = add64(mul64(state, LCG_A), LCG_C);
            u[k] = float(state.y >> 8u) / 16777216.0;
        }
        x = float(cx) * CHUNK + u[0] * CHUNK;
        z = float(cz) * CHUNK + u[1] * CHUNK;
        rand = u[2];
        yaw = u[3] * TAU;
        seed = mix64(pathSeed ^ mix64(uvec2(floatBitsToUint(z), floatBitsToUint(x))));
    }
    if (!(x >= rect.x && x < rect.z && z >= rect.y && z < rect.w)) {
        return;
    }
    vec3 position = vec3(x, sample_(0u, x, z), z);
    float density = 1.0;
    vec3 up = vec3(0.0, 1.0, 0.0);
    vec3 scale = vec3(1.0);
    uint first = path.code.y;
    for (uint n = 0u; n < path.code.z; n++) {
        Op op = ops[first + n];
        uint kind = op.code.x;
        if (kind == 0u) {
            density *= clamp(sample_(op.code.y, x, z), 0.0, 1.0);
        } else if (kind == 1u) {
            density *= clearance(sample_(op.code.y, x, z), op.f.x, op.f.y);
        } else if (kind == 2u) {
            density *= noise_mask(sample_(op.code.y, x, z), op.f.x, op.f.y);
        } else if (kind == 3u) {
            vec3 nrm = normal_at(x, z);
            density *= band(degrees(acos(clamp(nrm.y, -1.0, 1.0))), op.f.x, op.f.y, op.f.z);
        } else if (kind == 4u) {
            density *= band(position.y, op.f.x, op.f.y, op.f.z);
        } else if (kind == 5u) {
            if (rand >= density * op.f.x) {
                return;
            }
            continue;
        } else if (kind == 6u) {
            float t0 = unit64(mix64(seed ^ op.k01.xy));
            yaw = radians(op.f.x + (op.f.y - op.f.x) * t0);
            vec3 u = vec3(0.0, 1.0, 0.0);
            float align = op.f.z;
            if (align != 0.0) {
                vec3 nrm = normal_at(x, z);
                float a = clamp(align, 0.0, 1.0);
                u = safe_normalize(vec3(nrm.x * a, 1.0 + (nrm.y - 1.0) * a, nrm.z * a));
            }
            float tilt = op.f.w;
            if (tilt != 0.0) {
                float angle = radians(tilt * unit64(mix64(seed ^ op.k01.zw)));
                float turn = unit64(mix64(seed ^ op.k2.xy)) * TAU;
                vec3 side = vec3(cos(turn), 0.0, sin(turn));
                u = safe_normalize(u * cos(angle) + side * sin(angle));
            }
            up = u;
            continue;
        } else if (kind == 7u) {
            float s = op.f.x + (op.f.y - op.f.x) * unit64(mix64(seed ^ op.k01.xy));
            float h = op.f.z + (op.f.w - op.f.z) * unit64(mix64(seed ^ op.k01.zw));
            float fade = 1.0 - clamp(op.g.x, 0.0, 1.0) * (1.0 - clamp(density, 0.0, 1.0));
            scale = vec3(scale.x * s * fade, scale.y * s * h * fade, scale.z * s * fade);
            continue;
        } else if (kind == 8u) {
            position.y += op.f.x + (op.f.y - op.f.x) * unit64(mix64(seed ^ op.k01.xy));
            continue;
        } else if (kind == 9u) {
            float value = op.code.y == 1u ? unit64(mix64(seed ^ op.k01.xy)) : density;
            bool above = op.code.z == 1u;
            if ((value >= op.f.x) != above) {
                return;
            }
            continue;
        }
        // The masks: gone at nothing.
        if (density <= 0.0) {
            return;
        }
    }
    float keep = output_.x;
    if (keep < 1.0 && unit64(mix64(seed ^ densityKey.xy)) >= keep) {
        return;
    }
    vec3 tint = vec3(1.0);
    float amount = output_.y;
    if (amount > 0.0) {
        vec3 ground = vec3(sample_(tintChannels.x, x, z), sample_(tintChannels.y, x, z), sample_(tintChannels.z, x, z));
        tint = 1.0 + (ground - 1.0) * amount;
    }
    uint slot = atomicAdd(kept.x, 1u);
    uint order = (uint(pathIndex) << 24) | thread;
    items[slot * 4u] = vec4(position, yaw);
    items[slot * 4u + 1u] = vec4(up, uintBitsToFloat(order));
    items[slot * 4u + 2u] = vec4(scale, 0.0);
    items[slot * 4u + 3u] = vec4(tint, 0.0);
}
"#;

thread_local! {
    /// The program; `None` inside once it turned out it cannot run here.
    static PROGRAM: RefCell<Option<Option<gfx::ComputeProgram>>> = const { RefCell::new(None) };
}

/// Whether graphs can be worked out on the GPU here.
pub fn available() -> bool {
    if crate::core::headless::is_headless() || !gfx::supports_compute() {
        return false;
    }
    PROGRAM.with(|program| {
        program
            .borrow_mut()
            .get_or_insert_with(|| gfx::ComputeProgram::new(SHADER, "scatter generate"))
            .is_some()
    })
}

/// A plan on its way through the GPU (see `start`).
pub struct Generation {
    out: gfx::Buffer,
    _buffers: [gfx::Buffer; 3],
    read: u64,
}

/// Start working `plan` out on `bake`; `None` where the GPU cannot.
pub fn start(plan: &GpuPlan, bake: &GroundBake) -> Option<Generation> {
    if !available() {
        return None;
    }
    // The plan: its header, then its paths.
    let mut ops: Vec<u32> = Vec::new();
    let mut plan_words: Vec<u32> = Vec::new();
    let f = |v: f32| v.to_bits();
    plan_words.extend([f(plan.rect.x0), f(plan.rect.z0), f(plan.rect.x1), f(plan.rect.z1)]);
    plan_words.extend([f(plan.density), f(plan.tint), 0, 0]);
    plan_words.extend([plan.density_key as u32, (plan.density_key >> 32) as u32, 0, 0]);
    plan_words.extend([plan.tint_channels[0], plan.tint_channels[1], plan.tint_channels[2], 0]);
    let mut threads = Vec::new();
    for path in &plan.paths {
        let first = (ops.len() / 20) as u32;
        for op in &path.ops {
            ops.extend(op_words(op));
        }
        let count = path.ops.len() as u32;
        let n = path.source.threads();
        threads.push(n);
        match path.source {
            Source::Surface { spacing, jitter, seed, i0, j0, ni, nj } => {
                plan_words.extend([0, first, count, n]);
                plan_words.extend([i0 as u32, j0 as u32, ni, nj]);
                plan_words.extend([f(spacing), f(jitter), 0, 0]);
                plan_words.extend([seed as u32, (seed >> 32) as u32, 0, 0]);
            }
            Source::Random { seed, attempts, cx0, cz0, ncx, .. } => {
                plan_words.extend([1, first, count, n]);
                plan_words.extend([cx0 as u32, cz0 as u32, ncx, attempts]);
                plan_words.extend([0, 0, 0, 0]);
                plan_words.extend([seed as u32, (seed >> 32) as u32, 0, 0]);
            }
        }
    }
    if ops.is_empty() {
        ops.extend([0u32; 20]);
    }
    let capacity: u32 = threads.iter().sum();
    let mut bake_words: Vec<u32> = vec![f(bake.origin[0]), f(bake.origin[1]), f(bake.step), 0, bake.size[0], bake.size[1], 0, 0];
    bake_words.extend(bake.values.iter().map(|v| v.to_bits()));
    let storage = gfx::BufferUsage::STORAGE;
    let bake_buffer = gfx::Buffer::from_slice(storage, gfx::BufferMemory::Static, &bake_words);
    let plan_buffer = gfx::Buffer::from_slice(storage, gfx::BufferMemory::Static, &plan_words);
    let ops_buffer = gfx::Buffer::from_slice(storage, gfx::BufferMemory::Static, &ops);
    let out_bytes = 16 + capacity.max(1) as usize * OUT_FLOATS * 4;
    let out = gfx::Buffer::with_data(storage, gfx::BufferMemory::Static, &vec![0u8; out_bytes]);
    PROGRAM.with(|program| {
        let program = program.borrow();
        let Some(Some(program)) = program.as_ref() else {
            return;
        };
        gfx::bind_storage_buffer(BAKE_SLOT, &bake_buffer);
        gfx::bind_storage_buffer(PLAN_SLOT, &plan_buffer);
        gfx::bind_storage_buffer(OPS_SLOT, &ops_buffer);
        gfx::bind_storage_buffer(OUT_SLOT, &out);
        for (index, &n) in threads.iter().enumerate() {
            if n == 0 {
                continue;
            }
            program.set("pathIndex", gfx::UniformValue::Int(index as i32));
            gfx::dispatch(program, [n.div_ceil(GROUP), 1, 1]);
        }
    });
    let read = gfx::read_buffer_later(&out, 0, out_bytes);
    Some(Generation { out, _buffers: [bake_buffer, plan_buffer, ops_buffer], read })
}

impl Generation {
    /// The placements, once the GPU worked them out (taken once).
    pub fn poll(&mut self) -> Option<Vec<Placement>> {
        let bytes = gfx::take_read(self.read)?;
        let _ = &self.out;
        Some(placements(&bytes))
    }
}

/// The placements in a read back result, in `evaluate`'s order.
fn placements(bytes: &[u8]) -> Vec<Placement> {
    let word = |i: usize| bytes.get(i * 4..i * 4 + 4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let kept = word(0) as usize;
    let capacity = (bytes.len() / 4).saturating_sub(4) / OUT_FLOATS;
    let mut out: Vec<(u32, Placement)> = (0..kept.min(capacity))
        .map(|k| {
            let at = |i: usize| f32::from_bits(word(4 + k * OUT_FLOATS + i));
            let placement = Placement {
                position: [at(0), at(1), at(2)],
                yaw: at(3),
                up: [at(4), at(5), at(6)],
                scale: [at(8), at(9), at(10)],
                tint: [at(12), at(13), at(14)],
            };
            (word(4 + k * OUT_FLOATS + 7), placement)
        })
        .collect();
    out.sort_unstable_by_key(|(order, _)| *order);
    out.into_iter().map(|(_, p)| p).collect()
}

/// An op as the program reads it: 20 words (`Op` in the shader).
fn op_words(op: &Op) -> [u32; 20] {
    let f = |v: f32| v.to_bits();
    let k = |key: u64| [key as u32, (key >> 32) as u32];
    let mut w = [0u32; 20];
    let mut set = |code: [u32; 3], fs: [f32; 4], gs: [f32; 4], keys: [u64; 3]| {
        w[0..3].copy_from_slice(&code);
        for i in 0..4 {
            w[4 + i] = f(fs[i]);
            w[8 + i] = f(gs[i]);
        }
        let [a, b, c] = keys.map(k);
        w[12..14].copy_from_slice(&a);
        w[14..16].copy_from_slice(&b);
        w[16..18].copy_from_slice(&c);
    };
    match *op {
        Op::Mask { channel } => set([0, channel, 0], [0.0; 4], [0.0; 4], [0; 3]),
        Op::Clearance { channel, distance, soft } => set([1, channel, 0], [distance, soft, 0.0, 0.0], [0.0; 4], [0; 3]),
        Op::Noise { channel, threshold, softness } => set([2, channel, 0], [threshold, softness, 0.0, 0.0], [0.0; 4], [0; 3]),
        Op::Slope { min, max, soft } => set([3, 0, 0], [min, max, soft, 0.0], [0.0; 4], [0; 3]),
        Op::Height { min, max, soft } => set([4, 0, 0], [min, max, soft, 0.0], [0.0; 4], [0; 3]),
        Op::DensityCut { multiplier } => set([5, 0, 0], [multiplier, 0.0, 0.0, 0.0], [0.0; 4], [0; 3]),
        Op::Rotate { yaw_min, yaw_max, align, tilt, k } => set([6, 0, 0], [yaw_min, yaw_max, align, tilt], [0.0; 4], k),
        Op::Scale { min, max, height_min, height_max, by_density, k } => {
            set([7, 0, 0], [min, max, height_min, height_max], [by_density, 0.0, 0.0, 0.0], [k[0], k[1], 0])
        }
        Op::Offset { min, max, k } => set([8, 0, 0], [min, max, 0.0, 0.0], [0.0; 4], [k, 0, 0]),
        Op::Split { random, threshold, above, k } => set([9, random as u32, above as u32], [threshold, 0.0, 0.0, 0.0], [0.0; 4], [k, 0, 0]),
    }
    w
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn far_is_the_planners() {
        // The shader's FAR and the planner's must agree.
        assert!(SHADER.contains("const float FAR = 1.0e30;"));
        assert_eq!(super::super::graph::gpu::FAR, 1.0e30);
        // Constants written as halves.
        let halves = |v: u64| format!("uvec2(0x{:08X}u, 0x{:08X}u)", v as u32, (v >> 32) as u32);
        assert!(SHADER.contains(&halves(super::super::graph::gpu::LCG_A)));
        assert!(SHADER.contains(&halves(super::super::graph::gpu::LCG_C)));
        assert!(SHADER.contains(&halves(0x9E3779B97F4A7C15)));
        assert!(SHADER.contains(&halves(0xBF58476D1CE4E5B9)));
        assert!(SHADER.contains(&halves(0x94D049BB133111EB)));
    }
}
