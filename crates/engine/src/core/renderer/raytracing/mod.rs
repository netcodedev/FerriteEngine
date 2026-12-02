//! Ray traced sun shadows (graphics setting `shadows.raytraced`, Vulkan
//! with ray queries only).
//!
//! Each frame, instead of the shadow cascades:
//!
//! 1. **Collect** (`begin_collect` … `end_collect`): the scene's entities
//!    are drawn once more with a view from above around the camera, as in
//!    a depth pass, into a 1×1 target. Models, terrain chunks and scatter
//!    instances do not draw then but hand their meshes over (`add_mesh`,
//!    `add_instances`): each mesh gets a bottom level acceleration
//!    structure once (kept while it is used, `BlasCache`), and each placed
//!    mesh an instance in this frame's top level structure.
//! 2. **Trace** (`RayTracedShadows::trace`, after the depth prepass): one
//!    ray per pixel from the visible surface toward a random point on the
//!    sun's disc. Cut-out materials (leaves) let part of the light through
//!    instead of being tested against their texture.
//! 3. **Denoise**: the result is blended into the frames before
//!    (reprojected with the camera, dropped where the history showed
//!    another surface), then blurred a little where the depth agrees.
//! 4. The lit shaders read the result per pixel (`sunShadow` in
//!    `pbr/lighting.glsl`) instead of the cascades.
//!
//! The lamps' shadows (`shadows.raytraced_lights`) are traced through the
//! same collected scene, with ReSTIR choosing the lamp each pixel's ray
//! goes to (`lamps`), and so is the ambient occlusion instead of SSAO
//! (`effects.raytraced_ao`, `ao`).

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};

use cgmath::{InnerSpace, Matrix4, Point3, SquareMatrix, Vector3};

mod ao;
mod denoise;
mod gpu_instances;
mod ground;
mod lamps;
mod skin;

use super::{shader::Shader, taa, texture::Texture};
pub use ground::{baking_ground, GroundMapPlaces};
pub use gpu_instances::PackedRun;
pub use skin::{source_vertex as skin_source_vertex, SOURCE_WORDS as SKIN_SOURCE_WORDS};
pub use lamps::RT_LIGHT_SHADOW_UNIT;
use crate::core::gfx::{
    self,
    fx::FxHashMap,
    BlasGeometry, Format, SamplerDesc, TextureDesc, TextureKind, TlasInstance,
};

/// Texture unit the lit shaders read the shadows from.
pub const RT_SHADOW_UNIT: u32 = 25;

/// The extensions a pass that traces rays needs, after `#version`.
const RAY_EXTENSIONS: &str = "#extension GL_EXT_ray_query : require
#extension GL_EXT_buffer_reference : require
#extension GL_EXT_buffer_reference_uvec2 : require
";

/// A fragment shader of a fullscreen pass over the camera's view: the
/// surface helpers (`surface.glsl`), then with `rays` the ray helpers
/// (`rays.glsl`), with `lamps` the scene's lights and the lamp reservoirs
/// (`pbr/lights.glsl`, `lamps.glsl`), then `body`.
fn pass_source(rays: bool, lamps: bool, body: &str) -> String {
    let mut source = String::from("#version 460 core\n");
    if rays {
        source.push_str(RAY_EXTENSIONS);
    }
    source.push_str(include_str!("surface.glsl"));
    if rays {
        source.push_str(include_str!("rays.glsl"));
    }
    if lamps {
        source.push_str(super::pbr::LIGHTS_GLSL);
        source.push_str(include_str!("lamps.glsl"));
    }
    source.push_str(body);
    source
}
/// Slot of the scene's top level structure in the trace program.
const SCENE_SLOT: u32 = 0;
/// Frames a bottom level structure is kept without being used.
const KEEP_FRAMES: u64 = 120;
/// Instance masks: opaque meshes, and cut-outs (leaves).
pub const MASK_OPAQUE: u8 = 1;
pub const MASK_CUTOUT: u8 = 2;
/// The far ground (`Look::far`): reflections only. It lies a few metres
/// under the chunks' ground and coarser; shadow and occlusion rays from a
/// valley or a tunnel would meet it.
pub const MASK_FAR: u8 = 4;
/// Share of the light a cut-out stops whose texture the rays cannot test
/// (none found, not loaded yet, or the atlas full): about the share of a
/// leaf card that is leaf.
const CUTOUT_COVERAGE: f32 = 0.55;
/// The cut-out textures the rays test against: their opacity, one layer
/// each of an array this big.
const ATLAS_SIZE: u32 = 256;
const ATLAS_LAYERS: u32 = 64;
/// The colour textures reflections look up: one layer each of an array
/// this big (sRGB, RGBA8).
const ALBEDO_LAYERS: u32 = 128;
/// Texture units and buffer slot of the atlases and the surface records
/// in the passes that trace rays.
const ATLAS_UNIT: u32 = 1;
const ALBEDO_UNIT: u32 = 3;
const RECORD_SLOT: u32 = 5;
/// Units the atlases are bound to for the lit shaders, which trace
/// reflections (`pbr/lighting.glsl`): past every other unit.
pub const LIT_ATLAS_UNIT: u32 = 27;
pub const LIT_ALBEDO_UNIT: u32 = 28;
/// The ground's colour from above (`ground`): units in the passes that
/// trace rays, and for the lit shaders.
const GROUND_NEAR_UNIT: u32 = 6;
const GROUND_FAR_UNIT: u32 = 7;
const GROUND_HORIZON_UNIT: u32 = 4;
pub const LIT_GROUND_NEAR_UNIT: u32 = 29;
pub const LIT_GROUND_FAR_UNIT: u32 = 30;
pub const LIT_GROUND_HORIZON_UNIT: u32 = 31;
/// An instance's custom index without a surface record.
const NO_RECORD: u32 = 0xFF_FFFF;
/// A record field without a value (no layer, no offset).
const NONE: u32 = u32::MAX;
/// Angular radius of the sun's disc (radians), the real one: shadows
/// soften with the distance to what casts them, as they do outside.
const SUN_RADIUS: f32 = 0.0047;
/// How far rays look for something in the way (metres).
const MAX_DISTANCE: f32 = 4000.0;
/// Share of this frame in the denoised result where the history is fine.
const CURRENT_WEIGHT: f32 = 0.2;

thread_local! {
    static COLLECTING: Cell<bool> = const { Cell::new(false) };
    static FRAME: Cell<u64> = const { Cell::new(0) };
    static INSTANCES: RefCell<Vec<TlasInstance>> = const { RefCell::new(Vec::new()) };
    static CACHE: RefCell<BlasCache> = RefCell::new(BlasCache::default());
    static SURFACES: RefCell<Surfaces> = RefCell::new(Surfaces::default());
    static ATLAS: RefCell<Option<Atlas>> = const { RefCell::new(None) };
    static ALBEDO_ATLAS: RefCell<Option<Atlas>> = const { RefCell::new(None) };
    static SKINNED: RefCell<HashMap<(u64, usize), Skinned>> = RefCell::new(HashMap::new());
    /// The last posed structure of each skinned mesh (by its model and
    /// index), and the frame it was made in: far ones reuse it a while.
    static LAST_POSED: RefCell<HashMap<(usize, usize), ((u64, usize), u64)>> = RefCell::new(HashMap::new());
    /// Where the scene is collected around (`collect_view`).
    static COLLECT_EYE: Cell<Option<Point3<f32>>> = const { Cell::new(None) };
}

/// How often a skinned mesh gets a newly posed structure, by how far it
/// is from where the scene is collected: every frame up close, every
/// third frame to 20 m, every sixth beyond (in between the last one,
/// moved along: a pose a few frames old in a shadow is not seen, posing
/// a crowd on the CPU every frame is).
fn skinned_every(distance: f32) -> u64 {
    if distance < 8.0 {
        1
    } else if distance < 20.0 {
        3
    } else {
        6
    }
}

/// A skinned mesh in one pose: its posed positions and the structure
/// built from them.
struct Skinned {
    _positions: gfx::Buffer,
    blas: gfx::Blas,
    /// What the structure was built from (its record's buffers).
    geometry: BlasGeometry,
    used: u64,
}

/// Frames a skinned mesh's structure is kept after its pose was last
/// seen (a pose that changed is not seen again).
const KEEP_SKINNED_FRAMES: u64 = 2;

/// A cut-out mesh's opacity texture, which rays test its triangles
/// against (alpha testing, as the drawn leaves are cut out).
pub struct Cutout<'a> {
    pub texture: &'a Texture,
    /// The texture's channel the opacity is in (0 to 3).
    pub channel: u32,
    /// Opacity below which the surface is cut away.
    pub cutoff: f32,
    /// Where in each vertex its UV (two `f32`) starts, in bytes.
    pub uv_offset: u32,
    /// How the material sways in the wind (strength, flutter, bend
    /// height, as `Material::wind_sway`), times the draw's wind scale; all
    /// 0 unless the shadows follow the wind (`shadows.raytraced_wind`).
    pub wind: [f32; 3],
}

impl<'a> Cutout<'a> {
    /// What rays test `material` against, for vertices with their UV at
    /// byte `uv_offset`; `None` for an opaque material or one whose
    /// opacity comes from no texture.
    pub fn of(material: &'a crate::core::material::Material, uv_offset: u32) -> Option<Self> {
        let crate::core::material::AlphaMode::Cutout(cutoff) = material.alpha else {
            return None;
        };
        let (texture, channel) = material.opacity_texture()?;
        let wind = if crate::core::graphics::engine().ray_traced_wind {
            material.wind_sway().unwrap_or_default()
        } else {
            [0.0; 3]
        };
        Some(Cutout {
            texture,
            channel,
            cutoff,
            uv_offset,
            wind,
        })
    }

    /// With the wind scaled by `scale` (a scatter output's wind; models
    /// placed as entities sway at 1).
    pub fn wind_scaled(mut self, scale: f32) -> Self {
        self.wind[0] *= scale;
        self.wind[1] *= scale;
        self
    }
}

/// How rays see a material.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RayVisibility {
    /// Not at all: cut away whole, as drawn.
    Hidden,
    /// Whole.
    Opaque,
    /// Tested against its opacity texture (leaves).
    Tested,
}

/// How rays see `material`, as it is drawn: opaque materials whole; a
/// cut-out with an opacity texture tested against it; a cut-out without
/// one by its colour's alpha, which is the opacity everywhere then (the
/// pickup's glass, alpha 0.35 under the cut-off 0.5: cut away, so rays
/// pass it; its paint, alpha 1: whole). Before, all of those let a share
/// of the light through like leaves still loading, and the shadow under
/// the pickup looked as if cast by something half transparent.
pub fn ray_visibility(material: &crate::core::material::Material) -> RayVisibility {
    use crate::core::material::AlphaMode;
    match material.alpha {
        AlphaMode::Opaque => RayVisibility::Opaque,
        AlphaMode::Cutout(_) if material.opacity_texture().is_some() => RayVisibility::Tested,
        AlphaMode::Cutout(cutoff) => {
            let alpha = material.number_at(material.graph().look_params.base_color).map_or(1.0, |c| c[3]);
            if alpha >= cutoff {
                RayVisibility::Opaque
            } else {
                RayVisibility::Hidden
            }
        }
    }
}

/// What a mesh looks like where a reflection ray meets it: its colour
/// (a texture and a factor, or the vertices' own colour for the ground),
/// and the light it gives off.
#[derive(Clone, Copy)]
pub struct Look<'a> {
    /// The colour texture, looked up at the hit's UV.
    pub albedo: Option<&'a Texture>,
    /// Linear colour the texture is multiplied by (the colour alone
    /// without a texture).
    pub base_color: [f32; 4],
    /// Light given off (linear, times its strength).
    pub emissive: [f32; 3],
    /// UV scale (xy) and offset (zw) the material applies.
    pub uv_transform: [f32; 4],
    /// Where in each vertex its UV starts, in bytes.
    pub uv_offset: Option<u32>,
    /// The ground: where in each vertex its colour (three `f32`, display
    /// space) starts, in bytes.
    pub color_offset: Option<u32>,
    /// The far ground (the horizon): met by reflections only (`MASK_FAR`),
    /// and only beyond the chunks (`set_far_hole`).
    pub far: bool,
}

impl<'a> Look<'a> {
    /// Plain light grey (no material known).
    pub const PLAIN: Look<'static> = Look {
        albedo: None,
        base_color: [0.6, 0.6, 0.6, 1.0],
        emissive: [0.0; 3],
        uv_transform: [1.0, 1.0, 0.0, 0.0],
        uv_offset: None,
        color_offset: None,
        far: false,
    };

    /// The look of `material` (Standard PBR's parameters by name; other
    /// graphs with the same names alike), its UV at byte `uv_offset` of
    /// each vertex (`None`: the colour alone).
    pub fn of(material: Option<&'a crate::core::material::Material>, uv_offset: Option<u32>) -> Self {
        let Some(material) = material else {
            return Look { uv_offset, ..Look::PLAIN };
        };
        // By the indices the graph worked out once (no lookups by name
        // for every collected mesh).
        let at = material.graph().look_params;
        let base_color = material.number_at(at.base_color).unwrap_or([1.0; 4]);
        let strength = material.number_at(at.emissive_strength).map_or(1.0, |v| v[0]);
        let emissive = material.number_at(at.emissive).map_or([0.0; 3], |e| [e[0] * strength, e[1] * strength, e[2] * strength]);
        let scale = material.number_at(at.uv_scale).unwrap_or([1.0; 4]);
        let offset = material.number_at(at.uv_offset).unwrap_or([0.0; 4]);
        let albedo = material.texture_at(at.base_color_map);
        // A texture the rays cannot place (no UV): about its average.
        let base_color = match (albedo, uv_offset) {
            (Some(_), None) => base_color.map(|c| c * 0.5),
            _ => base_color,
        };
        Look {
            albedo: albedo.filter(|_| uv_offset.is_some()),
            base_color,
            emissive,
            uv_transform: [scale[0], scale[1], offset[0], offset[1]],
            uv_offset,
            color_offset: None,
            far: false,
        }
    }

    /// The ground: its colour comes from the maps drawn from above
    /// (`ground`), past them from its vertices' colour at byte
    /// `color_offset`.
    pub fn ground(color_offset: u32) -> Look<'static> {
        Look { base_color: [1.0; 4], color_offset: Some(color_offset), ..Look::PLAIN }
    }

    /// The far ground beyond the chunks (the horizon), coloured as
    /// `ground`; its geometry must be tested (`BlasGeometry::opaque`
    /// false), so the rays can leave it out where the chunks are.
    pub fn far_ground(color_offset: u32) -> Look<'static> {
        Look { far: true, ..Look::ground(color_offset) }
    }
}

/// One surface record for the shaders (`Surface` in `rays.glsl`): vertex
/// and index buffer addresses, vertex stride and UV offset in words,
/// opacity atlas layer, cut-off, whether indexed, the wind's strength,
/// flutter and bend height, the ground colour's offset in words, albedo
/// atlas layer, base colour (4), emission (3), UV scale and offset (4), a
/// word of padding (std430 aligns the struct to its `uvec2`s).
type SurfaceRecord = [u32; 26];

/// The surfaces of the frame being collected, and the atlas layers given
/// to textures.
struct Surfaces {
    records: Vec<SurfaceRecord>,
    by_key: FxHashMap<SurfaceRecord, u32>,
    /// Which layer of the opacity atlas holds which texture. Like the
    /// atlases, shared by every scene: a scene made later (the editor's
    /// after play mode) finds the layers drawn already.
    layers: AtlasLayers,
    /// Layers given out but not drawn yet: the texture and its channel.
    pending: Vec<(Texture, u32, u32)>,
    /// The same for the albedo atlas.
    albedo_layers: AtlasLayers,
    albedo_pending: Vec<(Texture, u32)>,
}

/// The layers of an atlas given to textures (raw id and channel), with
/// the frame each was last used in. When all are given out, the one unused
/// the longest (`KEEP_FRAMES` at least) goes to the next texture.
struct AtlasLayers {
    by_texture: FxHashMap<(gfx::RawId, u32), (u32, u64)>,
    capacity: u32,
}

impl Default for Surfaces {
    fn default() -> Self {
        Self {
            records: Vec::new(),
            by_key: FxHashMap::default(),
            layers: AtlasLayers::default(),
            pending: Vec::new(),
            albedo_layers: AtlasLayers::with_capacity(ALBEDO_LAYERS),
            albedo_pending: Vec::new(),
        }
    }
}

impl Default for AtlasLayers {
    fn default() -> Self {
        Self { by_texture: FxHashMap::default(), capacity: ATLAS_LAYERS }
    }
}

impl AtlasLayers {
    fn with_capacity(capacity: u32) -> Self {
        Self { by_texture: FxHashMap::default(), capacity }
    }

    /// The layer of `key` in `frame`, and whether it was just given (its
    /// texture still to be drawn); `None` when every layer is in use.
    fn layer(&mut self, key: (gfx::RawId, u32), frame: u64) -> Option<(u32, bool)> {
        if let Some((layer, used)) = self.by_texture.get_mut(&key) {
            *used = frame;
            return Some((*layer, false));
        }
        let layer = if (self.by_texture.len() as u32) < self.capacity {
            // Layers are given in order and only taken back to be given
            // again, so the next one is free.
            self.by_texture.len() as u32
        } else {
            let (&oldest, &(layer, used)) = self
                .by_texture
                .iter()
                .min_by_key(|(_, (_, used))| *used)?;
            if frame.saturating_sub(used) <= KEEP_FRAMES {
                return None;
            }
            self.by_texture.remove(&oldest);
            layer
        };
        self.by_texture.insert(key, (layer, frame));
        Some((layer, true))
    }
}

impl Surfaces {
    /// The record index for `geometry` cut out by `cutout` and looking
    /// like `look`, `NO_RECORD` when the rays cannot read its buffers.
    fn record(&mut self, geometry: &BlasGeometry, cutout: Option<&Cutout>, look: &Look) -> u32 {
        let Some(template) = RecordTemplate::new(geometry, cutout, look) else {
            return NO_RECORD;
        };
        let opacity = template.opacity.then(|| cutout.map(|c| (c.texture, c.channel, c.cutoff, c.wind))).flatten();
        let albedo = template.albedo.then_some(look.albedo).flatten();
        self.finish(&template.record, opacity, albedo)
    }

    /// The record index of `record` (a `RecordTemplate`'s) with the atlas
    /// layers of its `opacity` texture (channel, cut-off, wind) and its
    /// `albedo` texture filled in for this frame.
    fn finish(
        &mut self,
        record: &SurfaceRecord,
        opacity: Option<(&Texture, u32, f32, [f32; 3])>,
        albedo: Option<&Texture>,
    ) -> u32 {
        self.finish_as(record, opacity, albedo, true)
    }

    /// `finish`; `shared`: an identical record given before this frame is
    /// reused (meshes drawn as many instances), else the record is added
    /// as it is (a prepared mesh, whose own record is unique to it: no
    /// hashing of a hundred bytes per mesh per frame).
    fn finish_as(
        &mut self,
        record: &SurfaceRecord,
        opacity: Option<(&Texture, u32, f32, [f32; 3])>,
        albedo: Option<&Texture>,
        shared: bool,
    ) -> u32 {
        let frame = FRAME.with(Cell::get);
        let mut record = *record;
        // The opacity texture's layer, when the rays can test it (else the
        // cut-out lets a share of the light through).
        if let Some((texture, channel, cutoff, wind)) = opacity {
            let raw = texture.raw();
            if raw != 0 {
                if let Some((layer, new)) = self.layers.layer((raw, channel), frame) {
                    if new {
                        self.pending.push((texture.share(), channel, layer));
                    }
                    record[6] = layer;
                    record[7] = cutoff.to_bits();
                    record[9] = wind[0].to_bits();
                    record[10] = wind[1].to_bits();
                    record[11] = wind[2].to_bits();
                }
            }
        }
        if let Some(texture) = albedo {
            let raw = texture.raw();
            if raw != 0 {
                if let Some((layer, new)) = self.albedo_layers.layer((raw, 0), frame) {
                    if new {
                        self.albedo_pending.push((texture.share(), layer));
                    }
                    record[13] = layer;
                }
            }
        }
        if shared {
            if let Some(&index) = self.by_key.get(&record) {
                return index;
            }
        }
        let index = self.records.len() as u32;
        if index >= NO_RECORD {
            return NO_RECORD;
        }
        self.records.push(record);
        if shared {
            self.by_key.insert(record, index);
        }
        index
    }
}

/// A surface record without its atlas layers (`Surfaces::finish` adds
/// them each frame): what a mesh's record is made of that stays while
/// its buffers and material do.
struct RecordTemplate {
    record: SurfaceRecord,
    /// Whether the cut-out's opacity texture is tested (its layer to fill).
    opacity: bool,
    /// Whether the look's albedo texture is read (its layer to fill).
    albedo: bool,
}

impl RecordTemplate {
    /// `None` when the rays cannot read the geometry's buffers.
    fn new(geometry: &BlasGeometry, cutout: Option<&Cutout>, look: &Look) -> Option<Self> {
        let vertices = gfx::buffer_address(geometry.vertices);
        let indices = geometry.indices.map_or(0, gfx::buffer_address);
        if vertices == 0 || (geometry.indices.is_some() && indices == 0) {
            return None;
        }
        let mut uv = look.uv_offset;
        let mut opacity = false;
        if let Some(cutout) = cutout.filter(|_| !geometry.opaque) {
            uv = Some(cutout.uv_offset);
            // (Whether the texture is there yet is asked each frame.)
            opacity = true;
        }
        let albedo = look.albedo.is_some() && look.uv_offset.is_some();
        let f = f32::to_bits;
        let [r, g, b, a] = look.base_color;
        let [er, eg, eb] = look.emissive;
        let [su, sv, ou, ov] = look.uv_transform;
        let record: SurfaceRecord = [
            vertices as u32,
            (vertices >> 32) as u32,
            indices as u32,
            (indices >> 32) as u32,
            geometry.stride / 4,
            uv.map_or(NONE, |o| o / 4),
            NONE,
            f(0.0),
            geometry.indices.is_some() as u32,
            f(0.0),
            f(0.0),
            f(0.0),
            look.color_offset.map_or(NONE, |o| o / 4),
            NONE,
            f(r),
            f(g),
            f(b),
            f(a),
            f(er),
            f(eg),
            f(eb),
            f(su),
            f(sv),
            f(ou),
            f(ov),
            look.far as u32,
        ];
        Some(RecordTemplate { record, opacity, albedo })
    }
}

/// A static mesh's part of the ray traced scene, worked out once and kept
/// by its owner (a model) while its buffers and material stay: added each
/// frame with `add_prepared` without looking anything up again.
pub struct PreparedMesh {
    /// Held: the cache keeps a structure someone holds (see `sweep`).
    blas: Rc<gfx::Blas>,
    mask: u8,
    /// `None` when the rays cannot read its buffers (no record).
    template: Option<SurfaceRecord>,
    opacity: Option<(Texture, u32, f32, [f32; 3])>,
    albedo: Option<Texture>,
    /// The frame it was last added in and its record's index then (a mesh
    /// placed several times in a frame shares one record).
    added: Cell<(u64, u32)>,
}

/// `geometry` looking like `look` (cut out by `cutout`), prepared to be
/// added frame after frame (`add_prepared`). `None` while not collecting,
/// for fewer than three elements, or without a structure.
pub fn prepare_mesh(geometry: BlasGeometry, cutout: Option<Cutout>, look: &Look) -> Option<PreparedMesh> {
    if !collecting() || geometry.count < 3 {
        return None;
    }
    let frame = FRAME.with(Cell::get);
    let blas = CACHE.with(|c| c.borrow_mut().get_shared(&geometry, frame))?;
    let mask = if look.far { MASK_FAR } else { mask(geometry.opaque) };
    let template = RecordTemplate::new(&geometry, cutout.as_ref(), look);
    let opacity = match (&template, &cutout) {
        (Some(t), Some(c)) if t.opacity => Some((c.texture.share(), c.channel, c.cutoff, c.wind)),
        _ => None,
    };
    let albedo = match (&template, look.albedo) {
        (Some(t), Some(texture)) if t.albedo => Some(texture.share()),
        _ => None,
    };
    Some(PreparedMesh { blas, mask, template: template.map(|t| t.record), opacity, albedo, added: Cell::new((0, NO_RECORD)) })
}

/// A prepared mesh placed at `transform` in this frame's scene.
pub fn add_prepared(mesh: &PreparedMesh, transform: &Matrix4<f32>) {
    if !collecting() {
        return;
    }
    let frame = FRAME.with(Cell::get);
    let custom = match (&mesh.template, mesh.added.get()) {
        (Some(_), (at, index)) if at == frame => index,
        (Some(record), _) => {
            let index = SURFACES.with(|c| {
                c.borrow_mut().finish_as(
                    record,
                    mesh.opacity.as_ref().map(|(t, channel, cutoff, wind)| (t, *channel, *cutoff, *wind)),
                    mesh.albedo.as_ref(),
                    false,
                )
            });
            mesh.added.set((frame, index));
            index
        }
        (None, _) => NO_RECORD,
    };
    let columns: [[f32; 4]; 4] = (*transform).into();
    INSTANCES.with(|instances| {
        instances.borrow_mut().push(TlasInstance {
            transform: TlasInstance::rows(&columns),
            blas: mesh.blas.raw(),
            mask: mesh.mask,
            custom,
        })
    });
}

/// Bottom level structures by the mesh they were built from (hashed
/// with Fx: thousands are looked up every frame).
#[derive(Default)]
struct BlasCache {
    built: FxHashMap<BlasGeometry, (Rc<gfx::Blas>, u64)>,
}

impl BlasCache {
    fn get(&mut self, geometry: &BlasGeometry, frame: u64) -> Option<gfx::RawId> {
        if let Some((blas, used)) = self.built.get_mut(geometry) {
            *used = frame;
            return Some(blas.raw());
        }
        let blas = gfx::Blas::new(std::slice::from_ref(geometry))?;
        let raw = blas.raw();
        self.built.insert(*geometry, (Rc::new(blas), frame));
        Some(raw)
    }

    /// The structure of `geometry` to hold on to (see `PreparedMesh`).
    fn get_shared(&mut self, geometry: &BlasGeometry, frame: u64) -> Option<Rc<gfx::Blas>> {
        self.get(geometry, frame)?;
        self.built.get(geometry).map(|(blas, _)| blas.clone())
    }

    /// Drop what was not used for a while (its mesh is likely gone; buffer
    /// ids are never reused, so a mesh made later builds its own), unless
    /// a prepared mesh holds it (it is used without being looked up).
    fn sweep(&mut self, frame: u64) {
        self.built
            .retain(|_, (blas, used)| frame.saturating_sub(*used) <= KEEP_FRAMES || Rc::strong_count(blas) > 1);
    }

    fn len(&self) -> usize {
        self.built.len()
    }
}

/// Whether meshes are being collected for ray tracing now: the drawing
/// code hands them over (`add_mesh`, `add_instances`) instead of drawing.
pub fn collecting() -> bool {
    COLLECTING.with(Cell::get)
}

/// Start collecting this frame's instances.
pub fn begin_collect() {
    FRAME.with(|f| f.set(f.get() + 1));
    INSTANCES.with(|i| i.borrow_mut().clear());
    gpu_instances::clear();
    SURFACES.with(|c| {
        let mut c = c.borrow_mut();
        c.records.clear();
        c.by_key.clear();
    });
    COLLECTING.with(|c| c.set(true));
}

/// Stop collecting; the instances collected.
pub fn end_collect() -> Vec<TlasInstance> {
    COLLECTING.with(|c| c.set(false));
    let frame = FRAME.with(Cell::get);
    CACHE.with(|c| c.borrow_mut().sweep(frame));
    SKINNED.with(|s| s.borrow_mut().retain(|_, skinned| frame - skinned.used <= KEEP_SKINNED_FRAMES));
    skin::sweep(frame, KEEP_FRAMES);
    INSTANCES.with(|i| std::mem::take(&mut *i.borrow_mut()))
}

/// Bottom level structures kept now (statistics).
/// The structures kept between frames (their GPU memory is in the
/// allocator's rows), and this frame's lists.
pub fn memory_report(report: &mut crate::core::memory::Report) {
    use crate::core::memory::vec_bytes;
    report.add("rays", "mesh structures cached (BLAS)", cached_meshes(), 0);
    report.add("rays", "skinned meshes posed", SKINNED.with(|s| s.borrow().len()), 0);
    report.add("rays", "skinned meshes posed on the GPU", skin::count(), 0);
    report.add("rays", "instances this frame", INSTANCES.with(|i| i.borrow().len()), INSTANCES.with(|i| vec_bytes(&i.borrow())));
    report.add("rays", "scatter instances written on the GPU", gpu_instances::count(), 0);
}

pub fn cached_meshes() -> usize {
    CACHE.with(|c| c.borrow().len())
}

fn mask(opaque: bool) -> u8 {
    if opaque {
        MASK_OPAQUE
    } else {
        MASK_CUTOUT
    }
}

/// A mesh placed at `transform` (object to world), looking like `look`;
/// `cutout` for a mesh that is not opaque.
pub fn add_mesh(geometry: BlasGeometry, cutout: Option<Cutout>, look: &Look, transform: &Matrix4<f32>) {
    add_instances(geometry, cutout, look, std::iter::once(*transform));
}

/// A mesh placed at each of `transforms`.
pub fn add_instances(
    geometry: BlasGeometry,
    cutout: Option<Cutout>,
    look: &Look,
    transforms: impl IntoIterator<Item = Matrix4<f32>>,
) {
    if !collecting() || geometry.count < 3 {
        return;
    }
    let frame = FRAME.with(Cell::get);
    let Some(blas) = CACHE.with(|c| c.borrow_mut().get(&geometry, frame)) else {
        return;
    };
    let mask = if look.far { MASK_FAR } else { mask(geometry.opaque) };
    let custom = SURFACES.with(|c| c.borrow_mut().record(&geometry, cutout.as_ref(), look));
    INSTANCES.with(|instances| {
        let mut instances = instances.borrow_mut();
        for transform in transforms {
            let columns: [[f32; 4]; 4] = transform.into();
            instances.push(TlasInstance {
                transform: TlasInstance::rows(&columns),
                blas,
                mask,
                custom,
            });
        }
    });
}

/// A mesh placed at each instance of `runs` (packed scatter instances in
/// the scatter pool): their records are written on the GPU where it can
/// (see `gpu_instances`), else the instances go as `transforms` gives them,
/// as `add_instances` takes them.
pub fn add_packed_runs<I: IntoIterator<Item = Matrix4<f32>>>(
    geometry: BlasGeometry,
    cutout: Option<Cutout>,
    look: &Look,
    runs: &[PackedRun],
    transforms: impl FnOnce() -> I,
) {
    if !collecting() || geometry.count < 3 {
        return;
    }
    if !gpu_instances::available() {
        add_instances(geometry, cutout, look, transforms());
        return;
    }
    let frame = FRAME.with(Cell::get);
    let Some(blas) = CACHE.with(|c| c.borrow_mut().get(&geometry, frame)) else {
        return;
    };
    let mask = if look.far { MASK_FAR } else { mask(geometry.opaque) };
    let custom = SURFACES.with(|c| c.borrow_mut().record(&geometry, cutout.as_ref(), look));
    for run in runs {
        gpu_instances::add(*run, blas, mask, custom);
    }
}

/// A skinned mesh placed at `transform`, in the pose `key` names (a
/// model's pose revision and the mesh's index): `positions` (posed, in
/// the model's space) are asked for only when that pose has no structure
/// yet. `indices` and `count` as for `BlasGeometry`. Cut-outs on skinned
/// meshes (hair) let a share of the light through. Reflections see them
/// in `look`'s colour (the posed vertices have no UV).
pub fn add_skinned(
    key: (u64, usize),
    owner: usize,
    positions: impl FnOnce() -> Vec<[f32; 3]>,
    indices: Option<gfx::RawId>,
    count: u32,
    opaque: bool,
    look: &Look,
    transform: &Matrix4<f32>,
) {
    if !collecting() || count < 3 {
        return;
    }
    let frame = FRAME.with(Cell::get);
    // Further away: the last pose for a few frames.
    let every = COLLECT_EYE.with(Cell::get).map_or(1, |eye| {
        let at = Point3::new(transform.w.x, transform.w.y, transform.w.z);
        skinned_every((at - eye).magnitude())
    });
    let stable = (owner, key.1);
    let mut key = key;
    if every > 1 {
        if let Some((last, made)) = LAST_POSED.with(|l| l.borrow().get(&stable).copied()) {
            if frame.saturating_sub(made) < every && SKINNED.with(|s| s.borrow().contains_key(&last)) {
                key = last;
            }
        }
    }
    let blas = SKINNED.with(|skinned| {
        let mut skinned = skinned.borrow_mut();
        if let Some(entry) = skinned.get_mut(&key) {
            entry.used = frame;
            return Some(entry.blas.raw());
        }

        let positions = positions();
        if positions.is_empty() {
            return None;
        }
        let buffer = gfx::Buffer::from_slice(
            gfx::BufferUsage::VERTEX | gfx::BufferUsage::RAY_TRACING_INPUT,
            gfx::BufferMemory::Static,
            &positions,
        );
        let geometry = BlasGeometry {
            vertices: buffer.raw(),
            stride: 12,
            vertex_count: positions.len() as u32,
            indices,
            count,
            opaque,
        };
        let blas = gfx::Blas::new(&[geometry])?;
        let raw = blas.raw();
        skinned.insert(key, Skinned { _positions: buffer, blas, geometry, used: frame });
        LAST_POSED.with(|l| {
            let mut l = l.borrow_mut();
            l.insert(stable, (key, frame));
            // Models gone long ago.
            if frame % 600 == 0 {
                l.retain(|_, (_, made)| frame.saturating_sub(*made) < 600);
            }
        });
        Some(raw)
    });
    let Some(blas) = blas else {
        return;
    };
    let geometry = SKINNED.with(|s| s.borrow().get(&key).map(|s| s.geometry));
    let look = Look { uv_offset: None, albedo: None, ..*look };
    let custom = geometry.map_or(NO_RECORD, |geometry| SURFACES.with(|c| c.borrow_mut().record(&geometry, None, &look)));
    let columns: [[f32; 4]; 4] = (*transform).into();
    INSTANCES.with(|instances| {
        instances.borrow_mut().push(TlasInstance {
            transform: TlasInstance::rows(&columns),
            blas,
            mask: mask(opaque),
            custom,
        })
    });
}

/// Whether skinned meshes are posed on the GPU for the ray traced scene
/// (`add_skinned_on_gpu`); else `add_skinned` takes them.
pub fn skins_on_gpu() -> bool {
    skin::available()
}

/// A skinned mesh placed at `transform`, posed on the GPU (see `skin`):
/// `key` names the mesh (a model's and the mesh's index), `pose` its pose
/// (a model's pose revision); `source` its vertices (see
/// `skin_source_vertex`), asked for only the first time, posed by `bones`
/// (as uploaded for drawing). `indices` and `count` as for `BlasGeometry`.
/// The vertices are posed, and the structure refit, only for a new pose.
#[allow(clippy::too_many_arguments)]
pub fn add_skinned_on_gpu(
    key: (u64, usize),
    pose: u64,
    source: impl FnOnce() -> Vec<[u32; skin::SOURCE_WORDS]>,
    bones: &[Matrix4<f32>],
    indices: Option<gfx::RawId>,
    count: u32,
    opaque: bool,
    look: &Look,
    transform: &Matrix4<f32>,
) {
    if !collecting() || count < 3 {
        return;
    }
    let frame = FRAME.with(Cell::get);
    let Some((blas, geometry)) = skin::posed(key, pose, frame, source, bones, indices, count, opaque) else {
        return;
    };
    let look = Look { uv_offset: None, albedo: None, ..*look };
    let custom = SURFACES.with(|c| c.borrow_mut().record(&geometry, None, &look));
    let columns: [[f32; 4]; 4] = (*transform).into();
    INSTANCES.with(|instances| {
        instances.borrow_mut().push(TlasInstance {
            transform: TlasInstance::rows(&columns),
            blas,
            mask: mask(opaque),
            custom,
        })
    });
}

/// The view the scene is collected with: everything within `radius`
/// metres of `eye` (horizontally), from far below to far above, so the
/// drawing code's culling keeps it all.
pub fn collect_view(eye: Point3<f32>, radius: f32) -> Matrix4<f32> {
    COLLECT_EYE.with(|e| e.set(Some(eye)));
    let above = Point3::new(eye.x, eye.y + 5000.0, eye.z);
    let view = Matrix4::look_at_rh(above, eye, Vector3::unit_z());
    cgmath::ortho(-radius, radius, -radius, radius, 1.0, 10_000.0) * view
}

/// The images of the shadows, as big as the view.
struct Targets {
    width: i32,
    height: i32,
    raw: gfx::Texture,
    raw_target: gfx::RenderTarget,
    /// Denoised over time: light (r), the surface's distance (g, clip w).
    history: [gfx::Texture; 2],
    history_targets: [gfx::RenderTarget; 2],
    filtered: gfx::Texture,
    filtered_target: gfx::RenderTarget,
    /// A 1×1 depth target the collecting pass "draws" into.
    _dummy: gfx::Texture,
    dummy_target: gfx::RenderTarget,
}

impl Targets {
    fn new(width: i32, height: i32) -> Self {
        let (w, h) = (width as u32, height as u32);
        let image = |format| {
            let texture = gfx::Texture::new(TextureDesc::d2(format, w, h));
            let target = gfx::RenderTarget::new(&[texture.attachment(0, None)], None);
            (texture, target)
        };
        // Light and the distance to what is in the way.
        let (raw, raw_target) = image(Format::RG16F);
        let (h0, t0) = image(Format::RG16F);
        let (h1, t1) = image(Format::RG16F);
        let (filtered, filtered_target) = image(Format::R8);
        let dummy = gfx::Texture::new(TextureDesc::d2(Format::Depth24Stencil8, 1, 1));
        let dummy_target = gfx::RenderTarget::new(&[], Some(dummy.attachment(0, None)));
        Self {
            width,
            height,
            raw,
            raw_target,
            history: [h0, h1],
            history_targets: [t0, t1],
            filtered,
            filtered_target,
            _dummy: dummy,
            dummy_target,
        }
    }
}

/// What the trace is given about the view.
pub struct ShadowView {
    /// What the view was drawn with (with TAA's jitter, if any).
    pub view_projection: Matrix4<f32>,
    pub eye: Point3<f32>,
    /// Toward the light that casts the shadows (the sun, or the moon at
    /// night).
    pub to_light: Vector3<f32>,
    /// The opaque scene's depth from the camera (the depth prepass).
    pub depth: gfx::RawId,
    pub width: i32,
    pub height: i32,
}

pub struct RayTracedShadows {
    trace_shader: Shader,
    accumulate_shader: Shader,
    filter_shader: Shader,
    quad: gfx::Buffer,
    tlas: gfx::Tlas,
    targets: Option<Targets>,
    frame: u32,
    newest: usize,
    history_valid: bool,
    /// The view-projection of the frame before.
    previous: Option<Matrix4<f32>>,
    /// Instances in the top level structure last built.
    pub instance_count: usize,
    /// This frame's surface records.
    cutouts: gfx::Buffer,
    /// The surface records as uploaded last (kept for its room).
    record_bytes: Vec<u8>,
    /// The lamps' shadows, made when first traced.
    lamps: Option<lamps::LampShadows>,
    /// The ambient occlusion, made when first traced.
    ao: Option<ao::RayTracedAo>,
    /// The ground's colour from above, for reflections.
    ground: RefCell<Option<ground::GroundMaps>>,
}

/// The fullscreen strip, no depth, no blending.
fn fullscreen() -> gfx::PipelineDesc {
    gfx::PipelineDesc {
        vertex_layouts: gfx::Layouts::of(&[gfx::VertexLayout::packed(
            0,
            gfx::StepMode::Vertex,
            &[gfx::VertexFormat::F32x2],
        )]),
        topology: gfx::Topology::TriangleStrip,
        depth: gfx::DepthState::OFF,
        cull: gfx::Cull::None,
        ..Default::default()
    }
}

/// `view_projection` with the camera at the origin: maps positions
/// relative to `eye`, as the view was drawn (`camera_relative`: the
/// camera's exact matrix). Inverted in f64: NDC to camera-relative
/// positions, which keep their precision kilometres from the origin.
fn inverse_relative(view_projection: &Matrix4<f32>, eye: Point3<f32>) -> Matrix4<f32> {
    let view = crate::core::renderer::camera_relative::relative_to(view_projection, eye);
    let relative: Matrix4<f64> = view.relative.cast().expect("f32 fits f64");
    relative
        .invert()
        .map_or(Matrix4::identity(), |m| m.cast().expect("f64 fits f32"))
}

/// Textures drawn into the layers of an array the rays look them up in
/// (given out by `AtlasLayers`): the cut-outs' opacity, the colours.
/// One each for every scene, as the layers are.
struct Atlas {
    texture: gfx::Texture,
    targets: Vec<Option<gfx::RenderTarget>>,
    shader: Shader,
}

impl Atlas {
    /// The opacity atlas: one channel of each texture (`opacity.glsl`).
    fn opacity() -> Self {
        Self::new(Format::R8, ATLAS_LAYERS, include_str!("opacity.glsl"))
    }

    /// The colour atlas: each texture's colour, sRGB (`albedo.glsl`).
    fn albedo() -> Self {
        Self::new(Format::Srgba8, ALBEDO_LAYERS, include_str!("albedo.glsl"))
    }

    fn new(format: Format, layers: u32, fragment: &str) -> Self {
        Self {
            texture: gfx::Texture::new(TextureDesc {
                kind: TextureKind::D2Array,
                format,
                width: ATLAS_SIZE,
                height: ATLAS_SIZE,
                layers,
                mips: 1,
                samples: 1,
            }),
            targets: (0..layers).map(|_| None).collect(),
            shader: Shader::new(include_str!("../hdr/vertex.glsl"), fragment),
        }
    }

    /// Draw `channel` of `texture` (the opacity atlas; the colour atlas
    /// takes all of it) into `layer`, with the fullscreen strip `quad`.
    fn draw(&mut self, quad: &gfx::Buffer, texture: &Texture, channel: u32, layer: u32) {
        let Some(slot) = self.targets.get_mut(layer as usize) else {
            return;
        };
        let target = slot.get_or_insert_with(|| {
            gfx::RenderTarget::new(&[self.texture.attachment(0, Some(layer))], None)
        });
        gfx::begin_pass(
            target.reference(),
            (ATLAS_SIZE, ATLAS_SIZE),
            gfx::Load::Color([0.0; 4]),
            gfx::Load::Keep,
        );
        let shader = &self.shader;
        gfx::set_pipeline(shader.pipeline(&fullscreen()));
        texture.bind_to(0);
        shader.set_uniform_1i("source", 0);
        shader.set_uniform_1i("channel", channel as i32);
        gfx::set_vertex_buffer(0, quad, 0, 8);
        gfx::draw(0, 4);
        gfx::end_pass();
        gfx::unbind_texture(0, TextureKind::D2);
    }
}

impl RayTracedShadows {
    /// `None` where the device cannot trace rays.
    pub fn new() -> Option<Self> {
        if !gfx::ray_tracing_supported() {
            return None;
        }
        let vertex = include_str!("../hdr/vertex.glsl");
        let vertices: [f32; 8] = [-1.0, -1.0, 1.0, -1.0, -1.0, 1.0, 1.0, 1.0];
        Some(Self {
            trace_shader: Shader::new(vertex, &pass_source(true, false, include_str!("trace.glsl"))),
            accumulate_shader: Shader::new(vertex, include_str!("accumulate.glsl")),
            filter_shader: Shader::new(vertex, include_str!("filter.glsl")),
            quad: gfx::Buffer::from_slice(
                gfx::BufferUsage::VERTEX,
                gfx::BufferMemory::Static,
                &vertices,
            ),
            tlas: gfx::Tlas::new(),
            targets: None,
            frame: 0,
            newest: 0,
            history_valid: false,
            previous: None,
            instance_count: 0,
            record_bytes: Vec::new(),
            cutouts: gfx::Buffer::new(
                gfx::BufferUsage::STORAGE,
                gfx::BufferMemory::Dynamic,
                std::mem::size_of::<SurfaceRecord>(),
            ),
            lamps: None,
            ao: None,
            ground: RefCell::new(None),
        })
    }

    fn draw_quad(&self) {
        gfx::set_vertex_buffer(0, &self.quad, 0, 8);
        gfx::draw(0, 4);
    }

    /// A pass on a 1×1 target for the collecting draw (what does not
    /// collect draws there, harmlessly); end it with `gfx::end_pass`.
    pub fn begin_collect_pass(&mut self) {
        let targets = self.targets.get_or_insert_with(|| Targets::new(1, 1));
        gfx::begin_pass(
            targets.dummy_target.reference(),
            (1, 1),
            gfx::Load::Keep,
            gfx::Load::Depth(1.0),
        );
    }

    /// Build this frame's top level structure from `instances`, with the
    /// cut-outs collected with them.
    pub fn build(&mut self, instances: &[TlasInstance]) {
        self.instance_count = instances.len();
        // The records as bytes, written into a buffer kept from frame to
        // frame (the records' own list keeps its room for the next).
        let mut bytes = std::mem::take(&mut self.record_bytes);
        bytes.clear();
        let (pending, albedo_pending) = SURFACES.with(|c| {
            let mut c = c.borrow_mut();
            let words = c.records.as_flattened();
            if cfg!(target_endian = "little") {
                // SAFETY: u32 has no padding; any byte pattern is a u8.
                bytes.extend_from_slice(unsafe {
                    std::slice::from_raw_parts(words.as_ptr() as *const u8, std::mem::size_of_val(words))
                });
            } else {
                bytes.extend(words.iter().flat_map(|w| w.to_le_bytes()));
            }
            c.records.clear();
            (std::mem::take(&mut c.pending), std::mem::take(&mut c.albedo_pending))
        });
        ATLAS.with(|atlas| {
            let mut atlas = atlas.borrow_mut();
            let atlas = atlas.get_or_insert_with(Atlas::opacity);
            for (texture, channel, layer) in pending {
                atlas.draw(&self.quad, &texture, channel, layer);
            }
        });
        ALBEDO_ATLAS.with(|atlas| {
            let mut atlas = atlas.borrow_mut();
            let atlas = atlas.get_or_insert_with(Atlas::albedo);
            for (texture, layer) in albedo_pending {
                atlas.draw(&self.quad, &texture, 0, layer);
            }
        });
        if bytes.is_empty() {
            // Never empty: a zero-sized storage buffer cannot be bound.
            bytes.resize(std::mem::size_of::<SurfaceRecord>(), 0);
        }
        self.cutouts.replace(&bytes);
        self.record_bytes = bytes;
        self.instance_count += gpu_instances::count();
        if skin::take_refit() {
            self.tlas.mark_stale();
        }
        let tlas = &mut self.tlas;
        gpu_instances::write(|gpu| tlas.build_with(instances, gpu));
    }

    /// Trace and denoise the shadows of `view`, and bind them to
    /// `RT_SHADOW_UNIT` for the shading pass. The pass running before goes
    /// on after (its viewport left to the caller).
    pub fn trace(&mut self, view: &ShadowView) {
        if !self.tlas.is_built() {
            return;
        }
        if self
            .targets
            .as_ref()
            .map_or(true, |t| (t.width, t.height) != (view.width, view.height))
        {
            self.targets = None;
            self.targets = Some(Targets::new(view.width.max(1), view.height.max(1)));
            self.history_valid = false;
        }
        self.frame = self.frame.wrapping_add(1);
        let targets = self.targets.as_ref().expect("just made");
        let size = (targets.width as u32, targets.height as u32);
        let depth_sampler = SamplerDesc::NEAREST_CLAMP;

        // 1. One ray per pixel.
        gfx::begin_pass(
            targets.raw_target.reference(),
            size,
            gfx::Load::Keep,
            gfx::Load::Keep,
        );
        let shader = &self.trace_shader;
        gfx::set_pipeline(shader.pipeline(&fullscreen()));
        bind_surface(shader, view, self.frame);
        self.bind_rays(shader);
        let l = view.to_light.normalize();
        shader.set_uniform_3f("toLight", l.x, l.y, l.z);
        shader.set_uniform_1f("lightRadius", SUN_RADIUS);
        shader.set_uniform_1f("maxDistance", MAX_DISTANCE);
        let [a, b, c] = crate::terrain::chunk::ground_steps_from();
        shader.set_uniform_3f("groundStepsFrom", a, b, c);
        self.draw_quad();
        gfx::end_pass();

        // 2. Into the history.
        let next = 1 - self.newest;
        let previous = self.previous.unwrap_or(view.view_projection);
        gfx::begin_pass(
            targets.history_targets[next].reference(),
            size,
            gfx::Load::Keep,
            gfx::Load::Keep,
        );
        let shader = &self.accumulate_shader;
        gfx::set_pipeline(shader.pipeline(&fullscreen()));
        gfx::bind_texture(0, &targets.raw, &SamplerDesc::NEAREST_CLAMP);
        shader.set_uniform_1i("current", 0);
        gfx::bind_texture(
            1,
            &targets.history[self.newest],
            &SamplerDesc::NEAREST_CLAMP,
        );
        shader.set_uniform_1i("history", 1);
        gfx::bind_raw_texture(2, view.depth, gfx::TextureKind::D2, &depth_sampler);
        shader.set_uniform_1i("sceneDepth", 2);
        shader.set_uniform_mat4(
            "reprojection",
            &taa::reprojection(&view.view_projection, &previous),
        );
        let [x, y, z, w] = taa::inverse_w(&view.view_projection);
        shader.set_uniform_4f("inverseW", x, y, z, w);
        shader.set_uniform_1i("historyValid", self.history_valid as i32);
        shader.set_uniform_1f("currentWeight", CURRENT_WEIGHT);
        self.draw_quad();
        gfx::end_pass();
        self.newest = next;
        self.history_valid = true;
        self.previous = Some(view.view_projection);

        // 3. A little blur where the depth agrees.
        gfx::begin_pass(
            targets.filtered_target.reference(),
            size,
            gfx::Load::Keep,
            gfx::Load::Keep,
        );
        let shader = &self.filter_shader;
        gfx::set_pipeline(shader.pipeline(&fullscreen()));
        gfx::bind_texture(0, &targets.history[next], &SamplerDesc::NEAREST_CLAMP);
        shader.set_uniform_1i("accumulated", 0);
        gfx::bind_texture(1, &targets.raw, &SamplerDesc::NEAREST_CLAMP);
        shader.set_uniform_1i("occluders", 1);
        shader.set_uniform_1f("pixelScale", pixel_scale(&view.view_projection, targets.height));
        shader.set_uniform_1f("lightRadius", SUN_RADIUS);
        self.draw_quad();
        gfx::end_pass();
        for unit in 0..3 {
            gfx::unbind_texture(unit, gfx::TextureKind::D2);
        }
        gfx::bind_texture(
            RT_SHADOW_UNIT,
            &targets.filtered,
            &SamplerDesc::NEAREST_CLAMP,
        );
    }

    /// Bind what `rays.glsl` traces through for `shader` (bound): the top
    /// level structure, the cut-out records and their atlas, the wind.
    fn bind_rays(&self, shader: &Shader) {
        set_ray_uniforms(shader, ATLAS_UNIT, ALBEDO_UNIT, None);
        shader.set_uniform_1i("groundNear", GROUND_NEAR_UNIT as i32);
        shader.set_uniform_1i("groundFar", GROUND_FAR_UNIT as i32);
        shader.set_uniform_1i("groundHorizon", GROUND_HORIZON_UNIT as i32);
        self.bind_scene(ATLAS_UNIT, ALBEDO_UNIT);
    }

    /// Draw the ground's colour from above where due (`ground`), around
    /// `eye`, the far level `radius` metres to each side; `draw` draws the
    /// ground with the matrix it gets. True when anything was drawn.
    pub fn update_ground(&self, eye: Point3<f32>, radius: f32, draw: &dyn Fn(&Matrix4<f32>)) -> bool {
        let mut ground = self.ground.borrow_mut();
        ground.get_or_insert_with(ground::GroundMaps::new).update(eye, radius, draw)
    }

    /// Raw ids of the ground's colour maps (near, far), for debug views.
    pub fn ground_textures(&self) -> Option<[gfx::RawId; 3]> {
        self.ground.borrow().as_ref().map(ground::GroundMaps::textures)
    }

    /// Where the ground's colour maps lie (once both are drawn).
    pub fn ground_places(&self) -> Option<GroundMapPlaces> {
        self.ground.borrow().as_ref().and_then(ground::GroundMaps::places)
    }

    /// Bind the top level structure, the surface records and the atlases
    /// (to `atlas_unit` and `albedo_unit`): what `rays.glsl` reads.
    fn bind_scene(&self, atlas_unit: u32, albedo_unit: u32) {
        // The ground maps, made here at the latest: `rays.glsl` declares
        // them, so every program that traces has them bound.
        let units = if atlas_unit == LIT_ATLAS_UNIT {
            [LIT_GROUND_NEAR_UNIT, LIT_GROUND_FAR_UNIT, LIT_GROUND_HORIZON_UNIT]
        } else {
            [GROUND_NEAR_UNIT, GROUND_FAR_UNIT, GROUND_HORIZON_UNIT]
        };
        self.ground.borrow_mut().get_or_insert_with(ground::GroundMaps::new).bind(units);
        gfx::bind_accel(SCENE_SLOT, &self.tlas);
        ATLAS.with(|atlas| {
            let mut atlas = atlas.borrow_mut();
            let atlas = atlas.get_or_insert_with(Atlas::opacity);
            gfx::bind_texture(atlas_unit, &atlas.texture, &SamplerDesc::LINEAR_REPEAT);
        });
        ALBEDO_ATLAS.with(|atlas| {
            let mut atlas = atlas.borrow_mut();
            let atlas = atlas.get_or_insert_with(Atlas::albedo);
            gfx::bind_texture(albedo_unit, &atlas.texture, &SamplerDesc::LINEAR_REPEAT);
        });
        gfx::bind_storage_buffer(RECORD_SLOT, &self.cutouts);
    }

    /// Bind what the lit shaders' reflection rays read (`pbr/lighting.glsl`
    /// under `RAY_QUERIES`) for the shading passes that follow; false when
    /// there is nothing built to trace through.
    pub fn bind_for_reflections(&self) -> bool {
        if !self.tlas.is_built() {
            return false;
        }
        self.bind_scene(LIT_ATLAS_UNIT, LIT_ALBEDO_UNIT);
        true
    }

    /// Trace and denoise the lamps' shadows of `view` with ReSTIR, for the
    /// `light_count` lights of this frame's light buffer, and bind them to
    /// `RT_LIGHT_SHADOW_UNIT` for the shading pass.
    pub fn trace_lamps(&mut self, view: &ShadowView, light_count: usize) {
        if !self.tlas.is_built() {
            return;
        }
        let mut lamps = self.lamps.take().unwrap_or_else(lamps::LampShadows::new);
        lamps.trace(self, view, light_count);
        self.lamps = Some(lamps);
    }

    /// Trace and denoise the ambient occlusion of `view` (instead of
    /// SSAO) with the sky light's `settings`, and bind it to `unit` for the
    /// shading pass.
    pub fn trace_ao(&mut self, view: &ShadowView, settings: &crate::core::renderer::ssao::AmbientOcclusionSettings, unit: u32) {
        if !self.tlas.is_built() {
            return;
        }
        let mut ao = self.ao.take().unwrap_or_else(ao::RayTracedAo::new);
        ao.trace(self, view, settings, unit);
        self.ao = Some(ao);
    }

    /// Raw id of the ray traced ambient occlusion (rgb), for debug views.
    pub fn ao_result_texture(&self) -> Option<gfx::RawId> {
        self.ao.as_ref().and_then(ao::RayTracedAo::result_texture)
    }

    /// Forget the history (a cut).
    pub fn reset(&mut self) {
        self.history_valid = false;
        self.previous = None;
        if let Some(lamps) = &mut self.lamps {
            lamps.reset();
        }
        if let Some(ao) = &mut self.ao {
            ao.reset();
        }
    }

    /// Raw id of the lamps' denoised shadows, for debug views.
    pub fn lamp_result_texture(&self) -> Option<gfx::RawId> {
        self.lamps.as_ref().and_then(lamps::LampShadows::result_texture)
    }

    /// Raw id of the denoised shadows, for debug views.
    pub fn result_texture(&self) -> Option<gfx::RawId> {
        self.targets.as_ref().map(|t| t.filtered.raw())
    }
}

thread_local! {
    static FAR_HOLE: Cell<[f32; 3]> = const { Cell::new([0.0, 0.0, f32::MAX]) };
}

/// Where the chunks stand this frame: around `(x, z)`, `radius` metres.
/// Rays leave the far ground out there (it lies under the chunks').
pub fn set_far_hole(x: f32, z: f32, radius: f32) {
    FAR_HOLE.with(|h| h.set([x, z, radius]));
}

/// Set the uniforms `rays.glsl` reads for `shader` (bound), the atlases on
/// `atlas_unit` and `albedo_unit`, the ground's colour maps where `ground`
/// says (on the lit shaders' units).
pub fn set_ray_uniforms(shader: &Shader, atlas_unit: u32, albedo_unit: u32, ground: Option<GroundMapPlaces>) {
    let [x, z, radius] = FAR_HOLE.with(Cell::get);
    shader.set_uniform_3f("farGroundHole", x, z, radius);
    shader.set_uniform_1i("groundNear", LIT_GROUND_NEAR_UNIT as i32);
    shader.set_uniform_1i("groundFar", LIT_GROUND_FAR_UNIT as i32);
    shader.set_uniform_1i("groundHorizon", LIT_GROUND_HORIZON_UNIT as i32);
    shader.set_uniform_1i("useGroundMaps", ground.is_some() as i32);
    if let Some(ground) = ground {
        shader.set_uniform_mat4("groundNearMatrix", &ground.near);
        shader.set_uniform_mat4("groundFarMatrix", &ground.far);
        shader.set_uniform_mat4("groundHorizonMatrix", &ground.horizon);
    }
    shader.set_uniform_1f("cutoutCoverage", CUTOUT_COVERAGE);
    let (direction, strength) = crate::core::material::wind::WIND;
    shader.set_uniform_4f(
        "rayWind",
        direction[0],
        direction[1],
        strength,
        crate::core::material::wind::clock(),
    );
    shader.set_uniform_1i("opacityAtlas", atlas_unit as i32);
    shader.set_uniform_1i("albedoAtlas", albedo_unit as i32);
}

/// Set what `surface.glsl` reads for `shader` (bound): the depth (on unit
/// 0), where the pixels are, the frame for the noise.
fn bind_surface(shader: &Shader, view: &ShadowView, frame: u32) {
    gfx::bind_raw_texture(0, view.depth, gfx::TextureKind::D2, &SamplerDesc::NEAREST_CLAMP);
    shader.set_uniform_1i("sceneDepth", 0);
    shader.set_uniform_mat4(
        "inverseRelative",
        &inverse_relative(&view.view_projection, view.eye),
    );
    shader.set_uniform_3f("eye", view.eye.x, view.eye.y, view.eye.z);
    shader.set_uniform_1i("frame", frame as i32);
}

/// How many pixels (of a view `height` tall) a metre spans one metre in
/// front of the camera of `view_projection`: its focal length (the length
/// of the projection's y row, the view's rotation keeps it) times half the
/// height.
fn pixel_scale(view_projection: &Matrix4<f32>, height: i32) -> f32 {
    let row = Vector3::new(view_projection.x.y, view_projection.y.y, view_projection.z.y);
    row.magnitude() * height as f32 * 0.5
}

/// Whether `eye` moved so far since `last` that the history is useless.
pub fn is_cut(eye: Point3<f32>, last: Option<Point3<f32>>) -> bool {
    last.is_none_or(|last| (eye - last).magnitude() > 50.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cgmath::Vector4;

    /// The fragment shaders of the ray traced passes, rewritten for Vulkan
    /// and compiled with `glslc` (skipped where it is not installed).
    #[test]
    fn the_passes_compile_for_vulkan() {
        let Ok(version) = std::process::Command::new("glslc").arg("--version").output() else {
            eprintln!("glslc not installed: skipped");
            return;
        };
        assert!(version.status.success());
        let vertex = include_str!("../hdr/vertex.glsl");
        let passes = [
            ("trace", pass_source(true, false, include_str!("trace.glsl"))),
            ("restir_initial", pass_source(false, true, include_str!("restir_initial.glsl"))),
            ("restir_spatial", pass_source(false, true, include_str!("restir_spatial.glsl"))),
            ("light_trace", pass_source(true, true, include_str!("light_trace.glsl"))),
            ("ao_trace", pass_source(true, false, include_str!("ao_trace.glsl"))),
            ("light_accumulate", include_str!("light_accumulate.glsl").to_string()),
            ("light_filter", include_str!("light_filter.glsl").to_string()),
            ("accumulate", include_str!("accumulate.glsl").to_string()),
            ("filter", include_str!("filter.glsl").to_string()),
        ];
        // The lit shaders with their reflection rays, as `gfx::Program`
        // gives them where rays can be traced.
        let rays = |fragment: String| {
            let (version, rest) = fragment.split_at(fragment.find('\n').unwrap() + 1);
            format!(
                "{version}#extension GL_EXT_ray_query : require\n#extension GL_EXT_buffer_reference : require\n\
                 #extension GL_EXT_buffer_reference_uvec2 : require\n#define RAY_QUERIES 1\n{rest}"
            )
        };
        let terrain = format!("{}\n{}", crate::terrain::shaders::fragment_prelude(), crate::terrain::shaders::DEFAULT_FRAGMENT);
        let (water_vertex, water) = crate::terrain::shaders::water_sources();
        let mut passes = passes.to_vec();
        passes.push(("terrain_reflections", rays(terrain)));
        // With the camera-relative helper, as `gfx::Program` gives it.
        let helper = |source: String| crate::core::renderer::camera_relative::with_helper(&source).into_owned();
        let lit = [("water_reflections", helper(water_vertex), helper(rays(water)))];
        let out = std::env::temp_dir().join(format!("ferrite-rt-passes-{}", std::process::id()));
        std::fs::create_dir_all(&out).unwrap();
        let mut failures = Vec::new();
        let programs = passes
            .into_iter()
            .map(|(name, fragment)| (name, vertex.to_string(), fragment))
            .chain(lit);
        for (name, vertex, fragment) in programs {
            let program = match crate::core::gfx::glsl::to_vulkan(&vertex, &fragment) {
                Ok(program) => program,
                Err(e) => {
                    failures.push(format!("{name}: {e}"));
                    continue;
                }
            };
            let file = out.join(format!("{name}.frag"));
            std::fs::write(&file, &program.fragment).unwrap();
            let result = std::process::Command::new("glslc")
                .args(["--target-env=vulkan1.3", "-fauto-map-locations", "-o"])
                .arg(out.join(format!("{name}.spv")))
                .arg(&file)
                .output()
                .unwrap();
            if !result.status.success() {
                failures.push(format!("{name}:\n{}", String::from_utf8_lossy(&result.stderr)));
            }
        }
        let _ = std::fs::remove_dir_all(&out);
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn camera_relative_positions_come_back_far_from_the_origin() {
        let eye = Point3::new(12_000.0, 150.0, -9_000.0);
        let projection = cgmath::perspective(cgmath::Deg(60.0), 1.5, 0.1, 20_000.0);
        let vp = projection
            * Matrix4::look_at_rh(eye, eye + Vector3::new(1.0, -0.2, 0.3), Vector3::unit_y());
        let world = Vector4::new(12_030.0, 140.0, -8_990.0, 1.0);
        // Projected in f64: in f32 the test itself would lose centimetres.
        let vp64: Matrix4<f64> = vp.cast().unwrap();
        let clip = vp64 * world.cast::<f64>().unwrap();
        let ndc = (clip / clip.w).cast::<f32>().unwrap();
        let relative = inverse_relative(&vp, eye) * Vector4::new(ndc.x, ndc.y, ndc.z, 1.0);
        let relative = relative.truncate() / relative.w;
        let back = eye + relative;
        assert!(
            (back - Point3::new(world.x, world.y, world.z)).magnitude() < 0.05,
            "{back:?}"
        );
    }

    #[test]
    fn the_collect_view_keeps_what_is_around_the_camera() {
        let eye = Point3::new(500.0, 80.0, -200.0);
        let vp = collect_view(eye, 300.0);
        for p in [
            Point3::new(780.0, -300.0, -470.0),
            Point3::new(230.0, 2000.0, 60.0),
            eye,
        ] {
            let c = vp * p.to_homogeneous();
            let n = c.truncate() / c.w;
            assert!(
                n.x.abs() <= 1.0 && n.y.abs() <= 1.0 && n.z.abs() <= 1.0,
                "{p:?} -> {n:?}"
            );
        }
        let far = vp * Point3::new(900.0, 80.0, -200.0).to_homogeneous();
        assert!((far.x / far.w).abs() > 1.0);
    }

    #[test]
    fn a_metre_spans_the_pixels_the_field_of_view_gives() {
        let projection = cgmath::perspective(cgmath::Deg(90.0), 1.5, 0.1, 1000.0);
        let view = Matrix4::look_at_rh(Point3::new(5.0, 2.0, 1.0), Point3::new(9.0, 1.0, 3.0), Vector3::unit_y());
        // 90°: one metre at one metre spans half the height.
        assert!((pixel_scale(&(projection * view), 600) - 300.0).abs() < 0.01);
    }

    #[test]
    fn atlas_layers_are_kept_and_given_again_once_unused() {
        let mut layers = AtlasLayers::default();
        assert_eq!(layers.layer((7, 3), 1), Some((0, true)));
        assert_eq!(layers.layer((8, 3), 1), Some((1, true)));
        // Asked again (a scene made later): drawn already.
        assert_eq!(layers.layer((7, 3), 2), Some((0, false)));
        for texture in 9..ATLAS_LAYERS as u64 + 7 {
            assert!(layers.layer((texture, 0), 2).is_some_and(|(_, new)| new));
        }
        // Full, and everything used lately.
        assert_eq!(layers.layer((500, 0), 3), None);
        // Texture 8 alone is used no more: its layer goes to the next.
        let later = 3 + KEEP_FRAMES + 1;
        for texture in (9..ATLAS_LAYERS as u64 + 7).chain([7]) {
            let channel = if texture == 7 { 3 } else { 0 };
            assert!(layers.layer((texture, channel), later).is_some_and(|(_, new)| !new));
        }
        assert_eq!(layers.layer((500, 0), later), Some((1, true)));
    }
}
