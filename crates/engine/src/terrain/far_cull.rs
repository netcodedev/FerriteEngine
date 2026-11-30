//! The far models' cards (`far_scatter`) culled one by one on the GPU,
//! once a frame for the camera's view.
//!
//! Every card out to the horizon's edge, all around the camera, used to go
//! through the vertex shader each frame, though most stand behind it or to
//! the side. One compute dispatch now goes over every card of every batch
//! and keeps what lies in the view: those are copied, as they are, into
//! `visible`, and counted into their batch's indirect draw. The draws then
//! take only them, with the same shader: the picture does not change.
//!
//! The dispatch runs before the terrain's ground is drawn (`Terrain::render`
//! calls `FarScatter::cull` first), where a Vulkan pass has usually not
//! begun drawing, so it costs no break in the pass.

use std::cell::RefCell;

use cgmath::{Matrix4, Vector4};

use crate::core::{gfx, view_frustum::ViewFrustum};

/// Storage slots of the cull's buffers (the scatter cull's, which binds
/// its own again before each dispatch).
const SOURCE_SLOT: u32 = 12;
const VISIBLE_SLOT: u32 = 13;
const COMMANDS_SLOT: u32 = 14;
const JOBS_SLOT: u32 = 15;

const GROUP: u32 = 64;
/// Floats of a card: `[x, y, z, turn, scale]` (`far_scatter::instance_layout`).
pub(super) const FLOATS: usize = 5;
const COMMAND_BYTES: usize = std::mem::size_of::<gfx::DrawIndexedIndirect>();

const SHADER: &str = r#"#version 460 core
layout(local_size_x = 64) in;
struct Job {
    // x: the batch's first card (in `source` and `visible`), y: its cards.
    uvec4 run;
    // x: half the card's width, y, z: its bottom and top (times its scale).
    vec4 card;
};
layout(std430, binding = 12) readonly buffer Source { float source[]; };
layout(std430, binding = 13) writeonly buffer Visible { float visible[]; };
layout(std430, binding = 14) buffer Commands { uint commands[]; };
layout(std430, binding = 15) readonly buffer Jobs {
    vec4 planes[6];
    // x: jobs, y: cards in all.
    uvec4 counts;
    Job jobs[];
};

void main() {
    uint t = gl_GlobalInvocationID.x;
    if (t >= counts.y) {
        return;
    }
    // The batch `t` is in: the last that starts at or before it.
    uint lo = 0u;
    uint hi = counts.x - 1u;
    while (lo < hi) {
        uint mid = (lo + hi + 1u) / 2u;
        if (jobs[mid].run.x <= t) {
            lo = mid;
        } else {
            hi = mid - 1u;
        }
    }
    uint from = t * 5u;
    vec3 base = vec3(source[from], source[from + 1u], source[from + 2u]);
    float scale = source[from + 4u];
    vec4 card = jobs[lo].card;
    // A sphere around the card however it is turned: it turns about the
    // upright through its spot, at most `card.x` to either side.
    float half_height = 0.5 * (card.z - card.y);
    vec3 c = base + vec3(0.0, scale * (card.y + half_height), 0.0);
    float r = scale * length(vec2(card.x, half_height));
    for (int k = 0; k < 6; k++) {
        if (dot(planes[k].xyz, c) + planes[k].w < -r) {
            return;
        }
    }
    uint slot = atomicAdd(commands[lo * 5u + 1u], 1u);
    uint to = (jobs[lo].run.x + slot) * 5u;
    for (uint k = 0u; k < 5u; k++) {
        visible[to + k] = source[from + k];
    }
}
"#;

/// A batch's cards to cull: where they start in the shared card buffer,
/// how many, and the card's size (`impostor` half width, bottom, top).
pub(super) struct Job {
    pub first: u32,
    pub count: u32,
    pub card: [f32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct GpuJob {
    run: [u32; 4],
    card: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Header {
    planes: [[f32; 4]; 6],
    counts: [u32; 4],
}

struct Gpu {
    program: gfx::ComputeProgram,
    jobs: gfx::Buffer,
    commands: gfx::Buffer,
    visible: gfx::Buffer,
    /// The four corners of a card as a triangle strip, for the indexed
    /// indirect draws.
    quad: gfx::Buffer,
}

#[derive(Default)]
struct State {
    /// `None` once it turned out it cannot run here.
    gpu: Option<Option<Gpu>>,
    /// Counts the culls run; the commands are the last's.
    culls: u64,
    /// The cull the commands are for (`None` once one failed), and the
    /// jobs they were made for.
    current: Option<u64>,
    jobs: usize,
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
    let program = gfx::ComputeProgram::new(SHADER, "far scatter cull")?;
    let storage = gfx::BufferUsage::STORAGE;
    Some(Gpu {
        program,
        jobs: gfx::Buffer::new(storage, gfx::BufferMemory::Dynamic, 4096),
        commands: gfx::Buffer::new(storage | gfx::BufferUsage::INDIRECT, gfx::BufferMemory::Dynamic, 256),
        visible: gfx::Buffer::new(storage | gfx::BufferUsage::VERTEX, gfx::BufferMemory::Static, 1 << 20),
        quad: gfx::Buffer::from_slice(gfx::BufferUsage::INDEX, gfx::BufferMemory::Static, &[0u16, 1, 2, 3]),
    })
}

/// The six planes as the shader reads them.
fn header(planes: &[Vector4<f32>; 6], jobs: u32, cards: u32) -> Header {
    Header {
        planes: planes.map(|p| [p.x, p.y, p.z, p.w]),
        counts: [jobs, cards, 0, 0],
    }
}

/// Cull the cards of `jobs` (in `cards`, `FLOATS` each, the jobs in order
/// and back to back) seen with `view_projection`: the cull to `draw` from.
/// `None` where the GPU cannot (`available`): draw as without.
pub(super) fn run(view_projection: &Matrix4<f32>, cards: &gfx::Buffer, jobs: &[Job]) -> Option<u64> {
    if jobs.is_empty() || !available() {
        return None;
    }
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        state.current = None;
        state.culls += 1;
        let cull = state.culls;
        let Some(Some(gpu)) = state.gpu.as_mut() else {
            return None;
        };
        let total: u32 = jobs.iter().map(|job| job.count).sum();
        let planes = ViewFrustum::planes(view_projection);
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(as_bytes(std::slice::from_ref(&header(&planes, jobs.len() as u32, total))));
        let mut commands = Vec::with_capacity(jobs.len());
        for job in jobs {
            let gpu_job = GpuJob {
                run: [job.first, job.count, 0, 0],
                card: [job.card[0], job.card[1], job.card[2], 0.0],
            };
            bytes.extend_from_slice(as_bytes(std::slice::from_ref(&gpu_job)));
            commands.push(gfx::DrawIndexedIndirect {
                index_count: 4,
                instance_count: 0,
                first_index: 0,
                base_vertex: 0,
                first_instance: job.first,
            });
        }
        let needed = total as usize * FLOATS * 4;
        if gpu.visible.size() < needed {
            gpu.visible = gfx::Buffer::new(
                gfx::BufferUsage::STORAGE | gfx::BufferUsage::VERTEX,
                gfx::BufferMemory::Static,
                needed.next_power_of_two(),
            );
        }
        gpu.jobs.replace(&bytes);
        gpu.commands.replace(as_bytes(&commands));
        gfx::bind_storage_buffer(SOURCE_SLOT, cards);
        gfx::bind_storage_buffer(VISIBLE_SLOT, &gpu.visible);
        gfx::bind_storage_buffer(COMMANDS_SLOT, &gpu.commands);
        gfx::bind_storage_buffer(JOBS_SLOT, &gpu.jobs);
        gfx::dispatch(&gpu.program, [total.div_ceil(GROUP), 1, 1]);
        state.current = Some(cull);
        state.jobs = jobs.len();
        Some(cull)
    })
}

/// Draw job `job` of cull `cull` (see `run`), with the
/// pipeline, card corners (vertex buffer 0) and textures set up: the kept
/// cards as instance buffer `slot`. False if that cull is not there (then
/// draw as without).
pub(super) fn draw(cull: u64, job: usize, slot: u32, stride: u32) -> bool {
    STATE.with(|state| {
        let state = state.borrow();
        let Some(Some(gpu)) = state.gpu.as_ref() else {
            return false;
        };
        if state.current != Some(cull) || job >= state.jobs {
            return false;
        }
        gfx::set_vertex_buffer(slot, &gpu.visible, 0, stride);
        gfx::set_index_buffer(&gpu.quad, gfx::IndexFormat::U16);
        gfx::draw_indexed_indirect(&gpu.commands, job * COMMAND_BYTES, 1, COMMAND_BYTES as u32);
        true
    })
}

fn as_bytes<T: Copy>(values: &[T]) -> &[u8] {
    // SAFETY: only `repr(C)` structs of plain numbers without padding and
    // plain numbers come here.
    unsafe { std::slice::from_raw_parts(values.as_ptr() as *const u8, std::mem::size_of_val(values)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_are_laid_out_as_the_shader_reads_them() {
        // std430: six vec4 planes and a uvec4, then jobs of a uvec4 and a vec4.
        assert_eq!(std::mem::size_of::<Header>(), 112);
        assert_eq!(std::mem::size_of::<GpuJob>(), 32);
        assert_eq!(COMMAND_BYTES, 20);
        assert_eq!(FLOATS * 4, 20);
    }

    #[test]
    fn nothing_is_culled_without_a_device() {
        let cards = gfx::Buffer::new(gfx::BufferUsage::VERTEX, gfx::BufferMemory::Static, 20);
        let job = Job { first: 0, count: 1, card: [1.0, 0.0, 2.0] };
        assert_eq!(run(&Matrix4::from_scale(1.0), &cards, &[job]), None);
        assert!(!draw(1, 0, 1, 20));
    }

    /// The cull on a real device keeps the cards a sphere test on the CPU
    /// keeps, no more and no fewer. Needs a display (`Xvfb`) and runs on
    /// the backend `FERRITE_RENDERER` picks:
    /// `cargo test -p ferrite --lib far_cull -- --ignored --test-threads=1`.
    #[test]
    #[ignore]
    fn the_gpu_keeps_what_the_cpu_keeps() {
        use cgmath::{perspective, Deg, Point3, Vector3};
        let mut window = crate::core::window::Window::new(64, 64, "far cull");
        assert!(available(), "no compute here");
        eprintln!("backend: {:?}", gfx::backend());
        let view = Matrix4::look_at_rh(Point3::new(0.0, 20.0, 0.0), Point3::new(30.0, 15.0, -100.0), Vector3::unit_y());
        let view_projection = perspective(Deg(60.0), 1.5, 0.5, 20_000.0) * view;
        let planes = ViewFrustum::planes(&view_projection);
        // Two batches of cards on a ring of rings around the camera.
        let mut cards: Vec<[f32; 5]> = Vec::new();
        for i in 0..20_000u32 {
            let angle = i as f32 * 0.618_034 * std::f32::consts::TAU;
            let distance = 50.0 + (i % 400) as f32 * 30.0;
            cards.push([angle.cos() * distance, (i % 7) as f32 * 3.0, angle.sin() * distance, angle, 1.0 + (i % 3) as f32 * 0.5]);
        }
        let jobs = [
            Job { first: 0, count: 12_345, card: [4.0, -0.5, 12.0] },
            Job { first: 12_345, count: 20_000 - 12_345, card: [1.5, 0.0, 3.0] },
        ];
        let expected: Vec<Vec<[u32; 5]>> = jobs
            .iter()
            .map(|job| {
                let mut kept: Vec<[u32; 5]> = cards[job.first as usize..(job.first + job.count) as usize]
                    .iter()
                    .filter(|c| {
                        let half = 0.5 * (job.card[2] - job.card[1]);
                        let centre = Point3::new(c[0], c[1] + c[4] * (job.card[1] + half), c[2]);
                        ViewFrustum::is_sphere_visible(&planes, centre, c[4] * job.card[0].hypot(half))
                    })
                    .map(|c| c.map(f32::to_bits))
                    .collect();
                kept.sort_unstable();
                kept
            })
            .collect();
        assert!(expected.iter().all(|k| !k.is_empty() && k.len() < 10_000));

        let buffer = gfx::Buffer::from_slice(gfx::BufferUsage::VERTEX | gfx::BufferUsage::STORAGE, gfx::BufferMemory::Static, &cards);
        gfx::begin_frame();
        let cull = run(&view_projection, &buffer, &jobs).expect("culled");
        let (commands, visible) = STATE.with(|state| {
            let state = state.borrow();
            let gpu = state.gpu.as_ref().unwrap().as_ref().unwrap();
            (
                gfx::read_buffer_later(&gpu.commands, 0, 2 * COMMAND_BYTES),
                gfx::read_buffer_later(&gpu.visible, 0, cards.len() * FLOATS * 4),
            )
        });
        assert_eq!(STATE.with(|s| s.borrow().current), Some(cull));
        gfx::end_frame();
        window.swap_buffers();
        let (mut got_commands, mut got_visible) = (None, None);
        for _ in 0..20 {
            gfx::begin_frame();
            got_commands = got_commands.or_else(|| gfx::take_read(commands));
            got_visible = got_visible.or_else(|| gfx::take_read(visible));
            gfx::end_frame();
            window.swap_buffers();
            if got_commands.is_some() && got_visible.is_some() {
                break;
            }
        }
        let commands = got_commands.expect("commands read back");
        let visible = got_visible.expect("cards read back");
        let words: Vec<u32> = commands.chunks(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect();
        let floats: Vec<u32> = visible.chunks(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect();
        for (k, job) in jobs.iter().enumerate() {
            let command = &words[k * 5..k * 5 + 5];
            assert_eq!(command[0], 4, "indices");
            assert_eq!(command[4], job.first, "first instance");
            let count = command[1] as usize;
            let mut kept: Vec<[u32; 5]> = (0..count)
                .map(|i| {
                    let at = (job.first as usize + i) * FLOATS;
                    [floats[at], floats[at + 1], floats[at + 2], floats[at + 3], floats[at + 4]]
                })
                .collect();
            kept.sort_unstable();
            // Cards right at a plane may round either way.
            let missing = expected[k].iter().filter(|c| kept.binary_search(c).is_err()).count();
            let extra = kept.iter().filter(|c| expected[k].binary_search(c).is_err()).count();
            assert!(missing + extra <= 2, "job {k}: {} kept, {} expected, {missing} missing, {extra} extra", kept.len(), expected[k].len());
            eprintln!("job {k}: {} of {} cards kept", kept.len(), job.count);
        }
    }
}
