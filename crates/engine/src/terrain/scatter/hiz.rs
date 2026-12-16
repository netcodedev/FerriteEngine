//! A depth pyramid of the camera's view (Hi-Z), for culling detail
//! instances that lie wholly behind what the depth prepass drew.
//!
//! After the depth prepass (`Scene` calls `build` with its depth), a
//! compute program takes the farthest depth of each 2×2 texels into the
//! pyramid's first level (half the view's size), and each next level the
//! farthest of 2×2 of the one before, down to a single texel. The levels
//! lie one after the other in a storage buffer (compute programs here
//! write buffers, not images).
//!
//! The shading pass draws against the prepass' depth (`LEQUAL`, and the
//! scatter's cut-outs `EQUAL`): an instance whose nearest point lies
//! behind the farthest depth of every texel it covers draws no fragment
//! there. Culling it (`cull`, shading pass only) leaves the picture as it
//! was, and saves its vertices and its rasterising.

use std::cell::RefCell;

use cgmath::Matrix4;

use crate::core::gfx::{self, SamplerDesc, TextureKind, UniformValue};

/// Storage slot of the pyramid while the cull reads it (and while it is
/// built).
pub(super) const SLOT: u32 = 11;
/// Texture unit the prepass' depth is read from while the first level is
/// made (unbound after).
const DEPTH_UNIT: u32 = 24;
/// Levels the cull can address (see `cull`'s header); the pyramid of an
/// 8K view has 13.
pub(super) const MAX_LEVELS: usize = 16;

const GROUP: u32 = 8;

const FIRST: &str = r#"#version 460 core
layout(local_size_x = 8, local_size_y = 8) in;
layout(binding = 24) uniform sampler2D depth;
layout(std430, binding = 11) writeonly buffer Pyramid { float pyramid[]; };
uniform ivec2 sourceSize;
uniform ivec2 size;

void main() {
    ivec2 at = ivec2(gl_GlobalInvocationID.xy);
    if (any(greaterThanEqual(at, size))) {
        return;
    }
    ivec2 from = at * 2;
    ivec2 to = min(from + 1, sourceSize - 1);
    float far = 0.0;
    for (int y = from.y; y <= to.y; y++) {
        for (int x = from.x; x <= to.x; x++) {
            far = max(far, texelFetch(depth, ivec2(x, y), 0).r);
        }
    }
    pyramid[at.y * size.x + at.x] = far;
}
"#;

const DOWN: &str = r#"#version 460 core
layout(local_size_x = 8, local_size_y = 8) in;
layout(std430, binding = 11) buffer Pyramid { float pyramid[]; };
uniform ivec2 sourceSize;
uniform int sourceOffset;
uniform ivec2 size;
uniform int offset;

void main() {
    ivec2 at = ivec2(gl_GlobalInvocationID.xy);
    if (any(greaterThanEqual(at, size))) {
        return;
    }
    ivec2 from = at * 2;
    ivec2 to = min(from + 1, sourceSize - 1);
    float far = 0.0;
    for (int y = from.y; y <= to.y; y++) {
        for (int x = from.x; x <= to.x; x++) {
            far = max(far, pyramid[sourceOffset + y * sourceSize.x + x]);
        }
    }
    pyramid[offset + at.y * size.x + at.x] = far;
}
"#;

/// A level of the pyramid: its size and where it starts in the buffer
/// (in floats).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Level {
    pub width: u32,
    pub height: u32,
    pub offset: u32,
}

/// The levels of the pyramid of a `width` × `height` view: the first half
/// its size (rounded up), each next half the one before, the last 1×1.
pub(super) fn levels(width: u32, height: u32) -> Vec<Level> {
    let mut levels = Vec::new();
    let (mut w, mut h, mut offset) = (width.max(1), height.max(1), 0);
    while levels.len() < MAX_LEVELS {
        w = w.div_ceil(2);
        h = h.div_ceil(2);
        levels.push(Level { width: w, height: h, offset });
        offset += w * h;
        if w == 1 && h == 1 {
            break;
        }
    }
    levels
}

struct Programs {
    first: gfx::ComputeProgram,
    down: gfx::ComputeProgram,
    pyramid: gfx::Buffer,
}

/// The pyramid of this frame's view, while its shading pass draws.
#[derive(Clone)]
pub(super) struct View {
    pub view_projection: Matrix4<f32>,
    /// The same view as the depth was drawn: relative to `origin` (see
    /// `camera_relative`), so the cull's depths compare like for like.
    pub relative: Matrix4<f32>,
    pub origin: cgmath::Point3<f32>,
    /// The view's size in pixels.
    pub size: [u32; 2],
    pub levels: Vec<Level>,
}

#[derive(Default)]
struct State {
    /// `None` once it turned out it cannot run here.
    programs: Option<Option<Programs>>,
    view: Option<View>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn available(state: &mut State) -> bool {
    if crate::core::headless::is_headless() || !gfx::supports_compute() {
        return false;
    }
    state
        .programs
        .get_or_insert_with(|| {
            Some(Programs {
                first: gfx::ComputeProgram::new(FIRST, "scatter depth pyramid")?,
                down: gfx::ComputeProgram::new(DOWN, "scatter depth pyramid levels")?,
                pyramid: gfx::Buffer::new(gfx::BufferUsage::STORAGE, gfx::BufferMemory::Static, 1 << 20),
            })
        })
        .is_some()
}

/// Build the pyramid of the depth prepass of the camera's view (`depth`,
/// a depth texture `width` × `height`, drawn with `view_projection`), for
/// the shading pass that follows. Nothing where compute does not run.
pub fn build(depth: gfx::RawId, width: u32, height: u32, view_projection: &Matrix4<f32>) {
    STATE.with(|state| {
        let mut state = state.borrow_mut();
        state.view = None;
        if width == 0 || height == 0 || !available(&mut state) {
            return;
        }
        let Some(Some(programs)) = state.programs.as_mut() else {
            return;
        };
        let levels = levels(width, height);
        let last = levels.last().copied().expect("one level at least");
        let needed = (last.offset + last.width * last.height) as usize * 4;
        if programs.pyramid.size() < needed {
            programs.pyramid = gfx::Buffer::new(gfx::BufferUsage::STORAGE, gfx::BufferMemory::Static, needed.next_power_of_two());
        }
        gfx::bind_storage_buffer(SLOT, &programs.pyramid);
        gfx::bind_raw_texture(DEPTH_UNIT, depth, TextureKind::D2, &SamplerDesc::NEAREST_CLAMP);
        let first = levels[0];
        programs.first.set("sourceSize", UniformValue::Int2([width as i32, height as i32]));
        programs.first.set("size", UniformValue::Int2([first.width as i32, first.height as i32]));
        gfx::dispatch(&programs.first, [first.width.div_ceil(GROUP), first.height.div_ceil(GROUP), 1]);
        gfx::unbind_texture(DEPTH_UNIT, TextureKind::D2);
        for pair in levels.windows(2) {
            let (source, level) = (pair[0], pair[1]);
            programs.down.set("sourceSize", UniformValue::Int2([source.width as i32, source.height as i32]));
            programs.down.set("sourceOffset", UniformValue::Int(source.offset as i32));
            programs.down.set("size", UniformValue::Int2([level.width as i32, level.height as i32]));
            programs.down.set("offset", UniformValue::Int(level.offset as i32));
            gfx::dispatch(&programs.down, [level.width.div_ceil(GROUP), level.height.div_ceil(GROUP), 1]);
        }
        let drawn = crate::core::renderer::camera_relative::resolve(view_projection);
        state.view = Some(View {
            view_projection: *view_projection,
            relative: drawn.relative,
            origin: drawn.origin,
            size: [width, height],
            levels,
        });
    })
}

/// The shading pass of the view is drawn: the pyramid is not used again.
pub fn end_view() {
    STATE.with(|state| state.borrow_mut().view = None);
}

/// The pyramid, bound for the cull, if one was built for `view_projection`
/// this frame and a shading pass of the camera's view draws now (never a
/// depth-only pass, which draws before the depth it would test against).
pub(super) fn bind_for(view_projection: &Matrix4<f32>) -> Option<View> {
    use crate::core::renderer::{depth_pass, hdr, ssao};
    let shading = !depth_pass::is_active() && !ssao::in_depth_pass() && hdr::draws_to_view();
    #[cfg(test)]
    let shading = shading || tests::SHADING.with(std::cell::Cell::get);
    if !shading {
        return None;
    }
    // A frozen view (the editor's culling debug) culls for another one.
    if crate::core::view_frustum::ViewFrustum::cull_view(view_projection) != *view_projection {
        return None;
    }
    STATE.with(|state| {
        let state = state.borrow();
        let view = state.view.as_ref().filter(|view| view.view_projection == *view_projection)?;
        let Some(Some(programs)) = state.programs.as_ref() else {
            return None;
        };
        gfx::bind_storage_buffer(SLOT, &programs.pyramid);
        Some(view.clone())
    })
}

#[cfg(test)]
pub(super) fn read_later() -> Option<u64> {
    STATE.with(|state| {
        let state = state.borrow();
        let Some(Some(programs)) = state.programs.as_ref() else {
            return None;
        };
        let last = state.view.as_ref()?.levels.last().copied()?;
        Some(gfx::read_buffer_later(&programs.pyramid, 0, (last.offset + last.width * last.height) as usize * 4))
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    thread_local! {
        /// Counts the passes the tests run as the camera's shading pass.
        pub(in super::super) static SHADING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    #[test]
    fn the_levels_halve_down_to_one_texel() {
        let l = levels(2560, 1440);
        assert_eq!((l[0].width, l[0].height, l[0].offset), (1280, 720, 0));
        assert_eq!((l[1].width, l[1].height, l[1].offset), (640, 360, 1280 * 720));
        let last = *l.last().unwrap();
        assert_eq!((last.width, last.height), (1, 1));
        assert_eq!(l.len(), 12);
        // Odd sizes round up: the last texel of a row covers what is left.
        let l = levels(5, 3);
        assert_eq!(l.iter().map(|l| (l.width, l.height)).collect::<Vec<_>>(), [(3, 2), (2, 1), (1, 1)]);
        assert!(levels(7680, 4320).len() <= MAX_LEVELS);
    }

    #[test]
    fn nothing_is_built_without_a_device() {
        build(1, 64, 64, &Matrix4::from_scale(1.0));
        assert!(STATE.with(|s| s.borrow().view.is_none()));
    }

    /// On a real device the pyramid holds the farthest depth of what each
    /// texel covers, and the cull drops exactly the instances behind the
    /// prepass: a wall at 10 m over the left half of the view hides what
    /// stands behind it there, and nothing else. Needs a display (`Xvfb`):
    /// `cargo test -p ferrite --lib scatter::hiz -- --ignored --test-threads=1`.
    #[test]
    #[ignore]
    fn the_cull_drops_what_the_depth_hides() {
        use super::super::{cull, graph::Placement, packed, pool::Slice};
        use cgmath::{perspective, Deg, Vector4};
        let mut window = crate::core::window::Window::new(64, 64, "hiz");
        let (w, h) = (203u32, 117u32);
        let depth = gfx::Texture::new(gfx::TextureDesc::d2(gfx::Format::Depth24Stencil8, w, h));
        let target = gfx::RenderTarget::new(&[], Some(depth.attachment(0, None)));
        let (fov, aspect) = (60.0f32, w as f32 / h as f32);
        let view_projection = perspective(Deg(fov), aspect, 0.1, 1000.0);
        let window_depth = |d: f32| {
            let p = view_projection * Vector4::new(0.0, 0.0, -d, 1.0);
            p.z / p.w * 0.5 + 0.5
        };
        let wall = window_depth(10.0);
        let split = w / 2 - 7;
        gfx::begin_frame();
        gfx::begin_pass(target.reference(), (w, h), gfx::Load::Keep, gfx::Load::Depth(1.0));
        gfx::set_viewport(gfx::Rect::sized(w, h));
        gfx::set_scissor(Some(gfx::Rect::new(0, 0, split, h)));
        gfx::clear(gfx::Planes::DEPTH, [0.0; 4], wall);
        gfx::set_scissor(None);
        gfx::end_pass();
        build(depth.raw(), w, h, &view_projection);
        let pyramid = read_later().expect("built");

        // Instances (spheres of 0.5 m) left and right, at 5 m and 20 m.
        let tan = (fov.to_radians() * 0.5).tan();
        let mut placements = Vec::new();
        let mut hidden = Vec::new();
        for k in 0..200 {
            let (left, far) = (k % 2 == 0, k % 4 >= 2);
            let d = if far { 20.0 } else { 5.0 };
            let ndc_x = if left { -0.6 } else { 0.6 };
            let ndc_y = ((k % 9) as f32 - 4.0) * 0.15;
            placements.push(Placement::upright([ndc_x * d * tan * aspect, ndc_y * d * tan, -d], 0.0));
            hidden.push(left && far);
        }
        let frame = packed::Frame::around(&placements);
        let instances: Vec<packed::Packed> = placements.iter().map(|p| packed::pack(p, &frame)).collect();
        let slice = Slice::new(&instances);
        let job = cull::Job {
            parent: Matrix4::from_scale(1.0),
            origin: frame.origin,
            extent: frame.extent,
            range: 0.0,
            eye: [0.0, 0.0],
            lift: 0.0,
            radius: 0.5,
            page: slice.page(),
            start: slice.start(),
            count: instances.len() as u32,
            group: 0,
            thin: 0.0,
        };
        SHADING.with(|s| s.set(true));
        let planes = crate::core::view_frustum::ViewFrustum::planes(&view_projection);
        let culled = cull::run(7, &view_projection, &planes, &[job], &[cull::Group { submeshes: vec![3] }]);
        SHADING.with(|s| s.set(false));
        assert_eq!(culled, Some(vec![0]));
        let (commands, visible) = cull::tests::read_later(instances.len());
        gfx::end_frame();
        window.swap_buffers();
        let (mut got_pyramid, mut got_commands, mut got_visible) = (None, None, None);
        for _ in 0..20 {
            gfx::begin_frame();
            got_pyramid = got_pyramid.or_else(|| gfx::take_read(pyramid));
            got_commands = got_commands.or_else(|| gfx::take_read(commands));
            got_visible = got_visible.or_else(|| gfx::take_read(visible));
            gfx::end_frame();
            window.swap_buffers();
            if got_pyramid.is_some() && got_commands.is_some() && got_visible.is_some() {
                break;
            }
        }
        // The pyramid: the farthest of what each texel covers.
        let floats: Vec<f32> = got_pyramid.expect("pyramid").chunks(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect();
        let levels = levels(w, h);
        for (n, level) in levels.iter().enumerate() {
            let span = 1u32 << (n + 1);
            for y in 0..level.height {
                for x in 0..level.width {
                    let first = x * span;
                    let want = if first + span <= split { wall } else { 1.0 };
                    let got = floats[(level.offset + y * level.width + x) as usize];
                    assert!((got - want).abs() < 1e-6, "level {n} ({x}, {y}): {got} instead of {want}");
                }
            }
        }
        // The cull: all but the hidden ones.
        let words: Vec<u32> = got_commands.expect("commands").chunks(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect();
        let kept = words[1] as usize;
        assert_eq!(kept, hidden.iter().filter(|h| !**h).count());
        let visible: Vec<f32> = got_visible.expect("visible").chunks(4).map(|b| f32::from_le_bytes(b.try_into().unwrap())).collect();
        // Each kept instance unpacked: its transform's rows, the translation
        // in their last column (the base it stands on).
        let words = cull::WORDS;
        let kept_at: Vec<[f32; 3]> =
            (0..kept).map(|i| [visible[i * words + 3], visible[i * words + 7], visible[i * words + 11]]).collect();
        for (placement, hidden) in placements.iter().zip(&hidden) {
            let p = placement.position;
            let found = kept_at.iter().any(|k| (0..3).all(|a| (k[a] - p[a]).abs() < 0.01));
            assert_eq!(found, !hidden, "{p:?}");
        }
        eprintln!("{kept} of {} kept, pyramid of {} levels as expected", instances.len(), levels.len());
    }
}
