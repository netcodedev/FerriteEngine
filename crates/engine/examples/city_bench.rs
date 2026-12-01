//! CPU cost of drawing a city of static models (docs/render-backends.md,
//! "Draw submission CPU in a big city"): `houses` models of `parts` meshes each, on
//! a grid around a camera at street level, with `materials` Standard PBR
//! materials (colour, normal and roughness maps; every eighth one cut out
//! with an opacity map), drawn by the scene's real passes on the real
//! device, ray traced shadows, lamps and AO on where the device can.
//!
//! `CITY_BENCH_STREAM=n` adds n houses a frame instead (as while flying
//! over a city) and also prints the time making them took.
//!
//! `cargo run --release -p ferrite --example city_bench -- [houses] [parts]
//! [materials] [frames]` (defaults 530 10 24 300). Needs a display: the
//! window is made hidden and never shown. Prints the scene's render time
//! (the main thread's CPU per frame, `render_cpu_ms` in the editor) and the
//! whole frame's, as median, mean and 95th percentile, and the render's
//! CPU time on its thread (steadier on a busy machine). `CITY_BENCH_SHOT=
//! file.png` saves the last frame.

use ferrite::cgmath::{Matrix4, Point3, Vector3};
use ferrite::core::{
    entity::{component::Component, Entity},
    graphics::{self, SettingValue},
    material::{standard::params, AlphaMode, Material},
    model::{generated::MeshPart, Model},
    renderer::{pbr::Lighting, texture::Texture},
    scene::{scene_file::ComponentData, Scene},
    window::Window,
};

struct Houses(Vec<Model>);

impl Component for Houses {
    fn update(&mut self, _: &mut Scene, _: &mut Entity, _: f64) {}

    fn render(&self, scene: &Scene, _: &Entity, view_projection: &Matrix4<f32>, parent_transform: &Matrix4<f32>) {
        if let Some(lighting) = Lighting::from_scene(scene) {
            for model in &self.0 {
                model.render(&lighting, parent_transform, view_projection);
            }
        }
    }

    fn handle_event(&mut self, _: &mut ferrite::glfw::Glfw, _: &mut ferrite::glfw::Window, _: &ferrite::glfw::WindowEvent) {}
}

/// A box from `min` to `max` (outward faces, UVs in metres).
fn cuboid(part: &mut MeshPart, min: Vector3<f32>, max: Vector3<f32>) {
    let corners = |axis: usize, sign: f32| -> [Vector3<f32>; 4] {
        let (lo, hi) = (min, max);
        let p = |x: f32, y: f32, z: f32| Vector3::new(x, y, z);
        match (axis, sign > 0.0) {
            (0, true) => [p(hi.x, lo.y, hi.z), p(hi.x, lo.y, lo.z), p(hi.x, hi.y, lo.z), p(hi.x, hi.y, hi.z)],
            (0, false) => [p(lo.x, lo.y, lo.z), p(lo.x, lo.y, hi.z), p(lo.x, hi.y, hi.z), p(lo.x, hi.y, lo.z)],
            (1, true) => [p(lo.x, hi.y, hi.z), p(hi.x, hi.y, hi.z), p(hi.x, hi.y, lo.z), p(lo.x, hi.y, lo.z)],
            (1, false) => [p(lo.x, lo.y, lo.z), p(hi.x, lo.y, lo.z), p(hi.x, lo.y, hi.z), p(lo.x, lo.y, hi.z)],
            (2, true) => [p(lo.x, lo.y, hi.z), p(hi.x, lo.y, hi.z), p(hi.x, hi.y, hi.z), p(lo.x, hi.y, hi.z)],
            _ => [p(hi.x, lo.y, lo.z), p(lo.x, lo.y, lo.z), p(lo.x, hi.y, lo.z), p(hi.x, hi.y, lo.z)],
        }
    };
    for axis in 0..3 {
        for sign in [1.0f32, -1.0] {
            let mut n = Vector3::new(0.0, 0.0, 0.0);
            n[axis] = sign;
            let c = corners(axis, sign);
            let uv = |v: Vector3<f32>| match axis {
                0 => [v.z, v.y],
                1 => [v.x, v.z],
                _ => [v.x, v.y],
            };
            let i = c.map(|v| part.vertex(v, n, uv(v)));
            part.quad(i);
        }
    }
}

fn texture(seed: u32, size: u32, alpha_holes: bool) -> Texture {
    let mut data = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let h = (x.wrapping_mul(73856093) ^ y.wrapping_mul(19349663) ^ seed.wrapping_mul(83492791)) % 255;
            let a = if alpha_holes && (x / 4 + y / 4) % 3 == 0 { 0 } else { 255 };
            data.extend([h as u8, (h * 3 % 255) as u8, (h * 7 % 255) as u8, a]);
        }
    }
    let t = Texture::new();
    t.load_material_map(size, size, data, true);
    t
}

/// Nanoseconds this thread ran on a CPU (`CLOCK_THREAD_CPUTIME_ID`):
/// what a frame's work cost, whatever else the machine was busy with.
#[cfg(target_os = "linux")]
fn thread_cpu_ns() -> u64 {
    #[repr(C)]
    struct Timespec {
        seconds: i64,
        nanoseconds: i64,
    }
    extern "C" {
        fn clock_gettime(clock: i32, time: *mut Timespec) -> i32;
    }
    const CLOCK_THREAD_CPUTIME_ID: i32 = 3;
    let mut time = Timespec { seconds: 0, nanoseconds: 0 };
    // SAFETY: libc's clock_gettime writes the struct it is given.
    if unsafe { clock_gettime(CLOCK_THREAD_CPUTIME_ID, &mut time) } != 0 {
        return 0;
    }
    time.seconds as u64 * 1_000_000_000 + time.nanoseconds as u64
}

#[cfg(not(target_os = "linux"))]
fn thread_cpu_ns() -> u64 {
    0
}

fn main() {
    let args: Vec<usize> = std::env::args().skip(1).filter_map(|a| a.parse().ok()).collect();
    let houses = args.first().copied().unwrap_or(530);
    let parts = args.get(1).copied().unwrap_or(10);
    let material_count = args.get(2).copied().unwrap_or(24).max(1);
    let frames = args.get(3).copied().unwrap_or(300);

    let mut window = Window::new(1280, 720, "city bench");
    // `CITY_BENCH_RT=0`: shadow maps and SSAO instead of ray tracing.
    let rt = std::env::var("CITY_BENCH_RT").map_or(true, |v| v != "0");
    for (key, value) in [
        ("display.vsync", SettingValue::Toggle(false)),
        ("shadows.raytraced", SettingValue::Toggle(rt)),
        ("shadows.raytraced_lights", SettingValue::Toggle(rt)),
        ("effects.ao", SettingValue::Choice(if rt { "RT-AO" } else { "SSAO" }.into())),
        // `CITY_BENCH_TAA=1`: temporal anti-aliasing (motion vectors).
        ("display.taa", SettingValue::Toggle(std::env::var("CITY_BENCH_TAA").is_ok_and(|v| v == "1"))),
    ] {
        if let Err(e) = graphics::set(key, value.clone()) {
            eprintln!("setting {key}: {e}");
        }
    }
    ferrite::core::window::set_vsync(false);
    // `CITY_BENCH_GPU=0`: no GPU pass timings.
    ferrite::core::renderer::profiler::set_enabled(std::env::var("CITY_BENCH_GPU").map_or(true, |v| v != "0"));
    let mut gpu_sums = Vec::<f64>::new();
    let mut gpu_frames = 0usize;
    let knobs = graphics::engine();
    eprintln!(
        "backend {:?}, rt shadows {}, rt lamps {}, ao {:?}",
        ferrite::core::gfx::backend(),
        knobs.ray_traced_shadows,
        knobs.ray_traced_lights,
        knobs.ambient_occlusion
    );

    // Materials: maps shared in threes, as palettes share textures.
    let maps: Vec<(Texture, Texture, Texture)> = (0..material_count.div_ceil(3))
        .map(|i| (texture(i as u32, 64, false), texture(1000 + i as u32, 64, false), texture(2000 + i as u32, 64, false)))
        .collect();
    let opacity = texture(77, 64, true);
    let materials: Vec<Material> = (0..material_count)
        .map(|i| {
            let mut m = Material::standard();
            let (c, n, r) = &maps[i / 3];
            m.set_texture(params::BASE_COLOR_MAP, Some(c.share()));
            m.set_texture(params::NORMAL_MAP, Some(n.share()));
            m.set_texture(params::ROUGHNESS_MAP, Some(r.share()));
            m.set_number(params::BASE_COLOR, [0.5 + (i % 5) as f32 * 0.1, 0.7, 0.8, 1.0]);
            m.set_number(params::UV_SCALE, [0.5, 0.5, 0.0, 0.0]);
            if i % 8 == 7 {
                m.set_texture(params::BASE_COLOR_MAP, Some(opacity.share()));
                m.alpha = AlphaMode::Cutout(0.5);
            }
            m
        })
        .collect();

    let mut scene = Scene::new();
    let mut camera = Entity::new("camera");
    ComponentData::Camera {
        position: [0.0, 1.7, 0.0],
        yaw_deg: 30.0,
        // `CITY_BENCH_UP=1`: looking at the sky (nothing drawn: what is left
        // is collecting the ray traced scene and the passes' fixed cost).
        pitch_deg: if std::env::var("CITY_BENCH_UP").is_ok_and(|v| v == "1") { 89.0 } else { 0.0 },
        fov_deg: 70.0,
        near: 0.1,
        far: 20000.0,
        speed: 10.0,
        free: true,
        sensitivity: 0.1,
    }
    .attach(&mut camera);
    scene.add_entity(camera);
    let mut sky = Entity::new("sky");
    ComponentData::default_sky_light().attach(&mut sky);
    scene.add_entity(sky);
    scene.add_shadow_map(2048, 2048);

    // Houses on a grid of 24 m lots around the camera, each its own model of
    // `parts` meshes (a part per material slot: walls, roof, trims...).
    let side = (houses as f32).sqrt().ceil() as i32;
    let lots: Vec<(u32, Point3<f32>)> = (0..houses)
        .map(|k| {
            let (gx, gz) = (k as i32 / side, k as i32 % side);
            (k as u32, Point3::new((gx - side / 2) as f32 * 24.0 + 6.0, 0.0, (gz - side / 2) as f32 * 24.0 + 6.0))
        })
        .collect();
    let house = |k: u32, at: Point3<f32>| -> Entity {
        let mut meshes: Vec<(String, MeshPart)> = Vec::new();
        for p in 0..parts {
            let mut part = MeshPart::default();
            // A few boxes per part (storeys, sills, ...).
            for b in 0..12 {
                let y = b as f32 * 0.9 + p as f32 * 0.3;
                let x = ((k as usize + p * 7 + b * 3) % 9) as f32;
                cuboid(&mut part, Vector3::new(x, y, 0.0), Vector3::new(x + 3.0 + p as f32 * 0.2, y + 0.8, 8.0 - (b % 4) as f32));
            }
            meshes.push((format!("part{p}"), part));
        }
        let named: Vec<(&str, &MeshPart)> = meshes.iter().map(|(n, p)| (n.as_str(), p)).collect();
        let mut model = ferrite::core::model::generated::build_model(&named).expect("model");
        for i in 0..model.material_count() {
            let m = (k as usize * 5 + i * 3) % material_count;
            model.set_material(i, materials[m].clone());
        }
        let mut entity = Entity::new(&format!("house {k}"));
        entity.set_local_position(at);
        entity.add_component(Houses(vec![model]));
        entity
    };
    // `CITY_BENCH_STREAM=n`: n houses made and added each frame (as while
    // flying over a city), from the first frame on; else all before.
    let stream: usize = std::env::var("CITY_BENCH_STREAM").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut pending = lots.into_iter();
    if stream == 0 {
        let started = std::time::Instant::now();
        for (k, at) in pending.by_ref() {
            scene.add_entity(house(k, at));
        }
        eprintln!("{houses} houses x {parts} parts, {material_count} materials, built in {:.1} s", started.elapsed().as_secs_f64());
    }
    let mut build_ms = Vec::new();
    // begin_frame + end_frame: waiting for the GPU (and presenting).
    let mut wait_ms = Vec::new();
    let mut render_ms = Vec::new();
    let mut render_cpu_ms = Vec::new();
    let mut frame_ms = Vec::new();
    let warmup = if stream > 0 { 0 } else { 30 };
    for frame in 0..frames + warmup {
        use ferrite::core::gfx;
        let frame_start = std::time::Instant::now();
        gfx::begin_frame();
        let begin = frame_start.elapsed();
        gfx::begin_window_pass(gfx::Load::Color([0.0, 0.0, 0.0, 1.0]), gfx::Load::Depth(1.0));
        window.handle_events(|_, _, _| {});
        if stream > 0 {
            let started = std::time::Instant::now();
            let mut made = 0;
            for (k, at) in pending.by_ref().take(stream) {
                scene.add_entity(house(k, at));
                made += 1;
            }
            if made > 0 {
                build_ms.push(started.elapsed().as_secs_f64() * 1000.0);
            }
        }
        scene.update(1.0 / 60.0);
        let cpu_start = thread_cpu_ns();
        let render_start = std::time::Instant::now();
        scene.render(&window);
        let render = render_start.elapsed();
        let render_cpu = thread_cpu_ns().saturating_sub(cpu_start);
        gfx::end_pass();
        // The last frame as a picture (`CITY_BENCH_SHOT=file.png`), to
        // compare what is drawn before and after a change.
        if frame + 1 == frames + warmup {
            if let Ok(path) = std::env::var("CITY_BENCH_SHOT") {
                if let Err(e) = window.save_screenshot(std::path::Path::new(&path)) {
                    eprintln!("screenshot: {e}");
                }
            }
        }
        gfx::collect_garbage();
        let end_start = std::time::Instant::now();
        gfx::end_frame();
        let end = end_start.elapsed();
        window.swap_buffers();
        if frame >= warmup {
            render_ms.push(render.as_secs_f64() * 1000.0);
            render_cpu_ms.push(render_cpu as f64 / 1e6);
            frame_ms.push(frame_start.elapsed().as_secs_f64() * 1000.0);
            wait_ms.push((begin + end).as_secs_f64() * 1000.0);
            if let Some(passes) = ferrite::core::renderer::profiler::pass_ms() {
                gpu_sums.resize(passes.len(), 0.0);
                for (sum, ms) in gpu_sums.iter_mut().zip(passes) {
                    *sum += ms as f64;
                }
                gpu_frames += 1;
            }
        }
    }
    let stats = |v: &mut Vec<f64>| {
        v.sort_by(f64::total_cmp);
        let mean = v.iter().sum::<f64>() / v.len().max(1) as f64;
        (v[v.len() / 2], mean, v[v.len() * 95 / 100])
    };
    let (rm, ra, r95) = stats(&mut render_ms);
    let (fm, fa, f95) = stats(&mut frame_ms);
    let (cm, ca, c95) = stats(&mut render_cpu_ms);
    if gpu_frames > 0 {
        let passes: Vec<String> = gpu_sums
            .iter()
            .enumerate()
            .filter(|(_, sum)| **sum / gpu_frames as f64 > 0.05)
            .map(|(i, sum)| format!("{} {:.2}", ferrite::core::renderer::profiler::Pass::ALL[i].label(), sum / gpu_frames as f64))
            .collect();
        println!("GPU ms by pass (mean): {}", passes.join(", "));
    }
    let models = ferrite::core::view_frustum::ViewFrustum::counts()[2];
    let worst = render_ms.last().copied().unwrap_or(0.0);
    println!("scene.render ms: median {rm:.3} mean {ra:.3} p95 {r95:.3} max {worst:.3}");
    println!("scene.render thread CPU ms: median {cm:.3} mean {ca:.3} p95 {c95:.3}");
    if !build_ms.is_empty() {
        let (bm, ba, b95) = stats(&mut build_ms);
        println!("houses made per frame ({stream}) ms: median {bm:.3} mean {ba:.3} p95 {b95:.3}");
    }
    println!("frame ms:        median {fm:.3} mean {fa:.3} p95 {f95:.3}");
    let (wm, wa, w95) = stats(&mut wait_ms);
    println!("begin+end frame (GPU wait, submit) ms: median {wm:.3} mean {wa:.3} p95 {w95:.3}");
    println!(
        "models drawn {} of {}; ray traced meshes cached {}",
        models.drawn,
        models.total,
        ferrite::core::renderer::raytracing::cached_meshes()
    );
}
