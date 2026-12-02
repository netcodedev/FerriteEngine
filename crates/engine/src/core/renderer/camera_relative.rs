//! Camera-relative clip space (docs/camera-relative-rendering.md).
//!
//! The world's towns lie kilometres from its origin. `viewProjection *
//! worldPos` in f32 then loses most of depth's digits: the translation of
//! the matrix is thousands of metres, and clip z and w come out
//! millimetres off independently, which z / w turns into centimetres to
//! decimetres of depth. Here every view is drawn as `relative * (worldPos
//! - origin)` instead (`clipFromWorld` in `camera_relative.glsl`), with
//! `relative` made in f64 and all of its entries small.
//!
//! Renderers keep getting the world view-projection (`Component::render`,
//! culling, scripts). Where they upload it, `apply` swaps in its relative
//! form: the exact one when the view was `register`ed (the camera's), or
//! one derived in f64 from the world matrix around the scene's origin (the
//! camera's eye while a scene draws its passes: shadow cascades, lamp
//! faces, weather maps), or around the world's origin otherwise (previews,
//! which then draw exactly as before).

use std::borrow::Cow;
use std::cell::{Cell, RefCell};

use cgmath::{EuclideanSpace, Matrix4, Point3, Vector3};

use super::shader::Shader;

/// The helper the vertex stages project with (see `with_helper`).
pub const GLSL: &str = include_str!("camera_relative.glsl");

/// How many registered views are kept (the camera's with and without
/// jitter, a few scenes' worth).
const REGISTERED: usize = 8;
/// How many derived views are kept until the next scene (cascades, lamp
/// faces, weather maps).
const DERIVED: usize = 64;

/// A view's world-to-clip matrix with its camera-relative form: `relative
/// * (p - origin)` is `world * p`, but stays exact far from the origin.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CameraView {
    pub world: Matrix4<f32>,
    pub relative: Matrix4<f32>,
    pub origin: Point3<f32>,
}

impl CameraView {
    /// `world` made relative to `origin`, in f64: the world matrix (as it
    /// is, an exact matrix of f32 entries) times a translation to `origin`.
    pub fn derived(world: Matrix4<f32>, origin: Point3<f32>) -> Self {
        let m: Matrix4<f64> = world.cast().expect("f32 fits f64");
        let o: Point3<f64> = origin.cast().expect("f32 fits f64");
        let relative = (m * Matrix4::from_translation(o.to_vec())).cast().expect("f64 fits f32");
        Self { world, relative, origin }
    }

    /// The view as it is, around the world's origin (what was drawn before
    /// camera-relative rendering).
    pub fn absolute(world: Matrix4<f32>) -> Self {
        Self { world, relative: world, origin: Point3::origin() }
    }

    /// Shifted by `offset` (NDC) on the screen, both forms alike (TAA's
    /// jitter).
    pub fn jittered(&self, offset: (f32, f32)) -> Self {
        let shift = Matrix4::from_translation(Vector3::new(offset.0, offset.1, 0.0));
        Self {
            world: shift * self.world,
            relative: shift * self.relative,
            origin: self.origin,
        }
    }
}

thread_local! {
    static ORIGIN: Cell<Option<Point3<f32>>> = const { Cell::new(None) };
    static REGISTRY: RefCell<Vec<CameraView>> = const { RefCell::new(Vec::new()) };
    static CACHE: RefCell<Vec<CameraView>> = const { RefCell::new(Vec::new()) };
}

/// A scene starts drawing its passes, with the camera at `origin`: views
/// not registered are made relative to it until `end_scene`.
pub fn begin_scene(origin: Point3<f32>) {
    ORIGIN.with(|o| o.set(Some(origin)));
    CACHE.with(|c| c.borrow_mut().clear());
}

/// The scene's passes are drawn: views not registered are drawn around the
/// world's origin again (as before camera-relative rendering). Registered
/// views stay (editor overlays drawn with the camera after the scene).
pub fn end_scene() {
    ORIGIN.with(|o| o.set(None));
    CACHE.with(|c| c.borrow_mut().clear());
}

/// Where views are made relative to now (see `begin_scene`), if a scene
/// draws.
pub fn scene_origin() -> Option<Point3<f32>> {
    ORIGIN.with(Cell::get)
}

/// Draw `view.world` with `view.relative` from now on (the camera's,
/// built exactly in f64). The newest registration of a matrix wins.
pub fn register(view: CameraView) {
    REGISTRY.with(|r| {
        let mut r = r.borrow_mut();
        r.retain(|v| v.world != view.world);
        if r.len() >= REGISTERED {
            r.remove(0);
        }
        r.push(view);
    });
}

fn registered(world: &Matrix4<f32>) -> Option<CameraView> {
    REGISTRY.with(|r| r.borrow().iter().rev().find(|v| v.world == *world).copied())
}

/// `world`'s view relative to `origin`: the registered one if it has that
/// origin, else derived (and kept until the next scene).
pub fn relative_to(world: &Matrix4<f32>, origin: Point3<f32>) -> CameraView {
    if let Some(view) = registered(world).filter(|v| v.origin == origin) {
        return view;
    }
    CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if let Some(view) = c.iter().find(|v| v.world == *world && v.origin == origin) {
            return *view;
        }
        let view = CameraView::derived(*world, origin);
        if c.len() >= DERIVED {
            c.remove(0);
        }
        c.push(view);
        view
    })
}

/// How `world` is drawn now: registered, around the scene's origin, or as
/// it is (outside a scene's passes).
pub fn resolve(world: &Matrix4<f32>) -> CameraView {
    if let Some(view) = registered(world) {
        return view;
    }
    match scene_origin() {
        Some(origin) => relative_to(world, origin),
        None => CameraView::absolute(*world),
    }
}

/// Set `viewProjection` and `cameraOrigin` of the bound `shader` for
/// drawing with `world` (see `resolve`).
pub fn apply(shader: &Shader, world: &Matrix4<f32>) {
    apply_view(shader, &resolve(world));
}

/// Set `viewProjection` and `cameraOrigin` of the bound `shader` to `view`.
pub fn apply_view(shader: &Shader, view: &CameraView) {
    // The uniforms stay set on the program: the same view again (every
    // model of a pass) needs no setting.
    if !shader.note_view(view) {
        return;
    }
    shader.set_uniform_mat4("viewProjection", &view.relative);
    let o = view.origin;
    shader.set_uniform_3f("cameraOrigin", o.x, o.y, o.z);
}

/// `source` with `GLSL` after its `#version` (and `#extension`) lines when
/// it calls `clipFromWorld` or reads `cameraOrigin` and does not have it
/// yet. `gfx::Program` does this to every stage.
pub fn with_helper(source: &str) -> Cow<'_, str> {
    let uses = source.contains("clipFromWorld(") || source.contains("cameraOrigin");
    if !uses || source.contains("vec4 clipFromWorld(vec3") {
        return Cow::Borrowed(source);
    }
    // After the leading directives that must come first, past blank and
    // comment lines between them.
    let mut at = 0;
    let mut offset = 0;
    for line in source.split_inclusive('\n') {
        let t = line.trim_start();
        if t.starts_with("#version") || t.starts_with("#extension") {
            at = offset + line.len();
        } else if !(t.is_empty() || t.starts_with("//")) {
            break;
        }
        offset += line.len();
    }
    let (head, rest) = source.split_at(at);
    let newline = if head.is_empty() || head.ends_with('\n') { "" } else { "\n" };
    Cow::Owned(format!("{head}{newline}{GLSL}{rest}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::camera::{Camera, CameraController, Projection};
    use crate::core::entity::component::camera_component::CameraComponent;
    use cgmath::{Deg, InnerSpace, Rad, SquareMatrix, Vector4};

    /// The Black Start city pose (docs/camera-relative-rendering.md).
    fn city_camera() -> CameraComponent {
        let eye = Point3::new(-2692.1, 222.21, 6618.78);
        let mut camera = Camera::new(eye, Rad(0.0), Rad(0.0));
        camera.set_yaw_pitch(Rad(309.218f32.to_radians()), Rad((-28.975f32).to_radians()));
        let projection = Projection::new(1280, 720, Deg(64.0), 0.1, 20_000.0);
        CameraComponent::new(camera, projection, CameraController::new(10.0, 1.0))
    }

    /// The distance along the view (view-space depth) that a GL NDC depth
    /// stands for, with near `n` and far `f`.
    fn distance_of(ndc: f32, n: f64, f: f64) -> f64 {
        2.0 * f * n / ((f + n) - ndc as f64 * (f - n))
    }

    #[test]
    fn depth_seven_kilometres_out_comes_back_to_a_millimetre() {
        let camera = city_camera();
        let view = camera.relative_view();
        let eye = view.origin;
        let (yaw, pitch) = (camera.get_camera().get_yaw().0 as f64, camera.get_camera().get_pitch().0 as f64);
        let forward = Vector3::new(pitch.cos() * yaw.cos(), pitch.sin(), pitch.cos() * yaw.sin()).normalize();
        let right = forward.cross(Vector3::unit_y()).normalize();
        let up = right.cross(forward);
        let (mut worst_old, mut worst_new) = (0.0f64, 0.0f64);
        for d in [1.0, 2.0, 3.5, 5.0, 8.0, 12.0, 17.0, 25.0] {
            for (sx, sy) in [(0.0, 0.0), (0.3, 0.1), (-0.4, -0.2), (0.15, 0.25)] {
                let eye64: Point3<f64> = eye.cast().unwrap();
                let at = eye64 + (forward + right * sx + up * sy) * d;
                // A vertex's world position is f32.
                let p: Point3<f32> = at.cast().unwrap();
                let truth = (p.cast::<f64>().unwrap() - eye64).dot(forward);
                // Before: the world matrix on world positions, in f32.
                let old = view.world * p.to_homogeneous();
                // Now: relative positions (an exact f32 subtraction), then
                // the relative matrix, in f32.
                let new = view.relative * (p - eye).extend(1.0);
                let error = |clip: Vector4<f32>| (distance_of(clip.z / clip.w, 0.1, 20_000.0) - truth).abs();
                worst_old = worst_old.max(error(old));
                worst_new = worst_new.max(error(new));
            }
        }
        eprintln!("depth error 1-25 m in front, 7 km out: before {:.1} mm, now {:.3} mm", worst_old * 1e3, worst_new * 1e3);
        assert!(worst_new < 1e-3, "now {worst_new} m");
        assert!(worst_old > 1e-2, "before {worst_old} m: the old path was expected to be centimetres off");
    }

    #[test]
    fn the_camera_view_draws_where_the_world_matrix_did() {
        let camera = city_camera();
        let view = camera.relative_view();
        let p = Point3::new(-2660.0f32, 205.0, 6590.0);
        let a = view.world * p.to_homogeneous();
        let b = view.relative * (p - view.origin).extend(1.0);
        let (a, b) = (a.truncate() / a.w, b.truncate() / b.w);
        assert!((a.x - b.x).abs() < 1e-4 && (a.y - b.y).abs() < 1e-4, "{a:?} {b:?}");
    }

    #[test]
    fn derived_views_map_like_the_world_matrix() {
        let eye = Point3::new(5200.0f32, 180.0, -6100.0);
        let light = cgmath::ortho(-80.0f32, 80.0, -80.0, 80.0, -500.0, 500.0)
            * Matrix4::look_to_rh(eye, Vector3::new(0.3f32, -0.8, 0.2).normalize(), Vector3::unit_y());
        let view = CameraView::derived(light, eye);
        let p = Point3::new(5230.5f32, 171.25, -6080.75);
        let w: Matrix4<f64> = light.cast().unwrap();
        let exact = w * p.cast::<f64>().unwrap().to_homogeneous();
        let rel = view.relative * (p - eye).extend(1.0);
        for i in 0..3 {
            assert!((exact[i] - rel[i] as f64).abs() < 1e-6, "{exact:?} {rel:?}");
        }
    }

    #[test]
    fn views_resolve_registered_then_around_the_scene_then_as_they_are() {
        let world = cgmath::perspective(Deg(60.0f32), 1.5, 0.1, 1000.0);
        end_scene();
        assert_eq!(resolve(&world), CameraView::absolute(world));
        let origin = Point3::new(10.0, 2.0, -3.0);
        begin_scene(origin);
        assert_eq!(resolve(&world), CameraView::derived(world, origin));
        let exact = CameraView { world, relative: Matrix4::identity(), origin };
        register(exact);
        assert_eq!(resolve(&world), exact);
        end_scene();
        // Registered views stay after the scene (editor overlays).
        assert_eq!(resolve(&world), exact);
        REGISTRY.with(|r| r.borrow_mut().clear());
    }

    #[test]
    fn the_helper_goes_after_the_directives_where_it_is_used() {
        let source = "#version 460 core\n#extension GL_EXT_ray_query : require\n// a comment\nvoid main() { gl_Position = clipFromWorld(vec3(0.0)); }\n";
        let with = with_helper(source);
        let helper = with.find("vec4 clipFromWorld(vec3").unwrap();
        assert!(with.find("#extension").unwrap() < helper);
        assert!(helper < with.find("void main").unwrap());
        assert!(matches!(with_helper(&with), Cow::Borrowed(_)));
        assert!(matches!(with_helper("#version 460\nvoid main() {}\n"), Cow::Borrowed(_)));
    }
}
