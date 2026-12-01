//! The project's world as the editor shows it (edit mode, the editor's
//! camera), on the real device: the camera flown along a line over a city
//! (or turned), frames saved. Made to find dark spots on far houses
//! (2026-12-01: the house atlas' maps freed under older materials showed
//! within ~80 frames with `SPOTS_AT=-2500,250,6000 SPOTS_LOOK=200,-40
//! SPOTS_VEL=-0.5,-0.2` in Black Start).
//!
//! `FERRITE_SCRIPTS=<project>/scripts cargo run --release -p ferrite-game
//! --example world_spots -- <project dir> [frames]` (default 900). Env:
//! `SPOTS_PRESET` (low, medium, high, ultra: an editor preview; else the
//! player's settings), `SPOTS_SHOTS=dir` every `SPOTS_EVERY`th frame
//! (default 30), `SPOTS_AT=x,y,z` (eye), `SPOTS_LOOK=yaw,pitch` (degrees),
//! `SPOTS_VEL=x,z` (metres a frame), `SPOTS_SPIN` (degrees a frame),
//! `SPOTS_SETTLE` (seconds the world loads first, default 90).

use ferrite::cgmath::{Point3, Rad};
use ferrite::core::{
    camera::{Camera, CameraController, Projection},
    entity::component::camera_component::CameraComponent,
    graphics::{self, Level},
    project::Project,
    scene::Scene,
    script::{self, ScriptRegistry},
    window::Window,
};

fn main() {
    ferrite::core::logging::init("warn");
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = std::path::PathBuf::from(args.first().expect("project dir"));
    let frames: usize = args.get(1).and_then(|a| a.parse().ok()).unwrap_or(900);
    let env = |k: &str| std::env::var(k).ok();
    let floats = |k: &str, d: &[f32]| -> Vec<f32> {
        env(k).map(|v| v.split(',').filter_map(|s| s.parse().ok()).collect()).unwrap_or_else(|| d.to_vec())
    };
    let at = floats("SPOTS_AT", &[-2650.0, 240.0, 5900.0]);
    let look = floats("SPOTS_LOOK", &[45.0, -30.0]);
    let vel = floats("SPOTS_VEL", &[0.0, 0.0]);
    let every: usize = env("SPOTS_EVERY").and_then(|v| v.parse().ok()).unwrap_or(30).max(1);
    // Seconds the world gets to load before the camera moves.
    let settle_s: f64 = env("SPOTS_SETTLE").and_then(|v| v.parse().ok()).unwrap_or(90.0);
    let shots = env("SPOTS_SHOTS");
    // `SPOTS_SPIN=deg`: the camera turns this much a frame once settled.
    let spin: f32 = env("SPOTS_SPIN").and_then(|v| v.parse().ok()).unwrap_or(0.0);

    let path = Project::find_in(&dir).expect("no project");
    let project = Project::load(&path).expect("project");
    project.enter().expect("enter");
    let _ = ferrite::core::assets::database().register_new_files();
    let mut registry = ScriptRegistry::default();
    game_scripts::register(&mut registry);
    script::install(registry);

    let mut window = Window::new(1280, 720, "world spots");
    if let Some(p) = env("SPOTS_PRESET").filter(|p| !p.is_empty()) {
        let level = match p.as_str() {
            "low" => Level::Low,
            "medium" => Level::Medium,
            "high" => Level::High,
            _ => Level::Ultra,
        };
        graphics::set_preview(Some(level));
    }
    let _ = graphics::set("display.vsync", graphics::SettingValue::Toggle(false));
    ferrite::core::window::set_vsync(false);
    let knobs = graphics::engine();
    eprintln!(
        "backend {:?}, rt shadows {}, ao {:?}, shadow map {} x{}, msaa {}",
        ferrite::core::gfx::backend(),
        knobs.ray_traced_shadows,
        knobs.ambient_occlusion,
        knobs.shadow_map_size,
        knobs.shadow_cascades,
        knobs.msaa
    );
    let scene_path = project.server_scene().expect("world scene");
    let mut scene = Scene::load_from_path(std::path::Path::new(&scene_path)).expect("scene");
    if let Some(dir) = &shots {
        let _ = std::fs::create_dir_all(dir);
    }
    let started = std::time::Instant::now();
    let mut settle = usize::MAX;
    let mut frame = 0usize;
    while frame < settle.saturating_add(frames) {
        if settle == usize::MAX && started.elapsed().as_secs_f64() >= settle_s {
            settle = frame;
        }
        use ferrite::core::gfx;
        gfx::begin_frame();
        gfx::begin_window_pass(gfx::Load::Color([0.0, 0.0, 0.0, 1.0]), gfx::Load::Depth(1.0));
        window.handle_events(|_, _, _| {});
        let moved = frame.saturating_sub(settle.min(frame)) as f32;
        let eye = Point3::new(at[0] + vel[0] * moved, at[1], at[2] + vel[1] * moved);
        if scene.get_editor_camera_mut().is_none() {
            let camera = Camera::new(eye, Rad(0.0), Rad(0.0));
            let projection = Projection::new(1280, 720, Rad(64f32.to_radians()), 0.1, 20000.0);
            scene.set_editor_camera(Some(CameraComponent::new(camera, projection, CameraController::new(10.0, 1.0))));
            scene.set_physics_enabled(false);
        }
        if let Some(camera) = scene.get_editor_camera_mut() {
            let c = camera.get_camera_mut();
            c.set_relative_position(Point3::new(0.0, 0.0, 0.0));
            c.set_position(eye);
            c.set_yaw_pitch(Rad((look[0] + spin * moved).to_radians()), Rad(look[1].to_radians()));
        }
        scene.update_in_editor(1.0 / 60.0);
        scene.render(&window);
        gfx::end_pass();
        if let Some(dir) = &shots {
            if frame >= settle && (frame - settle + 1) % every == 0 {
                let path = std::path::Path::new(dir).join(format!("f{:04}.png", frame - settle + 1));
                if let Err(e) = window.save_screenshot(&path) {
                    eprintln!("screenshot: {e}");
                }
            }
        }
        gfx::collect_garbage();
        gfx::end_frame();
        window.swap_buffers();
        if frame % 300 == 0 {
            eprintln!("frame {frame}, {:.0} s", started.elapsed().as_secs_f64());
        }
        if settle == usize::MAX {
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        frame += 1;
    }
}
