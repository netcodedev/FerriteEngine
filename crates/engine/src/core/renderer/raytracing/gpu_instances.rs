//! Scatter instances (trees, rocks, grass near the camera) handed to the
//! ray traced scene as runs of the scatter pool (`terrain::scatter::pool`)
//! instead of one transform each: a compute program writes their top level
//! instance records straight from the packed instances, once a frame, and
//! the top level structure is built from them after the CPU's own.
//!
//! The CPU used to unpack every instance into a matrix, multiply it by its
//! parent, hand it over, compare it with the frame before and turn it into
//! a record, every frame. The program builds the same transform the scatter
//! vertex shader draws with (`unpackInstance`), so the shadows fall from
//! exactly what is drawn.

use std::cell::RefCell;

use cgmath::Matrix4;

use crate::core::gfx;

/// Storage slots of the program's buffers (those of the scatter cull,
/// which binds its own again before each dispatch).
const SOURCE_SLOT: u32 = 12;
const RECORDS_SLOT: u32 = 13;
const JOBS_SLOT: u32 = 15;

const GROUP: u32 = 64;

const SHADER: &str = r#"#version 460 core
layout(local_size_x = 64) in;
struct Job {
    mat4 parent;
    // xyz: the block's frame origin.
    vec4 origin;
    // xyz: the frame's extent.
    vec4 extent;
    // First instance in the page, instances, first record (and the first
    // thread of the job), the bottom level structure's address (low half).
    uvec4 run;
    // x: the address's high half; y: the custom index and mask word.
    uvec4 more;
};
layout(std430, binding = 12) readonly buffer Source { uint source[]; };
layout(std430, binding = 13) writeonly buffer Records { uint records[]; };
layout(std430, binding = 15) readonly buffer Jobs {
    // Jobs; the end and the start of their threads (= of their records):
    // a dispatch covers one page's jobs.
    uvec4 counts;
    Job jobs[];
};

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

void main() {
    uint t = counts.z + gl_GlobalInvocationID.x;
    if (t >= counts.y) {
        return;
    }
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
    uvec4 w = uvec4(source[from], source[from + 1u], source[from + 2u], source[from + 3u]);
    uvec2 tail = uvec2(source[from + 4u], source[from + 5u]);
    mat4 m = jobs[lo].parent * unpackInstance(w, tail, jobs[lo].origin.xyz, jobs[lo].extent.xyz);
    uint to = t * 16u;
    // A 3x4 transform, row by row.
    for (uint r = 0u; r < 3u; r++) {
        for (uint c = 0u; c < 4u; c++) {
            records[to + r * 4u + c] = floatBitsToUint(m[c][r]);
        }
    }
    records[to + 12u] = jobs[lo].more.y;
    records[to + 13u] = FLAGS_WORD;
    records[to + 14u] = jobs[lo].run.w;
    records[to + 15u] = jobs[lo].more.x;
}
"#;

/// A run of packed scatter instances (`terrain::scatter::packed`) in the
/// scatter pool, placed by `parent`, their positions relative to the box
/// `origin`, `extent`.
#[derive(Clone, Copy, Debug)]
pub struct PackedRun {
    pub page: usize,
    pub start: u32,
    pub count: u32,
    pub parent: Matrix4<f32>,
    pub origin: [f32; 3],
    pub extent: [f32; 3],
}

/// A run with what its records refer to.
struct Job {
    run: PackedRun,
    blas: gfx::RawId,
    address: u64,
    /// Custom index (24 bits) and mask (8) as the record holds them.
    custom_mask: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct GpuJob {
    parent: [[f32; 4]; 4],
    origin: [f32; 4],
    extent: [f32; 4],
    run: [u32; 4],
    more: [u32; 4],
}

struct Gpu {
    program: gfx::ComputeProgram,
    jobs: gfx::Buffer,
    records: gfx::Buffer,
}

#[derive(Default)]
struct State {
    /// `None` once it turned out it cannot run here.
    gpu: Option<Option<Gpu>>,
    /// This frame's runs, in the order they were handed over.
    jobs: Vec<Job>,
    /// The key of the records in `Gpu::records` now.
    written: Option<u64>,
    /// What the records in `Gpu::records` were made from, word for word
    /// (`words_of`), and this frame's: compared, not hashed.
    written_words: Vec<u32>,
    words: Vec<u32>,
    /// The last key given out; a new one for every change.
    last_key: u64,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// Whether the records are written on the GPU here (compute and ray
/// tracing; never headless).
pub fn available() -> bool {
    if crate::core::headless::is_headless() || !gfx::supports_compute() || !gfx::ray_tracing_supported() {
        return false;
    }
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        state.gpu.get_or_insert_with(create).is_some()
    })
}

fn create() -> Option<Gpu> {
    let source = SHADER.replace("FLAGS_WORD", &format!("{}u", gfx::TLAS_RECORD_FLAGS << 24));
    let program = gfx::ComputeProgram::new(&source, "ray traced scatter instances")?;
    let storage = gfx::BufferUsage::STORAGE;
    Some(Gpu {
        program,
        jobs: gfx::Buffer::new(storage, gfx::BufferMemory::Dynamic, 4096),
        records: gfx::Buffer::new(storage | gfx::BufferUsage::RAY_TRACING_INPUT, gfx::BufferMemory::Static, 1 << 16),
    })
}

/// Forget the runs handed over (a new frame's collection begins).
pub(super) fn clear() {
    STATE.with(|state| state.borrow_mut().jobs.clear());
}

/// Hand over `run`, each instance an instance of `blas` with `mask` and
/// `custom` (see `TlasInstance`).
pub(super) fn add(run: PackedRun, blas: gfx::RawId, mask: u8, custom: u32) {
    if run.count == 0 {
        return;
    }
    let address = gfx::accel_address(blas);
    if address == 0 {
        return;
    }
    STATE.with(|state| {
        state.borrow_mut().jobs.push(Job {
            run,
            blas,
            address,
            custom_mask: (custom & 0xFF_FFFF) | (mask as u32) << 24,
        })
    });
}

/// Instances handed over this frame (statistics).
pub(super) fn count() -> usize {
    STATE.with(|state| state.borrow().jobs.iter().map(|job| job.run.count as usize).sum())
}

/// Write the records of the runs handed over this frame, and call `build`
/// with them (`None` when there are none). The runs are let go of.
pub(super) fn write(build: impl FnOnce(Option<&gfx::TlasGpuInstances>)) {
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        let jobs = std::mem::take(&mut state.jobs);
        if jobs.is_empty() || !matches!(state.gpu, Some(Some(_))) {
            build(None);
            return;
        }
        let mut words = std::mem::take(&mut state.words);
        words_of(&jobs, &mut words);
        let same = state.written.is_some() && words == state.written_words;
        let key = if same {
            state.written.expect("checked above")
        } else {
            state.last_key += 1;
            state.last_key
        };
        // This frame's words become the written ones (once written below).
        std::mem::swap(&mut state.written_words, &mut words);
        state.words = words;
        let records_now: u32 = jobs.iter().map(|job| job.run.count).sum();
        if same {
            // The same records as last frame, still there.
            let Some(Some(gpu)) = state.gpu.as_ref() else { unreachable!() };
            build(Some(&gfx::TlasGpuInstances { buffer: &gpu.records, count: records_now, key }));
            return;
        }
        state.written = None;
        let Some(Some(gpu)) = state.gpu.as_mut() else { unreachable!() };
        // A dispatch reads one page: the jobs of each page together, their
        // records in that order.
        let mut order: Vec<usize> = (0..jobs.len()).collect();
        order.sort_by_key(|&i| jobs[i].run.page);
        let mut bytes: Vec<u8> = Vec::new();
        // (page, offset of its jobs in `bytes`, their size, threads).
        let mut batches: Vec<(usize, usize, usize, u32)> = Vec::new();
        let mut records = 0u32;
        let mut at = 0;
        while at < order.len() {
            let page = jobs[order[at]].run.page;
            while !bytes.len().is_multiple_of(256) {
                bytes.push(0);
            }
            let header_at = bytes.len();
            bytes.extend_from_slice(&[0u8; 16]);
            let first = records;
            let mut count = 0u32;
            while at < order.len() && jobs[order[at]].run.page == page {
                let job = &jobs[order[at]];
                let run = &job.run;
                let gpu_job = GpuJob {
                    parent: run.parent.into(),
                    origin: [run.origin[0], run.origin[1], run.origin[2], 0.0],
                    extent: [run.extent[0], run.extent[1], run.extent[2], 0.0],
                    run: [run.start, run.count, records, job.address as u32],
                    more: [(job.address >> 32) as u32, job.custom_mask, 0, 0],
                };
                bytes.extend_from_slice(as_bytes(std::slice::from_ref(&gpu_job)));
                records += run.count;
                count += 1;
                at += 1;
            }
            bytes[header_at..header_at + 12].copy_from_slice(as_bytes(&[count, records, first]));
            batches.push((page, header_at, bytes.len() - header_at, records - first));
        }
        let needed = records as usize * gfx::TLAS_RECORD_BYTES;
        if gpu.records.size() < needed {
            gpu.records = gfx::Buffer::new(
                gfx::BufferUsage::STORAGE | gfx::BufferUsage::RAY_TRACING_INPUT,
                gfx::BufferMemory::Static,
                needed.next_power_of_two(),
            );
        }
        gpu.jobs.replace(&bytes);
        gfx::bind_storage_buffer(RECORDS_SLOT, &gpu.records);
        for &(page, offset, size, threads) in &batches {
            crate::terrain::scatter::bind_pool_page(page, SOURCE_SLOT);
            gfx::bind_storage_range(JOBS_SLOT, &gpu.jobs, offset, size);
            gfx::dispatch(&gpu.program, [threads.div_ceil(GROUP), 1, 1]);
        }
        build(Some(&gfx::TlasGpuInstances { buffer: &gpu.records, count: records, key }));
        state.written = Some(key);
    })
}

/// Everything the records are made from, as words: the same words, the
/// same records. A plain copy and compare costs a fraction of hashing the
/// thousands of numbers every frame.
fn words_of(jobs: &[Job], words: &mut Vec<u32>) {
    words.clear();
    // Anything written into the pool since may have taken a run given back.
    let writes = crate::terrain::scatter::pool_writes();
    words.extend([writes as u32, (writes >> 32) as u32]);
    words.reserve(jobs.len() * 30);
    for job in jobs {
        let run = &job.run;
        let blas = job.blas;
        words.extend([
            run.page as u32,
            (run.page >> 32) as u32,
            run.start,
            run.count,
            blas as u32,
            (blas >> 32) as u32,
            job.address as u32,
            (job.address >> 32) as u32,
            job.custom_mask,
        ]);
        let parent: [[f32; 4]; 4] = run.parent.into();
        words.extend(parent.iter().flatten().chain(&run.origin).chain(&run.extent).map(|v| v.to_bits()));
    }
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
        // std430: a mat4 and four vec4s.
        assert_eq!(std::mem::size_of::<GpuJob>(), 128);
        assert_eq!(std::mem::offset_of!(GpuJob, run), 96);
        assert_eq!(gfx::TLAS_RECORD_BYTES, 16 * 4);
    }

    #[test]
    fn the_unpacking_is_the_vertex_shaders() {
        // The same body as `unpackInstance` there, but for its inputs.
        let vertex = include_str!("../../../terrain/scatter/scatter_instanced_vertex.glsl");
        let body = |source: &str| -> String {
            let start = source.find("    vec2 xz = unpackUnorm2x16(w.x);").unwrap();
            let end = start + source[start..].find("return mat4").unwrap();
            source[start..end].lines().map(str::trim).filter(|l| !l.starts_with("//")).collect::<Vec<_>>().join("\n")
        };
        assert_eq!(body(SHADER), body(vertex));
    }

    #[test]
    fn nothing_is_written_without_a_device() {
        assert!(!available());
        let mut called = false;
        write(|gpu| {
            assert!(gpu.is_none());
            called = true;
        });
        assert!(called);
    }

    /// On a device with ray tracing the records written on the GPU are the
    /// CPU's (`packed::matrix`, the parent, the structure's address, mask
    /// and custom index), and a top level structure builds from them.
    /// Needs a display (`Xvfb`) and Vulkan with ray queries (lavapipe has
    /// them): `FERRITE_RENDERER=vulkan cargo test -p ferrite --lib
    /// gpu_instances -- --ignored --test-threads=1`.
    #[test]
    #[ignore]
    fn the_gpu_writes_the_records_the_cpu_would() {
        use crate::terrain::scatter::{graph::Placement, packed, PoolSlice};
        use cgmath::{Rad, Vector3};
        let mut window = crate::core::window::Window::new(64, 64, "rt instances");
        assert!(available(), "no compute with ray tracing here");
        // A triangle as the mesh.
        let corners: [f32; 9] = [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 2.0, 0.0];
        let vertices = gfx::Buffer::from_slice(gfx::BufferUsage::VERTEX | gfx::BufferUsage::RAY_TRACING_INPUT, gfx::BufferMemory::Static, &corners);
        let geometry = gfx::BlasGeometry { vertices: vertices.raw(), stride: 12, vertex_count: 3, indices: None, count: 3, opaque: true };
        let blas = gfx::Blas::new(&[geometry]).expect("blas");
        // Instances leaning, turned and scaled every way, in two runs.
        let placements: Vec<Placement> = (0..3000)
            .map(|k| {
                let f = |s: u32| ((k as u32).wrapping_mul(2654435761).wrapping_add(s * 40503) >> 8) as f32 % 10_000.0 / 10_000.0;
                let up = Vector3::new(f(1) - 0.5, 1.0, f(2) - 0.5);
                let up = up / (up.x * up.x + up.y * up.y + up.z * up.z).sqrt();
                Placement {
                    position: [100.0 + f(3) * 128.0, -20.0 + f(4) * 64.0, -64.0 + f(5) * 128.0],
                    yaw: f(6) * 20.0 - 10.0,
                    up: [up.x, up.y, up.z],
                    scale: [0.3 + f(7), 0.3 + f(8) * 2.0, 0.3 + f(9)],
                    tint: [0.6 + f(10), 0.7, 0.9],
                }
            })
            .collect();
        let frame = packed::Frame::around(&placements);
        let packed: Vec<packed::Packed> = placements.iter().map(|p| packed::pack(p, &frame)).collect();
        let slice = PoolSlice::new(&packed);
        let parent = Matrix4::from_translation(Vector3::new(5.0, -3.0, 7.0)) * Matrix4::from_angle_y(Rad(0.3));
        let run = |start: u32, count: u32| PackedRun {
            page: slice.page(),
            start: slice.start() + start,
            count,
            parent,
            origin: frame.origin,
            extent: frame.extent,
        };
        gfx::begin_frame();
        clear();
        add(run(0, 1000), blas.raw(), 0x05, 77);
        add(run(1000, 2000), blas.raw(), 0x02, 0x12_3456);
        let mut tlas = gfx::Tlas::new();
        let mut read = 0;
        write(|gpu| {
            let gpu = gpu.expect("records written");
            assert_eq!(gpu.count, 3000);
            read = gfx::read_buffer_later(gpu.buffer, 0, 3000 * gfx::TLAS_RECORD_BYTES);
            tlas.build_with(&[], Some(gpu));
        });
        assert!(tlas.is_built());
        gfx::end_frame();
        window.swap_buffers();
        let mut bytes = None;
        for _ in 0..20 {
            gfx::begin_frame();
            bytes = bytes.or_else(|| gfx::take_read(read));
            gfx::end_frame();
            window.swap_buffers();
            if bytes.is_some() {
                break;
            }
        }
        let bytes = bytes.expect("records read back");
        let words: Vec<u32> = bytes.chunks(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect();
        let address = gfx::accel_address(blas.raw());
        let mut worst = 0.0f32;
        for (i, p) in packed.iter().enumerate() {
            let record = &words[i * 16..i * 16 + 16];
            // `packed::matrix` keeps the tint in its bottom row; the drawn
            // transform (the vertex shader's) has none.
            let cpu: [[f32; 4]; 4] = (parent * Matrix4::from(cpu_without_tint(p, &frame))).into();
            let rows = gfx::TlasInstance::rows(&cpu);
            for r in 0..3 {
                for c in 0..4 {
                    let got = f32::from_bits(record[r * 4 + c]);
                    worst = worst.max((got - rows[r][c]).abs());
                }
            }
            let (mask, custom) = if i < 1000 { (0x05u32, 77u32) } else { (0x02, 0x12_3456) };
            assert_eq!(record[12], custom | mask << 24, "instance {i}");
            assert_eq!(record[13], gfx::TLAS_RECORD_FLAGS << 24);
            assert_eq!(record[14] as u64 | (record[15] as u64) << 32, address);
        }
        // Positions up to ~200 m: a few float steps.
        assert!(worst < 1e-3, "worst difference {worst}");
        eprintln!("3000 records match (worst difference {worst})");
    }

    /// `packed::matrix` without the tint it keeps in its bottom row.
    fn cpu_without_tint(p: &crate::terrain::scatter::packed::Packed, frame: &crate::terrain::scatter::packed::Frame) -> [[f32; 4]; 4] {
        let mut m: [[f32; 4]; 4] = crate::terrain::scatter::packed::matrix(p, frame).into();
        for column in m.iter_mut().take(3) {
            column[3] = 0.0;
        }
        m
    }
}
