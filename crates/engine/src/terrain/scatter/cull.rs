//! Detail instances (grass) culled one by one on the GPU, once a pass.
//!
//! The CPU still culls and tiers the 16 m cells of instances as before
//! (`ScatterInstances::runs`), and each run of cells it keeps becomes a
//! job here. One compute dispatch then goes over every instance of every
//! job and keeps what lies in the view and within the detail range (beyond
//! it the vertex shader shrinks an instance to nothing): those are copied,
//! packed as they are, into `visible`, and counted into the job's indirect
//! draws (one per submesh of its tier). The draws then take only them.
//!
//! The draws are the same as without (the same tier per cell, the same
//! instances, the same shader), only with fewer instances that would not
//! have shown: the picture does not change.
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
const WORDS: usize = 6;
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
struct Job {
    mat4 parent;
    // xyz: the block's frame origin; w: the detail range (0: none).
    vec4 origin;
    // xyz: the frame's extent; w: an instance's sphere radius.
    vec4 extent;
    // x, z: the camera; y: the sphere's centre above the instance's base.
    vec4 eyeLift;
    // First instance in the page, instances, first in `visible` (and the
    // first thread of the job), first command.
    uvec4 run;
    // x: commands (submeshes of the tier).
    uvec4 more;
};
layout(std430, binding = 12) readonly buffer Source { uint source[]; };
layout(std430, binding = 13) writeonly buffer Visible { uint visible[]; };
layout(std430, binding = 14) buffer Commands { uint commands[]; };
layout(std430, binding = 15) readonly buffer Jobs {
    vec4 planes[6];
    // Jobs; the end and the start of their threads (= of their room in
    // `visible`): a dispatch covers one page's jobs. w: the depth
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

void main() {
    uint t = counts.z + gl_GlobalInvocationID.x;
    if (t >= counts.y) {
        return;
    }
    // The job whose threads `t` is among: the last that starts at or before it.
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
    uint i = t - jobs[lo].run.z;
    uint from = (jobs[lo].run.x + i) * 6u;
    uvec2 w = uvec2(source[from], source[from + 1u]);
    vec2 xz = unpackUnorm2x16(w.x);
    float y = unpackUnorm2x16(w.y).x;
    vec3 base = jobs[lo].origin.xyz + vec3(xz.x, y, xz.y) * jobs[lo].extent.xyz;
    vec3 pivot = (jobs[lo].parent * vec4(base, 1.0)).xyz;
    float range = jobs[lo].origin.w;
    if (range > 0.0 && distance(pivot.xz, jobs[lo].eyeLift.xz) >= range) {
        return;
    }
    vec3 c = pivot + vec3(0.0, jobs[lo].eyeLift.y, 0.0);
    float r = jobs[lo].extent.w;
    for (int k = 0; k < 6; k++) {
        if (dot(planes[k].xyz, c) + planes[k].w < -r) {
            return;
        }
    }
    if (counts.w > 0u && hidden(c, r)) {
        return;
    }
    uint command = jobs[lo].run.w;
    uint slot = atomicAdd(commands[command * 5u + 1u], 1u);
    for (uint k = 1u; k < jobs[lo].more.x; k++) {
        atomicAdd(commands[(command + k) * 5u + 1u], 1u);
    }
    uint to = (jobs[lo].run.z + slot) * 6u;
    for (uint k = 0u; k < 6u; k++) {
        visible[to + k] = source[from + k];
    }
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
    /// Index count of each submesh of the tier drawn.
    pub submeshes: Vec<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Culled {
    /// The first of the job's commands (one per submesh).
    pub command: u32,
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
/// pass, behind the depth prepass (`hiz`). What each job draws, in order.
/// Empty where the GPU cannot (`available`).
pub(super) fn run(pass: u64, view_projection: &Matrix4<f32>, planes: &[Vector4<f32>; 6], jobs: &[Job]) -> Vec<Culled> {
    if jobs.is_empty() || !available() {
        return Vec::new();
    }
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        state.pass = pass;
        let Some(Some(gpu)) = state.gpu.as_mut() else {
            return Vec::new();
        };
        // A dispatch reads one page: the jobs of each page together.
        let mut pages: Vec<usize> = jobs.iter().map(|job| job.page).collect();
        pages.sort_unstable();
        pages.dedup();
        let mut culled = vec![Culled { command: 0 }; jobs.len()];
        let mut commands: Vec<gfx::DrawIndexedIndirect> = Vec::new();
        let mut job_bytes: Vec<u8> = Vec::new();
        // (offset of the page's header and jobs in `job_bytes`, their
        // size, threads).
        let mut batches: Vec<(usize, usize, u32)> = Vec::new();
        let mut visible = 0u32;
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
            let first = visible;
            let mut count = 0u32;
            for (index, job) in jobs.iter().enumerate().filter(|(_, job)| job.page == page) {
                let command = commands.len() as u32;
                culled[index] = Culled { command };
                for &index_count in &job.submeshes {
                    commands.push(gfx::DrawIndexedIndirect {
                        index_count,
                        instance_count: 0,
                        first_index: 0,
                        base_vertex: 0,
                        first_instance: visible,
                    });
                }
                let gpu_job = GpuJob {
                    parent: job.parent.into(),
                    origin: [job.origin[0], job.origin[1], job.origin[2], if job.range > 0.0 { job.range + RANGE_MARGIN } else { 0.0 }],
                    extent: [job.extent[0], job.extent[1], job.extent[2], job.radius],
                    eye_lift: [job.eye[0], job.lift, job.eye[1], 0.0],
                    run: [job.start, job.count, visible, command],
                    more: [job.submeshes.len() as u32, 0, 0, 0],
                };
                job_bytes.extend_from_slice(as_bytes(std::slice::from_ref(&gpu_job)));
                // A job's threads and its room in `visible` run in step.
                visible += job.count;
                count += 1;
            }
            let counts_at = at + std::mem::offset_of!(Header, counts);
            job_bytes[counts_at..counts_at + 12].copy_from_slice(as_bytes(&[count, visible, first]));
            batches.push((at, job_bytes.len() - at, visible - first));
        }
        let needed = visible as usize * WORDS * 4;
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
        culled
    })
}

/// Draw submesh `submesh` of a job culled in pass `pass` (see `run`), with
/// the pipeline, material and vertex buffers set up: the culled instances
/// as instance buffer `slot`. False if the pass's cull is gone (then draw
/// as without).
pub(super) fn draw(pass: u64, culled: Culled, submesh: u32, slot: u32) -> bool {
    STATE.with(|state| {
        let state = state.borrow();
        let Some(Some(gpu)) = state.gpu.as_ref() else {
            return false;
        };
        if state.pass != pass {
            return false;
        }
        gfx::set_vertex_buffer(slot, &gpu.visible, 0, (WORDS * 4) as u32);
        let offset = (culled.command + submesh) as usize * COMMAND_BYTES;
        gfx::draw_indexed_indirect(&gpu.commands, offset, 1, COMMAND_BYTES as u32);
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
