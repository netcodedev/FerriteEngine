//! Scatter instances culled one by one on the GPU, once a pass, and drawn
//! together across blocks.
//!
//! The CPU still culls and tiers the 16 m cells of instances as before
//! (`ScatterInstances::cell_runs`), and each run of cells it keeps becomes
//! a job here. Jobs drawn with the same program set-up (the same layer,
//! variant and tier: see `ScatterInstances::cull_on_gpu`) form a group.
//! One compute dispatch then goes over every instance of every job and
//! keeps what lies in the view and within the detail range (beyond it the
//! vertex shader shrinks an instance to nothing): those are appended to
//! their group's room in `visible`, unpacked once (the transform from the
//! instance's model to the world, as the vertex shader would build it from
//! the packed words and the block's frame, and the packed tail with its
//! tint), and counted into the group's indirect draws (one per submesh of
//! its tier). Each group is then one draw per submesh, however many blocks
//! of however many chunks it came from, and no vertex unpacks its instance.
//!
//! In the depth prepass a group holds one block's jobs alone: drawn merged
//! there, the same instances took half as long again on the GPU (see
//! `ScatterInstances::cull_on_gpu`).
//!
//! The draws are the same as without (the same tier per cell, the same
//! instances, the same shader), only with fewer instances that would not
//! have shown, in one draw instead of one per block: the picture does not
//! change. The order within a draw does (a workgroup's kept instances of a
//! group take their places together, but workgroups race), which nothing
//! that scatter draws (opaque or cut out, never blended) can show.
//!
//! The dispatch comes first in the terrain's part of a pass (before the
//! ground), where a Vulkan pass has usually not begun drawing, so it costs
//! no break in the pass.

use std::cell::RefCell;

use cgmath::{Matrix4, Vector4};

use crate::core::gfx;

use super::{hiz, pool};

/// Storage slots of the cull's buffers: above those the renderer's own
/// shaders use (lights take 3 and 4), so binding them leaves those alone.
const SOURCE_SLOT: u32 = 12;
const VISIBLE_SLOT: u32 = 13;
const COMMANDS_SLOT: u32 = 14;
const JOBS_SLOT: u32 = 15;

const GROUP: u32 = 64;
/// Words of a kept instance in `visible`: its transform's three rows, the
/// packed tail (scale and tint) and two unused (see `merged_instance_layout`).
pub(super) const WORDS: usize = 16;
const COMMAND_BYTES: usize = std::mem::size_of::<gfx::DrawIndexedIndirect>();

/// How much further than its box a swaying instance may reach (the wind
/// moves its vertices, which no box here knows of): a share of its size
/// and a little more.
pub(super) const SWAY_SHARE: f32 = 0.5;
pub(super) const SWAY_METRES: f32 = 0.25;

/// A detail range's end is culled this far beyond it: the shader's own
/// distance may round a little differently.
const RANGE_MARGIN: f32 = 0.05;

const SHADER: &str = r#"#version 460 core
layout(local_size_x = 64) in;
const float RANGE_MARGIN = 0.05;
struct Job {
    mat4 parent;
    // xyz: the block's frame origin; w: the detail range (0: none).
    vec4 origin;
    // xyz: the frame's extent; w: an instance's sphere radius.
    vec4 extent;
    // x, z: the camera; y: the sphere's centre above the instance's base;
    // w: the share of the range over which the instances thin out (0:
    // they shrink instead, in the vertex shader).
    vec4 eyeLift;
    // First instance in the page, instances, the job's first thread,
    // its group's first command.
    uvec4 run;
    // x: the group's commands (submeshes of the tier); y: the group's
    // first place in `visible`.
    uvec4 more;
};
layout(std430, binding = 12) readonly buffer Source { uint source[]; };
layout(std430, binding = 13) writeonly buffer Visible { uint visible[]; };
layout(std430, binding = 14) buffer Commands { uint commands[]; };
layout(std430, binding = 15) readonly buffer Jobs {
    vec4 planes[6];
    // Jobs; the end and the start of their threads: a dispatch covers one
    // page's jobs. w: the depth
    // pyramid's levels (0: none, see `hiz`).
    uvec4 counts;
    // What the pyramid was made for: the view (relative to `viewOrigin`,
    // as the depth was drawn, see `camera_relative`), its size in pixels.
    mat4 viewProjection;
    vec4 viewSize;
    vec4 viewOrigin;
    // Each level's width, height and first texel in `pyramid`.
    uvec4 levels[16];
    Job jobs[];
};
layout(std430, binding = 11) readonly buffer Pyramid { float pyramid[]; };

// As `unpackInstance` in `scatter_instanced_vertex.glsl` (and
// `packed::matrix`): moved to its base, leaned onto its up vector, turned
// about its upright axis and scaled.
mat4 unpackInstance(uvec4 w, uvec2 tail, vec3 instanceOrigin, vec3 instanceExtent) {
    vec2 xz = unpackUnorm2x16(w.x);
    float y = unpackUnorm2x16(w.y).x;
    vec3 base = instanceOrigin + vec3(xz.x, y, xz.y) * instanceExtent;
    float yaw = float(w.y >> 16u) * (6.2831853 / 65536.0);
    vec2 o = unpackSnorm2x16(w.z);
    vec3 up = vec3(o.x, 1.0 - abs(o.x) - abs(o.y), o.y);
    if (up.y < 0.0) {
        vec2 s = vec2(o.x < 0.0 ? -1.0 : 1.0, o.y < 0.0 ? -1.0 : 1.0);
        up.xz = (1.0 - abs(o.yx)) * s;
    }
    up = normalize(up);
    vec4 q = up.y < -0.999999 ? vec4(1.0, 0.0, 0.0, 0.0) : normalize(vec4(up.z, 0.0, -up.x, 1.0 + up.y));
    float qx = q.x, qy = q.y, qz = q.z, qw = q.w;
    mat3 lean = mat3(
        1.0 - 2.0 * (qy * qy + qz * qz), 2.0 * (qx * qy + qz * qw), 2.0 * (qx * qz - qy * qw),
        2.0 * (qx * qy - qz * qw), 1.0 - 2.0 * (qx * qx + qz * qz), 2.0 * (qy * qz + qx * qw),
        2.0 * (qx * qz + qy * qw), 2.0 * (qy * qz - qx * qw), 1.0 - 2.0 * (qx * qx + qy * qy));
    float c = cos(yaw), s = sin(yaw);
    mat3 turn = mat3(c, 0.0, -s, 0.0, 1.0, 0.0, s, 0.0, c);
    vec2 sxy = unpackHalf2x16(w.w);
    float sz = unpackHalf2x16(tail.x).x;
    mat3 m = lean * turn * mat3(sxy.x, 0.0, 0.0, 0.0, sxy.y, 0.0, 0.0, 0.0, sz);
    return mat4(vec4(m[0], 0.0), vec4(m[1], 0.0), vec4(m[2], 0.0), vec4(base, 1.0));
}

// Whether a sphere at `c` of radius `r` lies wholly behind the depth
// prepass (`hiz`): its nearest point farther than the farthest depth of
// every texel it covers. False when it cannot tell (it reaches behind
// the camera).
bool hidden(vec3 c, float r) {
    vec2 lo = vec2(1.0);
    vec2 hi = vec2(-1.0);
    float nearest = 1.0;
    for (int k = 0; k < 8; k++) {
        vec3 corner = (c - viewOrigin.xyz) + r * vec3((k & 1) != 0 ? 1.0 : -1.0, (k & 2) != 0 ? 1.0 : -1.0, (k & 4) != 0 ? 1.0 : -1.0);
        vec4 p = viewProjection * vec4(corner, 1.0);
        if (p.w <= 1e-3) {
            return false;
        }
        vec3 n = p.xyz / p.w;
        lo = min(lo, n.xy);
        hi = max(hi, n.xy);
        nearest = min(nearest, n.z * 0.5 + 0.5);
    }
    if (nearest <= 0.0) {
        return false;
    }
    // In pixels of the view (row 0 at the bottom, as the depth's).
    vec2 a = clamp(lo * 0.5 + 0.5, 0.0, 1.0) * viewSize.xy;
    vec2 b = clamp(hi * 0.5 + 0.5, 0.0, 1.0) * viewSize.xy;
    // The level whose texels (2^(level+1) pixels) take the rect in about
    // two by two.
    float extent = max(b.x - a.x, b.y - a.y);
    uint level = uint(clamp(ceil(log2(max(extent, 1.0))) - 1.0, 0.0, float(counts.w - 1u)));
    for (;;) {
        uvec4 l = levels[level];
        float texel = exp2(float(level + 1u));
        uvec2 t0 = min(uvec2(a / texel), l.xy - 1u);
        uvec2 t1 = min(uvec2(b / texel), l.xy - 1u);
        if (any(greaterThan(t1 - t0, uvec2(1u))) && level + 1u < counts.w) {
            level += 1u;
            continue;
        }
        float far = 0.0;
        for (uint y = t0.y; y <= t1.y; y++) {
            for (uint x = t0.x; x <= t1.x; x++) {
                far = max(far, pyramid[l.z + y * l.x + x]);
            }
        }
        // A little room for the depth's rounding (24 bits).
        return nearest > far + 1.0 / 1048576.0;
    }
}

// Whether instance `i` of job `job` (`from`: its first word in `source`)
// is drawn: within the detail range, in the view, not behind the prepass.
bool kept(uint job, uint from) {
    uvec2 w = uvec2(source[from], source[from + 1u]);
    vec2 xz = unpackUnorm2x16(w.x);
    float y = unpackUnorm2x16(w.y).x;
    vec3 base = jobs[job].origin.xyz + vec3(xz.x, y, xz.y) * jobs[job].extent.xyz;
    vec3 pivot = (jobs[job].parent * vec4(base, 1.0)).xyz;
    float range = jobs[job].origin.w;
    float d = distance(pivot.xz, jobs[job].eyeLift.xz);
    if (range > 0.0 && d >= range) {
        return false;
    }
    // Thinning out towards the range's end: each instance goes at its own
    // point of the fade (a number of its own, from where it stands), as
    // the vertex shader's `fadeThin` would shrink it to nothing; here it
    // is left out, its vertices never run.
    float thin = jobs[job].eyeLift.w;
    if (thin > 0.0 && range > 0.0) {
        float end = range - RANGE_MARGIN;
        float start = end * (1.0 - clamp(thin, 0.0, 1.0));
        float left = 1.0 - smoothstep(start, end, d);
        float own = fract(sin(dot(pivot.xz, vec2(12.9898, 78.233))) * 43758.5453);
        if (own >= left) {
            return false;
        }
    }
    vec3 c = pivot + vec3(0.0, jobs[job].eyeLift.y, 0.0);
    float r = jobs[job].extent.w;
    for (int k = 0; k < 6; k++) {
        if (dot(planes[k].xyz, c) + planes[k].w < -r) {
            return false;
        }
    }
    return !(counts.w > 0u && hidden(c, r));
}

// Each thread's group (its first command) when its instance is kept, else
// none; and where the workgroup's kept instances of a group start.
shared uint groupOf[64];
shared uint firstOf[64];

void main() {
    uint t = counts.z + gl_GlobalInvocationID.x;
    uint me = gl_LocalInvocationID.x;
    uint job = 0u;
    uint from = 0u;
    bool keep = false;
    if (t < counts.y) {
        // The job whose threads `t` is among: the last that starts at or
        // before it.
        uint lo = 0u;
        uint hi = counts.x - 1u;
        while (lo < hi) {
            uint mid = (lo + hi + 1u) / 2u;
            if (jobs[mid].run.z <= t) {
                lo = mid;
            } else {
                hi = mid - 1u;
            }
        }
        job = lo;
        from = (jobs[job].run.x + t - jobs[job].run.z) * 6u;
        keep = kept(job, from);
    }
    // The kept instances of a group take their places together, one atomic
    // per group and workgroup, in the order of their threads: neighbours
    // (instances lie sorted by cell) stay neighbours in the draw, which
    // keeps the depth tests of the pixels they cover close together.
    uint command = keep ? jobs[job].run.w : 0xFFFFFFFFu;
    groupOf[me] = command;
    memoryBarrierShared();
    barrier();
    uint leader = me;
    uint before = 0u;
    if (keep) {
        uint count = 0u;
        for (uint j = 0u; j < 64u; j++) {
            if (groupOf[j] == command) {
                if (j < me) {
                    before += 1u;
                    leader = min(leader, j);
                }
                count += 1u;
            }
        }
        if (leader == me) {
            firstOf[me] = atomicAdd(commands[command * 5u + 1u], count);
            for (uint k = 1u; k < jobs[job].more.x; k++) {
                atomicAdd(commands[(command + k) * 5u + 1u], count);
            }
        }
    }
    memoryBarrierShared();
    barrier();
    if (!keep) {
        return;
    }
    uint to = (jobs[job].more.y + firstOf[leader] + before) * 16u;
    uvec4 words = uvec4(source[from], source[from + 1u], source[from + 2u], source[from + 3u]);
    uvec2 tail = uvec2(source[from + 4u], source[from + 5u]);
    mat4 m = jobs[job].parent * unpackInstance(words, tail, jobs[job].origin.xyz, jobs[job].extent.xyz);
    // The transform's rows (its last is 0, 0, 0, 1), then the tail.
    for (uint r = 0u; r < 3u; r++) {
        for (uint k = 0u; k < 4u; k++) {
            visible[to + r * 4u + k] = floatBitsToUint(m[k][r]);
        }
    }
    visible[to + 12u] = tail.x;
    visible[to + 13u] = tail.y;
}
"#;

/// A run of a block's instances to cull (see the module).
pub(super) struct Job {
    pub parent: Matrix4<f32>,
    pub origin: [f32; 3],
    pub extent: [f32; 3],
    /// The detail range (0: none).
    pub range: f32,
    pub eye: [f32; 2],
    /// Sphere around an instance: centre this high above its base, radius.
    pub lift: f32,
    pub radius: f32,
    pub page: usize,
    /// First instance in the page and how many.
    pub start: u32,
    pub count: u32,
    /// The group it is drawn with (an index into `run`'s groups).
    pub group: usize,
    /// The share of the range over which the instances thin out (the
    /// `Thin` fade), 0 where they shrink or have no range.
    pub thin: f32,
}

/// Jobs drawn together (see the module): the index count of each submesh
/// of their tier.
pub(super) struct Group {
    pub submeshes: Vec<u32>,
}


#[repr(C)]
#[derive(Clone, Copy)]
struct GpuJob {
    parent: [[f32; 4]; 4],
    origin: [f32; 4],
    extent: [f32; 4],
    eye_lift: [f32; 4],
    run: [u32; 4],
    more: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Header {
    planes: [[f32; 4]; 6],
    counts: [u32; 4],
    view_projection: [[f32; 4]; 4],
    view_size: [f32; 4],
    view_origin: [f32; 4],
    levels: [[u32; 4]; hiz::MAX_LEVELS],
}

impl Header {
    /// The planes, and the depth pyramid `hiz` if there is one (`None`:
    /// the frustum alone).
    fn new(planes: &[Vector4<f32>; 6], hiz: Option<&hiz::View>) -> Self {
        let mut header = Header {
            planes: planes.map(|p| [p.x, p.y, p.z, p.w]),
            counts: [0; 4],
            view_projection: [[0.0; 4]; 4],
            view_size: [0.0; 4],
            view_origin: [0.0; 4],
            levels: [[0; 4]; hiz::MAX_LEVELS],
        };
        if let Some(view) = hiz {
            header.counts[3] = view.levels.len() as u32;
            header.view_projection = view.relative.into();
            header.view_size = [view.size[0] as f32, view.size[1] as f32, 0.0, 0.0];
            header.view_origin = [view.origin.x, view.origin.y, view.origin.z, 0.0];
            for (slot, level) in header.levels.iter_mut().zip(&view.levels) {
                *slot = [level.width, level.height, level.offset, 0];
            }
        }
        header
    }
}

struct Gpu {
    program: gfx::ComputeProgram,
    jobs: gfx::Buffer,
    commands: gfx::Buffer,
    visible: gfx::Buffer,
}

#[derive(Default)]
struct State {
    /// `None` once it turned out it cannot run here.
    gpu: Option<Option<Gpu>>,
    /// The pass the commands are for (`instances::current_pass`).
    pass: u64,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// Whether culling on the GPU runs here (compute, and not headless).
pub(super) fn available() -> bool {
    if crate::core::headless::is_headless() || !gfx::supports_compute() {
        return false;
    }
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        state.gpu.get_or_insert_with(create).is_some()
    })
}

fn create() -> Option<Gpu> {
    let program = gfx::ComputeProgram::new(SHADER, "scatter cull")?;
    let storage = gfx::BufferUsage::STORAGE;
    Some(Gpu {
        program,
        jobs: gfx::Buffer::new(storage, gfx::BufferMemory::Dynamic, 4096),
        commands: gfx::Buffer::new(storage | gfx::BufferUsage::INDIRECT, gfx::BufferMemory::Dynamic, 4096),
        visible: gfx::Buffer::new(storage | gfx::BufferUsage::VERTEX, gfx::BufferMemory::Static, 1 << 20),
    })
}

/// Cull `jobs` for the pass `pass` seen with `view_projection` (whose
/// planes are `planes`): out of the view, and, in the camera's shading
/// pass, behind the depth prepass (`hiz`). Each group's first command
/// (`draw` takes it), in order; `None` where the GPU cannot (`available`).
pub(super) fn run(
    pass: u64,
    view_projection: &Matrix4<f32>,
    planes: &[Vector4<f32>; 6],
    jobs: &[Job],
    groups: &[Group],
) -> Option<Vec<u32>> {
    if jobs.is_empty() || !available() {
        return None;
    }
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        state.pass = pass;
        let Some(Some(gpu)) = state.gpu.as_mut() else {
            return None;
        };
        // Each group's room in `visible` (as many as its jobs have) and
        // its commands (one per submesh), all instances of each counted
        // in by the shader.
        let mut room = vec![0u32; groups.len()];
        for job in jobs {
            room[job.group] += job.count;
        }
        let mut first_commands = Vec::with_capacity(groups.len());
        let mut group_starts = Vec::with_capacity(groups.len());
        let mut commands: Vec<gfx::DrawIndexedIndirect> = Vec::new();
        let mut total = 0u32;
        for (group, &instances) in groups.iter().zip(&room) {
            first_commands.push(commands.len() as u32);
            group_starts.push(total);
            for &index_count in &group.submeshes {
                commands.push(gfx::DrawIndexedIndirect {
                    index_count,
                    instance_count: 0,
                    first_index: 0,
                    base_vertex: 0,
                    first_instance: total,
                });
            }
            total += instances;
        }
        // A dispatch reads one page: the jobs of each page together.
        let mut pages: Vec<usize> = jobs.iter().map(|job| job.page).collect();
        pages.sort_unstable();
        pages.dedup();
        let mut job_bytes: Vec<u8> = Vec::new();
        // (offset of the page's header and jobs in `job_bytes`, their
        // size, threads).
        let mut batches: Vec<(usize, usize, u32)> = Vec::new();
        let mut threads = 0u32;
        // Binds the pyramid where there is one.
        let hiz = hiz::bind_for(view_projection);
        let header = Header::new(planes, hiz.as_ref());
        for &page in &pages {
            // Storage offsets keep to 256 bytes (the largest alignment a
            // device asks).
            while !job_bytes.len().is_multiple_of(256) {
                job_bytes.push(0);
            }
            let at = job_bytes.len();
            job_bytes.extend_from_slice(as_bytes(std::slice::from_ref(&header)));
            let first = threads;
            let mut count = 0u32;
            for job in jobs.iter().filter(|job| job.page == page) {
                let group = job.group;
                let gpu_job = GpuJob {
                    parent: job.parent.into(),
                    origin: [job.origin[0], job.origin[1], job.origin[2], if job.range > 0.0 { job.range + RANGE_MARGIN } else { 0.0 }],
                    extent: [job.extent[0], job.extent[1], job.extent[2], job.radius],
                    eye_lift: [job.eye[0], job.lift, job.eye[1], if job.range > 0.0 { job.thin } else { 0.0 }],
                    run: [job.start, job.count, threads, first_commands[group]],
                    more: [groups[group].submeshes.len() as u32, group_starts[group], 0, 0],
                };
                job_bytes.extend_from_slice(as_bytes(std::slice::from_ref(&gpu_job)));
                threads += job.count;
                count += 1;
            }
            let counts_at = at + std::mem::offset_of!(Header, counts);
            job_bytes[counts_at..counts_at + 12].copy_from_slice(as_bytes(&[count, threads, first]));
            batches.push((at, job_bytes.len() - at, threads - first));
        }
        let needed = total as usize * WORDS * 4;
        if gpu.visible.size() < needed {
            gpu.visible = gfx::Buffer::new(
                gfx::BufferUsage::STORAGE | gfx::BufferUsage::VERTEX,
                gfx::BufferMemory::Static,
                needed.next_power_of_two(),
            );
        }
        gpu.jobs.replace(&job_bytes);
        gpu.commands.replace(as_bytes(&commands));
        gfx::bind_storage_buffer(VISIBLE_SLOT, &gpu.visible);
        gfx::bind_storage_buffer(COMMANDS_SLOT, &gpu.commands);
        for (&(at, size, threads), &page) in batches.iter().zip(&pages) {
            pool::bind_page_storage(page, SOURCE_SLOT);
            gfx::bind_storage_range(JOBS_SLOT, &gpu.jobs, at, size);
            gfx::dispatch(&gpu.program, [threads.div_ceil(GROUP), 1, 1]);
        }
        Some(first_commands)
    })
}

/// Make the culled instances of pass `pass` (see `run`) instance buffer
/// `slot`. False if the pass's cull is gone.
pub(super) fn bind(pass: u64, slot: u32) -> bool {
    STATE.with(|state| {
        let state = state.borrow();
        let Some(Some(gpu)) = state.gpu.as_ref() else {
            return false;
        };
        if state.pass != pass {
            return false;
        }
        gfx::set_vertex_buffer(slot, &gpu.visible, 0, (WORDS * 4) as u32);
        true
    })
}

/// Draw command `command` of pass `pass` (a group's first, see `run`, plus
/// the submesh), with the pipeline, material and buffers set up (`bind`).
pub(super) fn draw(pass: u64, command: u32) -> bool {
    STATE.with(|state| {
        let state = state.borrow();
        let Some(Some(gpu)) = state.gpu.as_ref() else {
            return false;
        };
        if state.pass != pass {
            return false;
        }
        gfx::draw_indexed_indirect(&gpu.commands, command as usize * COMMAND_BYTES, 1, COMMAND_BYTES as u32);
        true
    })
}

fn as_bytes<T: Copy>(values: &[T]) -> &[u8] {
    // SAFETY: only `repr(C)` structs of plain numbers without padding and
    // plain numbers come here.
    unsafe { std::slice::from_raw_parts(values.as_ptr() as *const u8, std::mem::size_of_val(values)) }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Read back the commands and the first `instances` kept of the last
    /// cull (ids for `gfx::take_read`).
    pub(in super::super) fn read_later(instances: usize) -> (u64, u64) {
        STATE.with(|state| {
            let state = state.borrow();
            let gpu = state.gpu.as_ref().unwrap().as_ref().unwrap();
            (
                gfx::read_buffer_later(&gpu.commands, 0, COMMAND_BYTES),
                gfx::read_buffer_later(&gpu.visible, 0, instances * WORDS * 4),
            )
        })
    }

    #[test]
    fn the_shader_keeps_the_range_margin() {
        assert!(SHADER.contains(&format!("const float RANGE_MARGIN = {RANGE_MARGIN:?};")));
    }

    #[test]
    fn the_thinning_is_the_vertex_shaders() {
        // The same number of its own and the same fade as `fadeThin` there.
        let vertex = include_str!("scatter_instanced_vertex.glsl");
        for line in ["fract(sin(dot(", "* 43758.5453)", "vec2(12.9898, 78.233)", "* (1.0 - clamp("] {
            assert!(vertex.contains(line) && SHADER.contains(line), "{line}");
        }
    }

    #[test]
    fn the_unpacking_is_the_vertex_shaders() {
        // The same body as `unpackInstance` there.
        let vertex = include_str!("scatter_instanced_vertex.glsl");
        let body = |source: &str| -> String {
            let start = source.find("    vec2 xz = unpackUnorm2x16(w.x);").unwrap();
            let end = start + source[start..].find("return mat4").unwrap();
            source[start..end].lines().map(str::trim).filter(|l| !l.starts_with("//")).collect::<Vec<_>>().join("\n")
        };
        assert_eq!(body(SHADER), body(vertex));
    }

    #[test]
    fn jobs_are_laid_out_as_the_shader_reads_them() {
        // std430: six vec4 planes, a uvec4, a mat4, two vec4s and 16 uvec4s,
        // then jobs of a mat4 and five vec4s, each aligned to 16 bytes.
        assert_eq!(std::mem::size_of::<Header>(), 112 + 64 + 32 + 16 * 16);
        assert_eq!(std::mem::offset_of!(Header, view_projection), 112);
        assert_eq!(std::mem::offset_of!(Header, view_origin), 192);
        assert_eq!(std::mem::offset_of!(Header, levels), 208);
        assert_eq!(std::mem::size_of::<GpuJob>(), 144);
        assert_eq!(std::mem::offset_of!(GpuJob, run), 112);
        assert_eq!(COMMAND_BYTES, 20);
    }
}
