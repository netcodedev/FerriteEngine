//! One chunk's placements of a layer and drawing them instanced.

use std::cell::RefCell;

use cgmath::{EuclideanSpace, InnerSpace, Matrix4, Point3, Vector3, Zero};
use glfw::WindowEvent;
use rapier3d::prelude::{ColliderBuilder, ColliderHandle, Pose, RigidBodyHandle, Rotation, Vector};

use crate::core::{
    entity::{component::Component, Entity},
    gfx,
    physics::physics_engine::{collider_tag, PhysicsEngine},
    material::{wind, Material, Pipeline},
    renderer::{depth_pass, pbr::Lighting, shader::Shader},
    scene::Scene,
    view_frustum::{Culled, ViewFrustum},
};

use super::super::ChunkBounds;

use super::*;
use super::{
    detail::CellKey,
    graph::{Placement, ScatterRange},
    packed::{self, Frame, Packed},
    cull,
    pool::Slice,
};

/// An instance taken out of a `ScatterInstances`.
pub struct TakenInstance {
    pub spec: ScatterSpec,
    pub variant: usize,
    /// Where it stood (its base).
    pub position: Point3<f32>,
    pub yaw: f32,
}

/// One layer's instances on one chunk.
pub struct ScatterInstances {
    spec: ScatterSpec,
    /// `instances_by_variant[k]` — placements assigned to variant `k`,
    /// packed (`packed`, relative to `frame`). Empty slots are preserved so
    /// indices align with `ScatterModel::variants`.
    instances_by_variant: Vec<Vec<Packed>>,
    /// The box the packed positions are relative to.
    frame: Frame,
    /// `cells_by_variant[k]` — runs of `instances_by_variant[k]` (sorted
    /// by cell) standing in the same `CELL_SIZE` square, culled and given
    /// a detail tier together. Empty for `single`, which draws everything.
    cells_by_variant: Vec<Vec<InstanceCell>>,
    center: Point3<f32>,
    /// Box around every instance, for frustum culling.
    bounds: ChunkBounds,
    /// Each instance, in the order of `colliders`: landscape instances
    /// only (they may get colliders and be felled); a detail cell keeps
    /// nothing but the packed instances.
    placements: Vec<Placement>,
    /// Per placement, its collider while it has one: only instances near
    /// the camera have them (`sync_colliders`). Kept so they can be taken
    /// out again without removing the chunk they stand on.
    colliders: Vec<Option<ColliderHandle>>,
    /// The body the colliders are parented to (the chunk's), see
    /// `set_collider_body`.
    collider_body: Option<RigidBodyHandle>,
    /// The detail cell these are (see `detail`); `None` for landscape
    /// instances.
    cell: Option<CellKey>,
    /// Sphere around any one instance, with its centre this high above
    /// the instance's base, and its radius (with room for the wind's sway):
    /// what the GPU culls each instance by (`cull`).
    sphere: (f32, f32),
    gpu: RefCell<Option<ScatterGpu>>,
    /// The pass whose culling on the GPU took these instances
    /// (`cull_on_gpu`): drawn with the others of their group then
    /// (`draw_merged`), not on their own.
    merged: std::cell::Cell<Option<u64>>,
}

/// What the lighting uniforms of a scatter program were last set for:
/// the program, the pass (see `ScatterInstances::new_pass`), its view and
/// how it draws. Every chunk's instances of every layer share a program,
/// and the light is the same for all of them within a pass.
#[derive(Clone, Copy, PartialEq)]
pub(super) struct LitFor {
    pub(super) program: u32,
    pub(super) pass: u64,
    pub(super) view_projection: [f32; 16],
    pub(super) to_view: bool,
    pub(super) linear: bool,
    pub(super) ssao_depth: bool,
}

thread_local! {
    static PASS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static LIT_FOR: RefCell<Vec<LitFor>> = const { RefCell::new(Vec::new()) };
}

/// The pass counted by `ScatterInstances::new_pass`.
pub(super) fn current_pass() -> u64 {
    PASS.with(|pass| pass.get())
}

/// Whether the lighting has to be set for `lit_for` (`None`: always, as
/// for a preview, and the next pass sets it again): not if it was set
/// for the same already. Noted as set from here on.
pub(super) fn lighting_needed(lit_for: Option<LitFor>) -> bool {
    LIT_FOR.with(|lit| {
        let mut lit = lit.borrow_mut();
        let Some(lit_for) = lit_for else {
            // Set without a pass: the next pass sets it again.
            lit.clear();
            return true;
        };
        match lit.iter_mut().find(|l| l.program == lit_for.program) {
            Some(l) if *l == lit_for => false,
            Some(l) => {
                *l = lit_for;
                true
            }
            None => {
                lit.push(lit_for);
                true
            }
        }
    })
}

/// Set the wind's time for this frame (the terrain does, once a frame).
pub fn set_wind_clock(seconds: f32) {
    wind::set_clock(seconds);
}

/// How far beyond the radius they were given colliders in instances keep
/// them (`sync_colliders`), so walking to and fro at the edge does not add
/// and drop them again and again.
pub const COLLIDER_MARGIN: f32 = 16.0;

/// Edge of the squares instances are culled and tiered by, in metres.
const CELL_SIZE: f32 = 16.0;

/// A run of instances in the same square (see `cells_by_variant`).
#[derive(Clone, Copy, Debug)]
pub(super) struct InstanceCell {
    pub(super) start: u32,
    pub(super) count: u32,
    /// Sphere around everything the instances draw.
    pub(super) center: Point3<f32>,
    pub(super) radius: f32,
}

/// Sort `instances` by the `CELL_SIZE` square they stand in and return the
/// runs. `reach`, `low`, `high`: how far a variant extends sideways, down
/// and up from where it stands.
pub(super) fn group_into_cells(
    instances: &mut [Placement],
    reach: f32,
    low: f32,
    high: f32,
) -> Vec<InstanceCell> {
    let cell_of = |p: &Placement| {
        (
            (p.position[0] / CELL_SIZE).floor() as i32,
            (p.position[2] / CELL_SIZE).floor() as i32,
        )
    };
    instances.sort_by_key(cell_of);
    let mut cells = Vec::new();
    let mut start = 0;
    while start < instances.len() {
        let key = cell_of(&instances[start]);
        let mut end = start + 1;
        while end < instances.len() && cell_of(&instances[end]) == key {
            end += 1;
        }
        let mut min = [f32::MAX; 3];
        let mut max = [f32::MIN; 3];
        for p in &instances[start..end] {
            let [x, y, z] = p.position;
            min = [min[0].min(x - reach), min[1].min(y + low), min[2].min(z - reach)];
            max = [max[0].max(x + reach), max[1].max(y + high), max[2].max(z + reach)];
        }
        let half = Vector3::new(max[0] - min[0], max[1] - min[1], max[2] - min[2]) * 0.5;
        cells.push(InstanceCell {
            start: start as u32,
            count: (end - start) as u32,
            center: Point3::new(min[0] + half.x, min[1] + half.y, min[2] + half.z),
            radius: (half.x * half.x + half.y * half.y + half.z * half.z).sqrt(),
        });
        start = end;
    }
    cells
}

/// The lists `draw_lit` fills for each block it draws.
#[derive(Default)]
struct DrawScratch {
    /// (variant, tier, first instance, instances) of the CPU's runs.
    runs: Vec<(usize, usize, u32, u32)>,
    variant_runs: Vec<(usize, u32, u32)>,
    items: Vec<(usize, usize, usize, usize)>,
}

thread_local! {
    static DRAW_SCRATCH: RefCell<DrawScratch> = RefCell::new(DrawScratch::default());
}

/// What sets a scatter program up beyond the model and its material:
/// the layer's wind, normals, detail range and fade. Blocks alike in it
/// (and in model, variant and tier) are drawn together (`cull_on_gpu`).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Look {
    range: f32,
    fade: f32,
    thin: bool,
    wind: f32,
    normals_up: f32,
}

impl Look {
    fn of(spec: &ScatterSpec) -> Self {
        Look {
            range: match spec.range {
                ScatterRange::Detail { distance } => distance,
                ScatterRange::Landscape => 0.0,
            },
            fade: spec.fade,
            thin: matches!(spec.fade_mode, super::graph::FadeMode::Thin),
            wind: spec.wind,
            normals_up: spec.normals_up,
        }
    }
}

/// A group's key: the model (by address), its look (by bits), the variant
/// and the tier.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct GroupKey {
    model: usize,
    look: [u32; 5],
    variant: usize,
    tier: usize,
    /// In the depth prepass the block itself (see `cull_on_gpu`), else 0.
    block: usize,
}

impl GroupKey {
    fn of(spec: &ScatterSpec, look: &Look, variant: usize, tier: usize) -> Self {
        GroupKey {
            model: std::rc::Rc::as_ptr(&spec.model) as usize,
            look: [look.range.to_bits(), look.fade.to_bits(), look.thin as u32, look.wind.to_bits(), look.normals_up.to_bits()],
            variant,
            tier,
            block: 0,
        }
    }
}

/// Jobs of one group, culled together and drawn as one per submesh.
struct MergedGroup {
    model: std::rc::Rc<ScatterModel>,
    look: Look,
    variant: usize,
    tier: usize,
    /// Its first command in the pass's cull (`cull::run`).
    first_command: u32,
}

/// The groups of the pass culled last (`cull_on_gpu`), until drawn.
#[derive(Default)]
struct Merged {
    pass: u64,
    groups: Vec<MergedGroup>,
}

thread_local! {
    static MERGED: RefCell<Merged> = RefCell::new(Merged::default());
}

/// How scatter instances draw with `instances` as their instance layout:
/// depth `LEQUAL` (the scene's depth may already be drawn).
fn instanced_desc(instances: gfx::VertexLayout) -> gfx::PipelineDesc {
    gfx::PipelineDesc {
        vertex_layouts: crate::core::gfx::Layouts::of(&[vertex_layout(), instances]),
        depth: gfx::DepthState::LEQUAL,
        ..Default::default()
    }
}

/// After the depth prepass (it draws these instances with the same
/// vertices, see `depth_pass`), a cut-out material is shaded where the
/// prepass left its depth and nowhere else: `EQUAL`, no depth written, a
/// program without `discard` (`InstancedPrepassed`). The same pixels as
/// `LEQUAL` with the cut-out, but each shaded once.
fn equal_of(desc: &gfx::PipelineDesc) -> gfx::PipelineDesc {
    gfx::PipelineDesc { depth: gfx::DepthState { test: true, write: false, func: gfx::CompareFunc::Equal }, ..desc.clone() }
}

/// Sets a scatter program up for drawing (its uniforms, the light), unless
/// it is the one set up last (the materials of a model mostly share one).
struct ProgramSetup<'a> {
    view_projection: &'a Matrix4<f32>,
    /// The block's parent transform and frame (unused when `merged`: each
    /// instance's job brings its own).
    parent: Matrix4<f32>,
    frame: Frame,
    look: Look,
    eye: Point3<f32>,
    depth_only: bool,
    /// Lit once per pass (`lighting_needed`), not every time.
    in_pass: bool,
    lighting: &'a Lighting,
    merged: bool,
    current: Option<u32>,
}

impl ProgramSetup<'_> {
    fn use_program(&mut self, shader: &Shader, desc: &gfx::PipelineDesc) {
        if self.current == Some(shader.id()) {
            return;
        }
        self.current = Some(shader.id());
        let (eye, look) = (self.eye, self.look);
        gfx::set_pipeline(shader.pipeline(desc));
        crate::core::renderer::camera_relative::apply(shader, self.view_projection);
        shader.set_uniform_1i("scatterMerged", self.merged as i32);
        if !self.merged {
            shader.set_uniform_mat4("parentTransform", &self.parent);
            let Frame { origin: o, extent: e } = self.frame;
            shader.set_uniform_3f("instanceOrigin", o[0], o[1], o[2]);
            shader.set_uniform_3f("instanceExtent", e[0], e[1], e[2]);
        }
        // Detail instances shrink away towards the edge of their range.
        shader.set_uniform_4f("detailFade", eye.x, eye.z, look.range, look.fade);
        shader.set_uniform_1i("fadeThin", look.thin as i32);
        wind::apply(shader, look.wind);
        if self.depth_only {
            shader.set_uniform_3f("cameraPosition", eye.x, eye.y, eye.z);
        } else {
            shader.set_uniform_1f("normalsUp", look.normals_up);
            let lit_for = self.in_pass.then(|| LitFor {
                program: shader.id(),
                pass: current_pass(),
                view_projection: *AsRef::<[f32; 16]>::as_ref(self.view_projection),
                to_view: crate::core::renderer::hdr::draws_to_view(),
                linear: crate::core::renderer::hdr::writes_linear(),
                ssao_depth: crate::core::renderer::ssao::in_depth_pass(),
            });
            if lighting_needed(lit_for) {
                self.lighting.apply(shader);
            }
        }
    }
}

/// The items of `sorted` (sorted by `key`) whose key is `wanted`.
fn runs_of<T, K: Ord>(sorted: &[T], key: impl Fn(&T) -> K, wanted: K) -> &[T] {
    let from = sorted.partition_point(|item| key(item) < wanted);
    let to = from + sorted[from..].partition_point(|item| key(item) == wanted);
    &sorted[from..to]
}

struct ScatterGpu {
    /// Every variant's instances, one after the other, in the pool.
    slice: Slice,
    /// Per variant: its first instance in `slice` and how many, `None`
    /// where it has none.
    variants: Vec<Option<(u32, u32)>>,
}

impl ScatterInstances {
    /// Placements are kept (for colliders and felling) only of an
    /// interactive output.
    pub fn new(spec: &ScatterSpec, placements: &[Placement]) -> Self {
        Self::build(spec, placements, spec.interactive)
    }

    /// `keep_placements`: keep each placement as given too (for colliders
    /// and felling); otherwise only the packed instances.
    fn build(spec: &ScatterSpec, placements: &[Placement], keep_placements: bool) -> Self {
        let spec = spec.clone();
        if placements.is_empty() {
            return Self {
                spec,
                instances_by_variant: Vec::new(),
                frame: Frame::UNIT,
                cells_by_variant: Vec::new(),
                center: Point3::new(0.0, 0.0, 0.0),
                bounds: ChunkBounds {
                    min: (0, 0, 0),
                    max: (0, 0, 0),
                },
                placements: Vec::new(),
                colliders: Vec::new(),
                collider_body: None,
                cell: None,
                sphere: (0.0, 0.0),
                gpu: RefCell::new(None),
                merged: std::cell::Cell::new(None),
            };
        }
        let variant_count = spec.model.variants.len();
        let mut by_variant: Vec<Vec<Placement>> = (0..variant_count).map(|_| Vec::new()).collect();
        for p in placements {
            let variant_idx = spec.variants.pick(p.position[0], p.position[2]);
            by_variant[variant_idx].push(*p);
        }

        let sum: Vector3<f32> = placements
            .iter()
            .fold(Vector3::zero(), |acc, p| acc + Vector3::from(p.position));
        let center = Point3::from_vec(sum / placements.len() as f32);

        // Every variant's box, turned any way around its upright axis, as
        // large as the largest instance; a leaning one may reach out as far
        // as it is tall.
        let (mut reach, mut low, mut high) = (0.0f32, 0.0f32, 0.0f32);
        for variant in &spec.model.variants {
            let (min, max) = variant.bounds;
            reach = reach.max(min[0].abs()).max(max[0].abs()).max(min[2].abs()).max(max[2].abs());
            low = low.min(min[1]);
            high = high.max(max[1]);
        }
        let largest = placements.iter().flat_map(|p| p.scale).fold(1.0f32, f32::max);
        let leaning = placements.iter().any(|p| p.up != [0.0, 1.0, 0.0]);
        (reach, low, high) = (reach * largest, low * largest, high * largest);
        if leaning {
            reach = reach.max(high).max(-low);
        }
        let mut min = [f32::MAX; 3];
        let mut max = [f32::MIN; 3];
        for &Placement { position: [x, y, z], .. } in placements {
            min = [min[0].min(x - reach), min[1].min(y + low), min[2].min(z - reach)];
            max = [max[0].max(x + reach), max[1].max(y + high), max[2].max(z + reach)];
        }
        let bounds = ChunkBounds {
            min: (min[0].floor() as i32, min[1].floor() as i32, min[2].floor() as i32),
            max: (max[0].ceil() as i32, max[1].ceil() as i32, max[2].ceil() as i32),
        };
        let half_height = (high - low) * 0.5;
        let sphere = (
            (low + high) * 0.5,
            (reach * reach + half_height * half_height).sqrt() * (1.0 + cull::SWAY_SHARE) + cull::SWAY_METRES,
        );
        let cells_by_variant = by_variant
            .iter_mut()
            .map(|instances| group_into_cells(instances, reach, low, high))
            .collect();
        let frame = Frame::around(placements);
        let instances_by_variant = by_variant
            .iter()
            .map(|instances| instances.iter().map(|p| packed::pack(p, &frame)).collect())
            .collect();

        Self {
            spec,
            instances_by_variant,
            frame,
            cells_by_variant,
            center,
            bounds,
            placements: if keep_placements { placements.to_vec() } else { Vec::new() },
            colliders: Vec::new(),
            collider_body: None,
            cell: None,
            sphere,
            gpu: RefCell::new(None),
            merged: std::cell::Cell::new(None),
        }
    }

    /// A detail output's instances on one cell (colliders only if it is
    /// interactive).
    pub fn new_detail(spec: &ScatterSpec, cell: CellKey, placements: &[Placement]) -> Self {
        let mut instances = Self::build(spec, placements, spec.interactive);
        instances.cell = Some(cell);
        instances
    }

    /// The detail cell these instances are, if they are a detail output's.
    pub fn detail_cell(&self) -> Option<CellKey> {
        self.cell
    }

    pub fn spec(&self) -> &ScatterSpec {
        &self.spec
    }

    /// How many instances there are.
    pub fn len(&self) -> usize {
        self.instances_by_variant.iter().map(Vec::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.instances_by_variant.iter().all(|v| v.is_empty())
    }

    /// One instance of `variant` at the origin, turned by `yaw`; place it
    /// with the parent transform when drawing.
    pub fn single(spec: &ScatterSpec, variant: usize, yaw: f32) -> Self {
        let mut instances_by_variant: Vec<Vec<Packed>> =
            (0..spec.model.variants.len()).map(|_| Vec::new()).collect();
        if let Some(slot) = instances_by_variant.get_mut(variant) {
            slot.push(packed::pack(&Placement::upright([0.0; 3], yaw), &Frame::UNIT));
        }
        Self {
            spec: spec.clone(),
            instances_by_variant,
            frame: Frame::UNIT,
            cells_by_variant: Vec::new(),
            center: Point3::new(0.0, 0.0, 0.0),
            bounds: ChunkBounds {
                min: (0, 0, 0),
                max: (0, 0, 0),
            },
            placements: Vec::new(),
            colliders: Vec::new(),
            collider_body: None,
            cell: None,
            sphere: (0.0, 0.0),
            gpu: RefCell::new(None),
            merged: std::cell::Cell::new(None),
        }
    }

    /// Take out the instance whose collider is `collider` (and the
    /// collider), e.g. a tree that was felled. `None` if it is not one of
    /// these instances.
    pub fn take_instance(
        &mut self,
        collider: ColliderHandle,
        physics: &mut PhysicsEngine,
    ) -> Option<TakenInstance> {
        let index = self.colliders.iter().position(|c| *c == Some(collider))?;
        Some(self.take_index(index, physics))
    }

    /// Take out the instance of the layer with `salt` that stands at
    /// `position` (as `TakenInstance` gives it), collider or not.
    pub fn take_instance_at(
        &mut self,
        salt: u64,
        position: Point3<f32>,
        physics: &mut PhysicsEngine,
    ) -> Option<TakenInstance> {
        let index = self.index_at(salt, position)?;
        Some(self.take_index(index, physics))
    }

    fn index_at(&self, salt: u64, position: Point3<f32>) -> Option<usize> {
        if self.spec.salt != salt {
            return None;
        }
        self.placements.iter().position(|&Placement { position: [x, y, z], .. }| {
            (x - position.x).abs() < 0.05 && (y - position.y).abs() < 0.05 && (z - position.z).abs() < 0.05
        })
    }

    fn take_index(&mut self, index: usize, physics: &mut PhysicsEngine) -> TakenInstance {
        if let Some(Some(collider)) = self.colliders.get(index).copied() {
            physics.remove_collider(collider);
        }
        if index < self.colliders.len() {
            self.colliders.remove(index);
        }
        let Placement { position: [x, y, z], yaw, .. } = self.placements.remove(index);
        let variant = self.spec.variants.pick(x, z);
        // Rebuilt from what is left; the GPU buffers follow on the next draw.
        let rest = Self::new(&self.spec, &self.placements);
        self.instances_by_variant = rest.instances_by_variant;
        self.frame = rest.frame;
        self.cells_by_variant = rest.cells_by_variant;
        *self.gpu.borrow_mut() = None;
        TakenInstance {
            spec: self.spec.clone(),
            variant,
            position: Point3::new(x, y, z),
            yaw,
        }
    }

    pub fn instance_of(&self, collider: ColliderHandle) -> Option<(u64, Point3<f32>)> {
        let index = self.colliders.iter().position(|c| *c == Some(collider))?;
        let [x, y, z] = self.placements[index].position;
        Some((self.spec.salt, Point3::new(x, y, z)))
    }

    /// Height of the tallest part of `variant`, from its base.
    pub fn variant_height(spec: &ScatterSpec, variant: usize) -> f32 {
        spec.model
            .variants
            .get(variant)
            .map_or(1.0, |v| v.bounds.1[1].max(0.1))
    }

    /// Whether these instances are exactly what `spec` asks for.
    pub fn matches(&self, spec: &ScatterSpec) -> bool {
        self.spec.same_as(spec)
    }

    /// Parent the colliders these instances get (`sync_colliders`) to
    /// `body` (the chunk's fixed body): they go with it.
    pub fn set_collider_body(&mut self, body: Option<RigidBodyHandle>) {
        self.collider_body = body;
        self.colliders.resize(self.placements.len(), None);
    }

    /// Give the instances within `radius` (on the ground, metres) of
    /// `near` their colliders, and take them from those beyond `radius +
    /// COLLIDER_MARGIN`; nothing for instances without placements (detail
    /// cells). How many colliders were added or removed.
    pub fn sync_colliders(&mut self, near: Point3<f32>, radius: f32, physics: &mut PhysicsEngine) -> usize {
        if self.placements.is_empty() || !self.spec.interactive {
            return 0;
        }
        self.colliders.resize(self.placements.len(), None);
        let keep = radius + COLLIDER_MARGIN;
        // The whole block beyond reach and without colliders: nothing to do.
        let (min, max) = (self.bounds.min, self.bounds.max);
        let dx = (min.0 as f32 - near.x).max(near.x - max.0 as f32).max(0.0);
        let dz = (min.2 as f32 - near.z).max(near.z - max.2 as f32).max(0.0);
        let block_distance = (dx * dx + dz * dz).sqrt();
        if block_distance > keep && self.colliders.iter().all(Option::is_none) {
            return 0;
        }
        let mut changed = 0;
        for (placement, collider) in self.placements.iter().zip(self.colliders.iter_mut()) {
            let [x, y, z] = placement.position;
            let distance = ((x - near.x).powi(2) + (z - near.z).powi(2)).sqrt();
            match *collider {
                None if distance <= radius => {
                    // The colliders stand and lean as the models do, at the
                    // model's own size (a scaled instance is not scaled here).
                    let variant_idx = self.spec.variants.pick(x, z);
                    let q = placement.rotation();
                    let rotation = Rotation::from_xyzw(q.v.x, q.v.y, q.v.z, q.s);
                    let pose = Pose::from_parts(Vector::new(x, y, z), rotation);
                    let shape = self.spec.model.variants[variant_idx].collider_shape.clone();
                    let built = ColliderBuilder::new(shape).position(pose).user_data(collider_tag::SCATTER).build();
                    *collider = Some(physics.add_collider(built, self.collider_body));
                    changed += 1;
                }
                Some(handle) if distance > keep => {
                    physics.remove_collider(handle);
                    *collider = None;
                    changed += 1;
                }
                _ => {}
            }
        }
        changed
    }

    /// Take these instances' colliders out of the physics world. Harmless
    /// if they are already gone with the chunk body.
    pub fn remove_colliders(&mut self, physics: &mut PhysicsEngine) {
        for handle in self.colliders.drain(..).flatten() {
            physics.remove_collider(handle);
        }
    }

    fn ensure_gpu(&self) {
        if self.gpu.borrow().is_some() || crate::core::headless::is_headless() {
            return;
        }
        let gpu = build_instances_gpu(&self.instances_by_variant);
        *self.gpu.borrow_mut() = Some(gpu);
    }
}

fn build_instances_gpu(instances_by_variant: &[Vec<Packed>]) -> ScatterGpu {
    let all: Vec<Packed> = instances_by_variant.iter().flatten().copied().collect();
    let mut variants = Vec::with_capacity(instances_by_variant.len());
    let mut first = 0;
    for instances in instances_by_variant {
        let count = instances.len() as u32;
        variants.push((count > 0).then_some((first, count)));
        first += count;
    }
    ScatterGpu { slice: Slice::new(&all), variants }
}

/// The tier a shadow map draws at `distance`: one coarser than the view's,
/// but not the last of more than two (typically a billboard, whose shadow
/// would not look like the tree's) unless the view uses it too.
pub(super) fn shadow_lod_index(distance: f32, lod_count: usize) -> usize {
    shadow_tier(distance / lod_factor(), lod_count)
}

/// The tier the ray traced shadows take at `distance`: the one drawn, so
/// a tree is shadowed by its own leaves where they are drawn (a coarser
/// tier shadowed the drawn one with cards it does not show: its crown
/// flickered); but not the last of more than two (typically a
/// billboard, whose shadow would not look like the tree's).
pub(super) fn ray_lod_index(distance: f32, lod_count: usize) -> usize {
    ray_tier(distance / lod_factor(), lod_count)
}

fn pick_lod_index(distance: f32, lod_count: usize) -> usize {
    view_tier(distance / lod_factor(), lod_count)
}

/// How far the graphics settings move the tiers' distances out or in
/// (read once per draw, not per cell: it is looked up in a thread local).
fn lod_factor() -> f32 {
    crate::core::graphics::engine().scatter_lod_factor
}

/// `shadow_lod_index` of a distance already divided by `lod_factor`.
fn shadow_tier(scaled: f32, lod_count: usize) -> usize {
    let view = view_tier(scaled, lod_count);
    let coarsest = if lod_count > 2 { lod_count - 2 } else { lod_count.saturating_sub(1) };
    view.max((view + 1).min(coarsest))
}

/// `ray_lod_index` of a distance already divided by `lod_factor`.
fn ray_tier(scaled: f32, lod_count: usize) -> usize {
    let view = view_tier(scaled, lod_count);
    if lod_count > 2 {
        view.min(lod_count - 2)
    } else {
        view
    }
}

/// `pick_lod_index` of a distance already divided by `lod_factor`.
fn view_tier(distance: f32, lod_count: usize) -> usize {
    if lod_count == 0 {
        return 0;
    }
    let max_lod = lod_count - 1;
    if distance < LOD_DIST_NEAR {
        return 0;
    }
    if distance < LOD_DIST_MID {
        return 1.min(max_lod);
    }
    if distance < LOD_DIST_FAR {
        return 2.min(max_lod);
    }
    3.min(max_lod)
}

impl Component for ScatterInstances {
    fn update(&mut self, _: &mut Scene, _: &mut Entity, _: f64) {}

    fn memory_report(&self, report: &mut crate::core::memory::Report) {
        use crate::core::memory::vec_bytes;
        let instances: usize = self.instances_by_variant.iter().map(vec_bytes).sum::<usize>()
            + self.cells_by_variant.iter().map(vec_bytes).sum::<usize>()
            + vec_bytes(&self.placements)
            + vec_bytes(&self.colliders);
        let name = if self.cell.is_some() { "detail cells: instances" } else { "chunk layers: instances" };
        report.add("scatter", name, 1, instances);
        report.add("scatter", "instance colliders", self.colliders.iter().flatten().count(), 0);
    }

    fn render(
        &self,
        scene: &Scene,
        _: &Entity,
        view_projection: &Matrix4<f32>,
        parent_transform: &Matrix4<f32>,
    ) {
        // The ground map holds the terrain alone.
        if crate::core::renderer::weather::exposure::in_ground_pass() {
            return;
        }
        // Culled on the GPU for this pass and drawn with the others of
        // their group (or found out of view there): nothing left to do.
        if self.merged.get() == Some(current_pass()) {
            return;
        }
        if !ViewFrustum::is_bounds_in_frustum_matrix(view_projection, self.bounds) {
            let cells: usize = self.cells_by_variant.iter().map(Vec::len).sum();
            ViewFrustum::count_many(Culled::ScatterCell, cells as u32, 0);
            return;
        }
        let Some(lighting) = Lighting::from_scene(scene) else {
            return;
        };
        // Shadow maps and other depth passes away from the camera's view
        // take a coarser tier: their texels are bigger than the detail.
        let in_view = crate::core::renderer::hdr::draws_to_view()
            || crate::core::renderer::ssao::in_depth_pass();
        // Collecting for ray tracing decides for itself (grass may cast
        // ray traced shadows).
        if !in_view && !self.spec.shadows && !crate::core::renderer::raytracing::collecting() {
            return;
        }
        let lod = LodChoice::PerCell {
            eye: lighting.camera_position,
            shadow: !in_view,
        };
        self.draw_lit(view_projection, parent_transform, &lighting, lod, true);
    }

    fn handle_event(&mut self, _: &mut glfw::Glfw, _: &mut glfw::Window, _: &WindowEvent) {}

    fn on_remove(&mut self, physics: &mut PhysicsEngine) {
        self.remove_colliders(physics);
    }
}

/// How far from the camera grass casts ray traced shadows (metres).
const RAY_TRACED_GRASS_DISTANCE: f32 = 40.0;

impl ScatterInstances {
    /// A new pass begins (the terrain calls this before its chunks are
    /// drawn): the lighting is set on the scatter program again, once.
    pub fn new_pass() {
        PASS.with(|pass| pass.set(pass.get().wrapping_add(1)));
    }

    /// Draw the instances. Needs no scene, so previews can use it too.
    pub fn draw(
        &self,
        view_projection: &Matrix4<f32>,
        parent_transform: &Matrix4<f32>,
        lighting: &Lighting,
        lod: LodChoice,
    ) {
        self.draw_lit(view_projection, parent_transform, lighting, lod, false);
    }

    /// Hand the instances to the ray traced shadows' scene: landscape
    /// instances that cast shadows (trees, rocks), each cell at the detail
    /// tier it is drawn at (`ray_lod_index`). Detail scatter (grass) only with its own
    /// setting, and only near the camera: many instances for what its
    /// shadows add; then it casts them whatever its layer says (its shadow
    /// maps would have been too coarse for it).
    fn collect_for_ray_tracing(&self, view_projection: &Matrix4<f32>, parent_transform: &Matrix4<f32>, eye: Point3<f32>) {
        use crate::core::renderer::raytracing;
        let grass = match self.spec.range {
            ScatterRange::Landscape if self.spec.shadows => false,
            ScatterRange::Detail { .. } if crate::core::graphics::engine().ray_traced_grass => true,
            _ => return,
        };
        self.ensure_gpu();
        let gpu_borrow = self.gpu.borrow();
        let gpu = gpu_borrow.as_ref().expect("gpu just initialized");
        let r = &*self.spec.model;
        let planes = ViewFrustum::planes(view_projection);
        let factor = lod_factor();
        let frame = self.frame;
        let Frame { origin, extent } = frame;
        // (tier, first instance, instances) of one variant.
        let mut runs: Vec<(usize, usize, usize)> = Vec::new();
        let mut packed_runs: Vec<raytracing::PackedRun> = Vec::new();
        for (variant_idx, variant_gpu) in gpu.variants.iter().enumerate() {
            let Some((variant_first, _)) = *variant_gpu else {
                continue;
            };
            let kind = &r.variants[variant_idx];
            let tiers = kind.lods.len();
            if tiers == 0 {
                continue;
            }
            let Some(placed) = self.instances_by_variant.get(variant_idx) else {
                continue;
            };
            runs.clear();
            match self.cells_by_variant.get(variant_idx) {
                Some(cells) if !cells.is_empty() => {
                    for cell in cells {
                        if !ViewFrustum::is_sphere_visible(&planes, cell.center, cell.radius) {
                            continue;
                        }
                        let distance = (cell.center - eye).magnitude();
                        if grass && distance - cell.radius >= RAY_TRACED_GRASS_DISTANCE {
                            continue;
                        }
                        let tier = ray_tier(distance / factor, tiers);
                        let (start, count) = (cell.start as usize, cell.count as usize);
                        // Neighbouring cells of a tier: one run.
                        match runs.last_mut() {
                            Some((last, first, n)) if *last == tier && *first + *n == start => *n += count,
                            _ => runs.push((tier, start, count)),
                        }
                    }
                }
                _ if grass && (self.center - eye).magnitude() > RAY_TRACED_GRASS_DISTANCE => {}
                _ => runs.push((ray_lod_index((self.center - eye).magnitude(), tiers), 0, placed.len())),
            }
            for tier in 0..tiers {
                if !runs.iter().any(|run| run.0 == tier) {
                    continue;
                }
                // The tier's runs, handed over together: the material, the
                // structure and the surface record are looked up once.
                packed_runs.clear();
                packed_runs.extend(runs.iter().filter(|run| run.0 == tier).map(|&(_, start, count)| raytracing::PackedRun {
                    page: gpu.slice.page(),
                    start: gpu.slice.start() + variant_first + start as u32,
                    count: count as u32,
                    parent: *parent_transform,
                    origin,
                    extent,
                }));
                for sub in &kind.lods[tier].submeshes {
                    let material = kind.model.material(sub.material_index);
                    let (shadows, visibility) = match material {
                        Some(material) => (material.shadows, raytracing::ray_visibility(material)),
                        None => (true, raytracing::RayVisibility::Opaque),
                    };
                    if (!shadows && !grass) || visibility == raytracing::RayVisibility::Hidden {
                        continue;
                    }
                    let opaque = visibility == raytracing::RayVisibility::Opaque;
                    let stride = vertex_layout().stride;
                    let geometry = gfx::BlasGeometry {
                        vertices: sub.vertices.raw(),
                        stride,
                        vertex_count: (sub.vertices.size() / stride as usize) as u32,
                        indices: Some(sub.indices.raw()),
                        count: sub.index_count,
                        opaque,
                    };
                    // The UV follows position and normal (`vertex_layout`).
                    let cutout = material
                        .and_then(|material| raytracing::Cutout::of(material, 24))
                        .map(|cutout| cutout.wind_scaled(self.spec.wind));
                    let look = raytracing::Look::of(material, Some(24));
                    let runs = &runs;
                    raytracing::add_packed_runs(geometry, cutout, &look, &packed_runs, || {
                        runs.iter()
                            .filter(move |run| run.0 == tier)
                            .flat_map(move |&(_, start, count)| placed[start..start + count].iter())
                            .map(move |t| parent_transform * packed::matrix(t, &frame))
                    });
                }
            }
        }
    }

    /// `draw`; with `in_pass`, `lighting` is the scene's for this pass and
    /// is set on the program only if it was not yet in this pass.
    fn draw_lit(
        &self,
        view_projection: &Matrix4<f32>,
        parent_transform: &Matrix4<f32>,
        lighting: &Lighting,
        lod: LodChoice,
        in_pass: bool,
    ) {
        if self.is_empty() {
            return;
        }
        if crate::core::renderer::raytracing::collecting() {
            self.collect_for_ray_tracing(view_projection, parent_transform, lighting.camera_position);
            return;
        }
        self.ensure_gpu();
        let gpu_borrow = self.gpu.borrow();
        let gpu = gpu_borrow.as_ref().expect("gpu just initialized");

        let r = &*self.spec.model;
        // Depth alone in depth passes: the cut-out and the wind, no light.
        let depth_only = depth_pass::is_active();
        let pipeline = if depth_only { Pipeline::InstancedDepth } else { Pipeline::Instanced };
        let shadow_pass = !crate::core::renderer::hdr::draws_to_view()
            && !crate::core::renderer::ssao::in_depth_pass();
        let desc = instanced_desc(instance_layout());
        let prepassed = in_pass && !depth_only && gfx::pass_overrides().depth_less_equal;
        let equal_desc = equal_of(&desc);
        let eye = lighting.camera_position;
        let mut setup = ProgramSetup {
            view_projection,
            parent: *parent_transform,
            frame: self.frame,
            look: Look::of(&self.spec),
            eye,
            depth_only,
            in_pass,
            lighting,
            merged: false,
            current: None,
        };

        let planes = matches!(lod, LodChoice::PerCell { .. })
            .then(|| ViewFrustum::planes(view_projection));
        let reach = self.detail_reach(parent_transform, eye);
        // What is drawn, gathered first and then drawn by material: the
        // variants of a pack share their materials (bark, leaves), so each
        // is set up once rather than once per variant.
        // Lists kept from call to call: this runs for every block in every
        // pass, thousands of times a frame.
        let DrawScratch { mut runs, mut variant_runs, mut items } = DRAW_SCRATCH.with(|s| std::mem::take(&mut *s.borrow_mut()));
        runs.clear();
        // (material key, variant, tier, submesh); key 0: no material of
        // its own (the fallback, set up every time).
        items.clear();
        for (variant_idx, variant_gpu_opt) in gpu.variants.iter().enumerate() {
            let Some((_, instance_count)) = *variant_gpu_opt else { continue };
            let kind = &r.variants[variant_idx];
            let tiers = kind.lods.len();
            variant_runs.clear();
            self.cell_runs(variant_idx, tiers, instance_count, lod, planes.as_ref(), reach, &mut variant_runs);
            runs.extend(variant_runs.iter().map(|&(tier, start, count)| (variant_idx, tier, start, count)));
            for lod_idx in 0..tiers {
                if !variant_runs.iter().any(|run| run.0 == lod_idx) {
                    continue;
                }
                for (submesh, sub) in kind.lods[lod_idx].submeshes.iter().enumerate() {
                    let key = kind.model.material(sub.material_index).map_or(0, |m| m as *const Material as usize);
                    items.push((key, variant_idx, lod_idx, submesh));
                }
            }
        }
        // Stable: within a material, the variants keep their order.
        items.sort_by_key(|item| item.0);
        // By variant and tier (stable: a tier's runs keep their order), so
        // each submesh finds its runs by a binary search.
        runs.sort_by_key(|run| (run.0, run.1));
        let mut bound: Option<usize> = None;
        for &(key, variant_idx, lod_idx, submesh) in &items {
            let Some((first, _)) = gpu.variants[variant_idx] else { continue };
            let kind = &r.variants[variant_idx];
            let sub = &kind.lods[lod_idx].submeshes[submesh];
            let fallback;
            let material = match kind.model.material(sub.material_index) {
                Some(material) => material,
                None => {
                    fallback = Material::standard();
                    &fallback
                }
            };
            if depth_only && shadow_pass && !material.shadows {
                continue;
            }
            if key == 0 || bound != Some(key) {
                let (shader, desc) = if prepassed && material.is_cutout() {
                    (material.program(Pipeline::InstancedPrepassed), &equal_desc)
                } else {
                    (material.program(pipeline), &desc)
                };
                setup.use_program(&shader, desc);
                material.bind(&shader);
                bound = Some(key);
            }
            sub.bind();
            gpu.slice.bind(1);
            let base = gpu.slice.start() + first;
            for &(_, _, start, count) in runs_of(&runs, |run| (run.0, run.1), (variant_idx, lod_idx)) {
                gfx::draw_indexed_instanced(0, sub.index_count, 0, base + start, count);
            }
        }
        DRAW_SCRATCH.with(|s| *s.borrow_mut() = DrawScratch { runs, variant_runs, items });
    }

    /// For a detail output: the camera seen from these instances' frame
    /// of reference and how far they are drawn, while the parent transform
    /// only moves them (then whole cells beyond the range are left out).
    fn detail_reach(&self, parent_transform: &Matrix4<f32>, eye: Point3<f32>) -> Option<(Point3<f32>, f32)> {
        let ScatterRange::Detail { distance } = self.spec.range else {
            return None;
        };
        let m = parent_transform;
        let moves_only = [m.x.x, m.y.y, m.z.z] == [1.0; 3]
            && [m.x.y, m.x.z, m.y.x, m.y.z, m.z.x, m.z.y, m.x.w, m.y.w, m.z.w] == [0.0; 9];
        (moves_only && distance > 0.0).then(|| (eye - m.w.truncate(), distance))
    }

    /// The runs of `variant`'s instances to draw as `(tier, first, count)`
    /// (into `runs`): its cells in view, neighbours of a tier as one run;
    /// with `reach` (see `detail_reach`) not those wholly beyond the
    /// range, where the shader shrinks every instance to nothing.
    #[allow(clippy::too_many_arguments)]
    fn cell_runs(
        &self,
        variant: usize,
        tiers: usize,
        instance_count: u32,
        lod: LodChoice,
        planes: Option<&[cgmath::Vector4<f32>; 6]>,
        reach: Option<(Point3<f32>, f32)>,
        runs: &mut Vec<(usize, u32, u32)>,
    ) {
        let cells = self.cells_by_variant.get(variant);
        match (lod, planes, cells) {
            (LodChoice::PerCell { eye, shadow }, Some(planes), Some(cells)) if !cells.is_empty() => {
                let factor = lod_factor();
                for cell in cells {
                    let visible = ViewFrustum::is_sphere_visible(planes, cell.center, cell.radius);
                    ViewFrustum::count(Culled::ScatterCell, visible);
                    if !visible {
                        continue;
                    }
                    if let Some((eye, range)) = reach {
                        let (dx, dz) = (cell.center.x - eye.x, cell.center.z - eye.z);
                        if (dx * dx + dz * dz).sqrt() - cell.radius > range {
                            continue;
                        }
                    }
                    let distance = (cell.center - eye).magnitude() / factor;
                    let tier = if shadow { shadow_tier(distance, tiers) } else { view_tier(distance, tiers) };
                    // Neighbouring cells of a tier: one draw.
                    match runs.last_mut() {
                        Some((last, start, count)) if *last == tier && *start + *count == cell.start => {
                            *count += cell.count;
                        }
                        _ => runs.push((tier, cell.start, cell.count)),
                    }
                }
            }
            _ => {
                let tier = match lod {
                    LodChoice::Distance(distance) => pick_lod_index(distance, tiers),
                    LodChoice::Fixed(tier) => tier.min(tiers.saturating_sub(1)),
                    LodChoice::Shadow(distance) => shadow_lod_index(distance, tiers),
                    LodChoice::PerCell { eye, shadow } => {
                        let distance = (self.center - eye).magnitude();
                        if shadow {
                            shadow_lod_index(distance, tiers)
                        } else {
                            pick_lod_index(distance, tiers)
                        }
                    }
                };
                runs.push((tier, 0, instance_count));
            }
        }
    }

    /// Cull the instances of `blocks` (each with its parent transform) on
    /// the GPU for the pass just begun (`new_pass`), seen with
    /// `view_projection` from `eye` (`in_view`: the camera's view, not a
    /// shadow map's), into groups drawn together by `draw_merged`. The
    /// blocks then draw nothing of their own in this pass. Nothing where
    /// the GPU cannot (they draw as before).
    pub fn cull_on_gpu(
        blocks: &[(&ScatterInstances, Matrix4<f32>)],
        view_projection: &Matrix4<f32>,
        eye: Point3<f32>,
        in_view: bool,
    ) {
        MERGED.with(|m| m.borrow_mut().groups.clear());
        if blocks.is_empty() || !cull::available() {
            return;
        }
        let planes = ViewFrustum::planes(view_projection);
        let lod = LodChoice::PerCell { eye, shadow: !in_view };
        let mut jobs: Vec<cull::Job> = Vec::new();
        let mut groups: Vec<cull::Group> = Vec::new();
        let mut merged: Vec<MergedGroup> = Vec::new();
        let mut by_key: std::collections::HashMap<GroupKey, usize, std::hash::BuildHasherDefault<gfx::fx::FxHasher>> =
            Default::default();
        // The blocks this pass's cull takes (and their own draws leave out).
        let mut taken: Vec<&ScatterInstances> = Vec::with_capacity(blocks.len());
        let mut runs = Vec::new();
        // The depth prepass (cut-outs writing depth) runs faster on the GPU
        // with a group per block than with the blocks' groups merged
        // (measured 2026-12-16 on an RTX 4070 Ti: 0.85 against 1.3 ms at
        // the village, the same instances; not the order of the instances
        // nor their size). The other passes merge them.
        let per_block = crate::core::renderer::ssao::in_depth_pass();
        for (block, parent) in blocks {
            if block.is_empty() || (!in_view && !block.spec.shadows) {
                continue;
            }
            taken.push(block);
            if !ViewFrustum::is_bounds_in_frustum_matrix(view_projection, block.bounds) {
                let cells: usize = block.cells_by_variant.iter().map(Vec::len).sum();
                ViewFrustum::count_many(Culled::ScatterCell, cells as u32, 0);
                continue;
            }
            let range = match block.spec.range {
                ScatterRange::Detail { distance } => distance.max(0.0),
                ScatterRange::Landscape => 0.0,
            };
            block.ensure_gpu();
            let gpu_borrow = block.gpu.borrow();
            let Some(gpu) = gpu_borrow.as_ref() else {
                continue;
            };
            let reach = block.detail_reach(parent, eye);
            let look = Look::of(&block.spec);
            for (variant, slot) in gpu.variants.iter().enumerate() {
                let Some((first, count)) = *slot else { continue };
                let kind = &block.spec.model.variants[variant];
                runs.clear();
                block.cell_runs(variant, kind.lods.len(), count, lod, Some(&planes), reach, &mut runs);
                for &(tier, start, count) in &runs {
                    if count == 0 || kind.lods[tier].submeshes.is_empty() {
                        continue;
                    }
                    let mut key = GroupKey::of(&block.spec, &look, variant, tier);
                    if per_block {
                        key.block = *block as *const ScatterInstances as usize;
                    }
                    let group = *by_key.entry(key).or_insert_with(|| {
                        groups.push(cull::Group {
                            submeshes: kind.lods[tier].submeshes.iter().map(|sub| sub.index_count).collect(),
                        });
                        merged.push(MergedGroup { model: block.spec.model.clone(), look, variant, tier, first_command: 0 });
                        groups.len() - 1
                    });
                    let Frame { origin, extent } = block.frame;
                    jobs.push(cull::Job {
                        parent: *parent,
                        origin,
                        extent,
                        range,
                        eye: [eye.x, eye.z],
                        lift: block.sphere.0,
                        radius: block.sphere.1,
                        page: gpu.slice.page(),
                        start: gpu.slice.start() + first + start,
                        count,
                        group,
                        thin: if look.thin { look.fade.max(0.0) } else { 0.0 },
                    });
                }
            }
        }
        let pass = current_pass();
        let first_commands = if jobs.is_empty() {
            Some(Vec::new())
        } else {
            cull::run(pass, view_projection, &planes, &jobs, &groups)
        };
        let Some(first_commands) = first_commands else {
            return;
        };
        for (group, first_command) in merged.iter_mut().zip(first_commands) {
            group.first_command = first_command;
        }
        for block in taken {
            block.merged.set(Some(pass));
        }
        MERGED.with(|m| {
            let mut m = m.borrow_mut();
            m.pass = pass;
            m.groups = merged;
        });
    }

    /// Draw the groups culled for this pass (`cull_on_gpu`) with `lighting`,
    /// by material: one indirect draw per group and submesh, for every
    /// block of every chunk in it.
    pub fn draw_merged(view_projection: &Matrix4<f32>, lighting: &Lighting) {
        let pass = current_pass();
        let groups = MERGED.with(|m| {
            let mut m = m.borrow_mut();
            if m.pass != pass {
                return Vec::new();
            }
            std::mem::take(&mut m.groups)
        });
        if groups.is_empty() {
            return;
        }
        let depth_only = depth_pass::is_active();
        let pipeline = if depth_only { Pipeline::InstancedDepth } else { Pipeline::Instanced };
        let shadow_pass = !crate::core::renderer::hdr::draws_to_view()
            && !crate::core::renderer::ssao::in_depth_pass();
        let desc = instanced_desc(merged_instance_layout());
        let prepassed = !depth_only && gfx::pass_overrides().depth_less_equal;
        let equal_desc = equal_of(&desc);
        // (material key, group, submesh), drawn by material.
        let mut items: Vec<(usize, usize, usize)> = Vec::new();
        for (index, group) in groups.iter().enumerate() {
            let kind = &group.model.variants[group.variant];
            for (submesh, sub) in kind.lods[group.tier].submeshes.iter().enumerate() {
                let key = kind.model.material(sub.material_index).map_or(0, |m| m as *const Material as usize);
                items.push((key, index, submesh));
            }
        }
        items.sort_by_key(|item| item.0);
        let mut setup: Option<ProgramSetup> = None;
        // (material key, group look) set up last.
        let mut bound: Option<(usize, Look)> = None;
        for &(key, index, submesh) in &items {
            let group = &groups[index];
            let kind = &group.model.variants[group.variant];
            let sub = &kind.lods[group.tier].submeshes[submesh];
            let fallback;
            let material = match kind.model.material(sub.material_index) {
                Some(material) => material,
                None => {
                    fallback = Material::standard();
                    &fallback
                }
            };
            if depth_only && shadow_pass && !material.shadows {
                continue;
            }
            if key == 0 || bound != Some((key, group.look)) {
                let (shader, desc) = if prepassed && material.is_cutout() {
                    (material.program(Pipeline::InstancedPrepassed), &equal_desc)
                } else {
                    (material.program(pipeline), &desc)
                };
                let setup = setup.get_or_insert(ProgramSetup {
                    view_projection,
                    parent: Matrix4::from_scale(1.0),
                    frame: Frame::UNIT,
                    look: group.look,
                    eye: lighting.camera_position,
                    depth_only,
                    in_pass: true,
                    lighting,
                    merged: true,
                    current: None,
                });
                if setup.look != group.look {
                    setup.look = group.look;
                    setup.current = None;
                }
                setup.use_program(&shader, desc);
                material.bind(&shader);
                bound = Some((key, group.look));
            }
            sub.bind();
            if !cull::bind(pass, 1) || !cull::draw(pass, group.first_command + submesh as u32) {
                return;
            }
        }
    }

}

