//! Skinned meshes posed on the GPU for the ray traced scene.
//!
//! A moving character used to be skinned on the CPU for every new pose
//! (`model::skin_positions`), uploaded into a new buffer and built into a
//! new bottom level structure, every frame. Now a compute program poses
//! the mesh's vertices into a buffer kept with it, as `model/vertex.glsl`
//! poses them for drawing, and the structure is updated in place (a refit)
//! from them, built anew only every `MAX_UPDATES` poses (a refit keeps the
//! old tree, which fits worse the further the limbs moved).

use std::cell::RefCell;
use std::collections::HashMap;

use cgmath::Matrix4;

use crate::core::gfx::{self, BlasGeometry};

/// Storage slots of the program's buffers (those of the scatter cull,
/// which binds its own again before each dispatch).
const SOURCE_SLOT: u32 = 12;
const BONES_SLOT: u32 = 13;
const POSED_SLOT: u32 = 14;

const GROUP: u32 = 64;

/// Words of a vertex in the source buffer: position (and a word of
/// padding), bone ids, bone weights.
pub const SOURCE_WORDS: usize = 12;

/// Poses in a row a structure is refit for before it is built anew.
const MAX_UPDATES: u32 = 30;

const SHADER: &str = r#"#version 460 core
layout(local_size_x = 64) in;
layout(std430, binding = 12) readonly buffer Source { uint source[]; };
layout(std430, binding = 13) readonly buffer Bones {
    // x: bones, y: vertices.
    uvec4 counts;
    mat4 bones[];
};
layout(std430, binding = 14) writeonly buffer Posed { float posed[]; };

// Bones past the uploaded ones read as zero (as the uniform array in
// `model/vertex.glsl` does).
mat4 bone(uint id) {
    return id < counts.x ? bones[id] : mat4(0.0);
}

void main() {
    uint v = gl_GlobalInvocationID.x;
    if (v >= counts.y) {
        return;
    }
    uint at = v * 12u;
    vec3 position = uintBitsToFloat(uvec3(source[at], source[at + 1u], source[at + 2u]));
    uvec4 ids = uvec4(source[at + 4u], source[at + 5u], source[at + 6u], source[at + 7u]);
    vec4 weights = uintBitsToFloat(uvec4(source[at + 8u], source[at + 9u], source[at + 10u], source[at + 11u]));
    // Up to four weights, stopping at the first zero after the first.
    mat4 transform = bone(ids[0]) * weights[0];
    for (int i = 1; i < 4; i++) {
        if (weights[i] == 0.0) {
            break;
        }
        transform += bone(ids[i]) * weights[i];
    }
    vec4 p = transform * vec4(position, 1.0);
    posed[v * 3u] = p.x;
    posed[v * 3u + 1u] = p.y;
    posed[v * 3u + 2u] = p.z;
}
"#;

/// A skinned mesh posed on the GPU: its vertices as the program reads
/// them, the bones of its pose, the posed positions and their structure.
struct Posed {
    source: gfx::Buffer,
    bones: gfx::Buffer,
    positions: gfx::Buffer,
    vertex_count: u32,
    blas: Option<gfx::Blas>,
    /// The pose the positions (and the structure) are in.
    pose: u64,
    /// Refits since it was last built.
    updates: u32,
    /// What the structure is built from.
    geometry: Option<BlasGeometry>,
    used: u64,
}

#[derive(Default)]
struct State {
    /// `None` once it turned out it cannot run here.
    program: Option<Option<gfx::ComputeProgram>>,
    meshes: HashMap<(u64, usize), Posed>,
    /// A structure was refit since `take_refit` was last asked.
    refit: bool,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

/// Whether skinned meshes are posed on the GPU here (compute and ray
/// tracing; never headless).
pub fn available() -> bool {
    if crate::core::headless::is_headless() || !gfx::supports_compute() || !gfx::ray_tracing_supported() {
        return false;
    }
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        state.program.get_or_insert_with(|| gfx::ComputeProgram::new(SHADER, "ray traced skinning")).is_some()
    })
}

/// The source words of a vertex at `position` with up to four `ids` and
/// `weights` (see `SOURCE_WORDS`).
pub fn source_vertex(position: [f32; 3], ids: [u32; 4], weights: [f32; 4]) -> [u32; SOURCE_WORDS] {
    [
        position[0].to_bits(),
        position[1].to_bits(),
        position[2].to_bits(),
        0,
        ids[0],
        ids[1],
        ids[2],
        ids[3],
        weights[0].to_bits(),
        weights[1].to_bits(),
        weights[2].to_bits(),
        weights[3].to_bits(),
    ]
}

/// The structure of mesh `key` (a model's and the mesh's index) in pose
/// `pose`, with the vertices `source` gives (asked for only the first
/// time) posed by `bones`, `indices` and `count` as for `BlasGeometry`.
/// Poses (and refits or builds) only when the pose is new. Its raw id and
/// what it was built from; `None` where it could not.
pub(super) fn posed(
    key: (u64, usize),
    pose: u64,
    frame: u64,
    source: impl FnOnce() -> Vec<[u32; SOURCE_WORDS]>,
    bones: &[Matrix4<f32>],
    indices: Option<gfx::RawId>,
    count: u32,
    opaque: bool,
) -> Option<(gfx::RawId, BlasGeometry)> {
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        let State { program, meshes, refit: any_refit } = &mut *state;
        let Some(Some(program)) = program.as_ref() else {
            return None;
        };
        if !meshes.contains_key(&key) {
            let vertices = source();
            if vertices.is_empty() {
                return None;
            }
            let posed_usage = gfx::BufferUsage::STORAGE | gfx::BufferUsage::VERTEX | gfx::BufferUsage::RAY_TRACING_INPUT;
            meshes.insert(
                key,
                Posed {
                    source: gfx::Buffer::from_slice(gfx::BufferUsage::STORAGE, gfx::BufferMemory::Static, &vertices),
                    bones: gfx::Buffer::new(gfx::BufferUsage::STORAGE, gfx::BufferMemory::Dynamic, 64 * 16),
                    positions: gfx::Buffer::new(posed_usage, gfx::BufferMemory::Static, vertices.len() * 12),
                    vertex_count: vertices.len() as u32,
                    blas: None,
                    pose: 0,
                    updates: 0,
                    geometry: None,
                    used: frame,
                },
            );
        }
        let mesh = meshes.get_mut(&key)?;
        mesh.used = frame;
        if mesh.pose == pose {
            if let (Some(blas), Some(geometry)) = (&mesh.blas, mesh.geometry) {
                return Some((blas.raw(), geometry));
            }
        }
        // Pose the vertices.
        let mut bytes: Vec<u8> = Vec::with_capacity(16 + bones.len() * 64);
        for word in [bones.len() as u32, mesh.vertex_count, 0, 0] {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        for bone in bones {
            let columns: [[f32; 4]; 4] = (*bone).into();
            for v in columns.iter().flatten() {
                bytes.extend_from_slice(&v.to_le_bytes());
            }
        }
        mesh.bones.replace(&bytes);
        gfx::bind_storage_buffer(SOURCE_SLOT, &mesh.source);
        gfx::bind_storage_buffer(BONES_SLOT, &mesh.bones);
        gfx::bind_storage_buffer(POSED_SLOT, &mesh.positions);
        gfx::dispatch(program, [mesh.vertex_count.div_ceil(GROUP), 1, 1]);
        mesh.pose = pose;
        // Refit, or build anew.
        let geometry = BlasGeometry {
            vertices: mesh.positions.raw(),
            stride: 12,
            vertex_count: mesh.vertex_count,
            indices,
            count,
            opaque,
        };
        let same = mesh.geometry == Some(geometry);
        let refit = same && mesh.updates < MAX_UPDATES && mesh.blas.as_ref().is_some_and(|blas| blas.update(&[geometry]));
        if refit {
            mesh.updates += 1;
            *any_refit = true;
        } else {
            mesh.blas = gfx::Blas::new_dynamic(&[geometry]);
            mesh.updates = 0;
        }
        mesh.geometry = mesh.blas.is_some().then_some(geometry);
        let blas = mesh.blas.as_ref()?;
        Some((blas.raw(), geometry))
    })
}

/// Whether a structure was refit in place since this was last asked (the
/// top level structure has to be refit then too: its bounds changed).
pub(super) fn take_refit() -> bool {
    STATE.with(|state| std::mem::take(&mut state.borrow_mut().refit))
}

/// Let go of the meshes not used for `keep` frames up to `frame`.
pub(super) fn sweep(frame: u64, keep: u64) {
    STATE.with(|state| state.borrow_mut().meshes.retain(|_, mesh| frame.saturating_sub(mesh.used) <= keep));
}

/// Meshes posed on the GPU now (statistics).
pub(super) fn count() -> usize {
    STATE.with(|state| state.borrow().meshes.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_posed_without_a_device() {
        assert!(!available());
        let posed = posed((1, 0), 1, 1, || vec![source_vertex([0.0; 3], [0; 4], [1.0, 0.0, 0.0, 0.0])], &[], None, 3, true);
        assert!(posed.is_none());
    }

    /// The CPU's posing (`model::skin_positions`), for the test below.
    fn pose_on_cpu(vertices: &[([f32; 3], [u32; 4], [f32; 4])], bones: &[Matrix4<f32>]) -> Vec<[f32; 3]> {
        vertices
            .iter()
            .map(|(p, ids, weights)| {
                let bone = |i: usize| bones.get(ids[i] as usize).copied().unwrap_or(Matrix4::from_scale(0.0));
                let mut transform = bone(0) * weights[0];
                for i in 1..4 {
                    if weights[i] == 0.0 {
                        break;
                    }
                    transform = transform + bone(i) * weights[i];
                }
                let v = transform * cgmath::Vector4::new(p[0], p[1], p[2], 1.0);
                [v.x, v.y, v.z]
            })
            .collect()
    }

    /// On a device with ray tracing the GPU poses a mesh as the CPU did,
    /// pose after pose, and the structure is built, then refit, then built
    /// anew after `MAX_UPDATES` refits. Needs a display (`Xvfb`) and Vulkan
    /// with ray queries (lavapipe has them): `FERRITE_RENDERER=vulkan cargo
    /// test -p ferrite --lib raytracing::skin -- --ignored --test-threads=1`.
    #[test]
    #[ignore]
    fn the_gpu_poses_as_the_cpu_did() {
        use cgmath::{Rad, Vector3};
        let mut window = crate::core::window::Window::new(64, 64, "rt skinning");
        assert!(available(), "no compute with ray tracing here");
        // A strip of 2000 vertices along x, weighted between three bones
        // (one past the uploaded ones, which reads as zero).
        let vertices: Vec<([f32; 3], [u32; 4], [f32; 4])> = (0..2000)
            .map(|i| {
                let x = i as f32 * 0.01;
                let w = (i % 100) as f32 / 100.0;
                let ids = [0, 1, if i % 7 == 0 { 5 } else { 2 }, 0];
                let weights = if i % 3 == 0 { [1.0, 0.0, 0.0, 0.0] } else { [1.0 - w, w * 0.6, w * 0.4, 0.0] };
                ([x, (i % 2) as f32, (i % 5) as f32 * 0.1], ids, weights)
            })
            .collect();
        let source = || vertices.iter().map(|(p, ids, w)| source_vertex(*p, *ids, *w)).collect();
        let pose = |t: f32| -> Vec<Matrix4<f32>> {
            vec![
                Matrix4::from_translation(Vector3::new(0.0, t, 0.0)),
                Matrix4::from_angle_z(Rad(t)) * Matrix4::from_scale(1.0 + t * 0.1),
                Matrix4::from_translation(Vector3::new(t, 0.0, -t)) * Matrix4::from_angle_y(Rad(2.0 * t)),
            ]
        };
        let mut blases = Vec::new();
        for step in 0..(MAX_UPDATES + 3) {
            let bones = pose(step as f32 * 0.05);
            gfx::begin_frame();
            let (blas, geometry) =
                posed((9, 0), 100 + step as u64, step as u64, source, &bones, None, 1998, true).expect("posed");
            assert_eq!(geometry.vertex_count, 2000);
            // The same pose again does nothing.
            assert_eq!(posed((9, 0), 100 + step as u64, step as u64, source, &bones, None, 1998, true).map(|p| p.0), Some(blas));
            let read = STATE.with(|state| {
                let state = state.borrow();
                gfx::read_buffer_later(&state.meshes[&(9, 0)].positions, 0, 2000 * 12)
            });
            let mut tlas = gfx::Tlas::new();
            let columns: [[f32; 4]; 4] = Matrix4::from_scale(1.0).into();
            tlas.build(&[gfx::TlasInstance { transform: gfx::TlasInstance::rows(&columns), blas, mask: 1, custom: 0 }]);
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
            let bytes = bytes.expect("positions read back");
            let got: Vec<f32> = bytes.chunks(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect();
            let want = pose_on_cpu(&vertices, &bones);
            let worst = want
                .iter()
                .enumerate()
                .flat_map(|(i, w)| (0..3).map(move |k| (i, k, w[k])))
                .map(|(i, k, w)| (got[i * 3 + k] - w).abs())
                .fold(0.0f32, f32::max);
            assert!(worst < 1e-5, "step {step}: worst difference {worst}");
            blases.push(blas);
        }
        let updates = STATE.with(|state| state.borrow().meshes[&(9, 0)].updates);
        // Built, refit MAX_UPDATES times (the same structure), built anew.
        let first = blases[0];
        assert!(blases[..=MAX_UPDATES as usize].iter().all(|&b| b == first), "{blases:?}");
        assert_ne!(blases[MAX_UPDATES as usize + 1], first);
        assert_eq!(updates, 1);
        assert!(take_refit());
        eprintln!("{} poses match", blases.len());
    }
}
