# Camera-relative rendering (plan, 2026-12-02)

## Why

Black Start's towns lie 1-7 km from the world's origin. Every vertex shader
computes `gl_Position = viewProjection * worldPosition` in f32. The
translation part of `viewProjection` is thousands of metres times the
projection, so clip z/w lose most of their digits. Depth at 100 m comes out
centimetres to decimetres off, in steps. It is harmless for depth testing
between far-apart surfaces, but:

- the ray traced passes reconstruct positions and normals from that depth.
  Engine f45a244 refines the sun shadows' ray origins by a camera ray as a
  stop-gap; lamp shadows, RT AO, RT reflections, SSAO and TAA still read
  the depth;
- near-coplanar surfaces z-fight earlier than they need to, e.g. the open
  shore z-fighting (memory: project_shore_z_fighting);
- the shadow cascades have the same loss for their light-space depth.

## What (not a moving world origin)

World positions stay as they are: scenes, physics, scripts and saves are
untouched. Only the step from world to clip space changes. The camera's
eye is subtracted first, while the numbers are still exact:

    clip = viewProjectionRelative * vec4(worldPos - cameraOrigin, 1.0)

- `viewProjectionRelative = projection * view * translate(eye)`, made in
  f64 on the CPU and handed over as f32. Its translation is then ~0, and
  all of its entries are small.
- `cameraOrigin` is the eye, as a uniform (vec3, f32).
- `worldPos` stays world coordinates: model * vertex, f32. That is exact to
  about 0.5 mm at 7 km. The subtraction then gives the relative position to
  about 0.5 mm, and the clip maths runs on numbers of metres to hundreds of
  metres, so depth is as precise as D24 allows.
- Lighting, weather, wind and snow keep using `worldPos` as now.

One GLSL helper, `vec4 clipFromWorld(vec3 worldPos)`, does this in a shared
include. Every pass that draws into the same depth uses it: depth prepass,
shading, transparent, motion vectors, outlines, lines, precipitation,
snow layer, water, terrain, scatter, impostors and far scatter. `invariant
gl_Position` keeps prepass and shading depths identical. Screen-space
passes (hdr, ssao, text, texture, plane, sky's fullscreen) need nothing,
or only their own check.

Shadow cascades (light view-projections) get the same treatment, relative
to the eye. The cascade matrices handed to the lighting shader for lookups
must match. Lookups then use `worldPos - cameraOrigin` too.

CPU side, wherever a view-projection is uploaded for drawing:
- the uniform is set from one place: `Camera`/`Scene` provide the relative
  VP and the origin;
- TAA's previous view-projection becomes relative to the previous eye. The
  motion vectors use current and previous relative VPs with their own
  origins;
- ray traced passes: `inverse_relative` becomes the inverse of the
  relative VP directly (already f64);
- culling (`ViewFrustum`) can keep the world VP. It is not precision
  critical, but check that nothing compares the two;
- editor overlays (gizmos, outlines, lines, grid, picking) must keep
  matching the scene.

## Done when

- A test projects points 7 km out through both paths and gets depth
  within 1 mm (was decimetres).
- The RT phantom check (a primary ray vs. the depth, see
  project_rt_wall_streaks) shows no steps on walls, roofs or roads at the
  Black Start city pose (-2692, 222, 6619).
- city_bench: no measurable CPU/GPU cost (one vec3 subtract per vertex).
- Editor: scene, gizmos, outlines, selection, water, snow, grass, TAA on
  and off, shadow maps (Low/Medium) and RT all look as before. The 2026-12-01
  stop-gap in trace.glsl may stay (it is exact anyway) or be simplified.

## As planned in code (2026-12-02)

The `&Matrix4<f32>` view-projection that `Component::render` and every
renderer take stays the world one (culling, `ViewFrustum`, scripts all
keep it). The step to camera-relative happens where it is uploaded:

- New `core/renderer/camera_relative.rs` + `camera_relative.glsl`. The GLSL
  declares `uniform mat4 viewProjection` (now relative) and `uniform vec3
  cameraOrigin`, and `vec4 clipFromWorld(vec3)`. `gfx::Program` inserts it
  (after `#version`/`#extension`) into any stage that calls
  `clipFromWorld` or reads `cameraOrigin`, for GL and Vulkan alike;
  `camera_relative::with_helper` does the same for the compile tests.
- `camera_relative::apply(shader, world_vp)` sets both uniforms. The
  relative matrix comes from a small registry: views registered exactly
  (the camera's, built in f64 as projection × rotation, with and without
  TAA's jitter), otherwise derived in f64 as `world × translate(origin)`
  with the frame's origin (the camera's eye, set by `Scene` for the
  duration of its passes: shadow cascades, lamp faces, weather maps, RT
  collect) or the world origin outside a scene's passes (previews, which
  then draw exactly as before). Derived matrices are cached per frame.
- `CameraComponent::relative_view()` (+ `Camera`/`Projection` f64
  helpers) gives the exact camera view; `Hdr::view_projection` and
  `Taa::begin_frame` take and return a `CameraView` (world, relative,
  origin), jittered alike.
- Uniform upload sites switched to `camera_relative::apply`:
  `model/model.rs` (meshes, depth prepass, shadows), `terrain/terrain.rs`
  (two), `terrain/scatter/instances.rs`, `terrain/scatter/impostor.rs`
  (explicit origin 0: bakes stay as they were), `terrain/far_scatter.rs`,
  `terrain/water.rs` (+ `inverseViewProjection` becomes the relative
  inverse), `renderer/weather/snow_layer.rs`,
  `renderer/weather/precipitation.rs`, `renderer/particles/render.rs`,
  `renderer/line/line.rs`, `renderer/taa/motion.rs`.
- GLSL switched to `clipFromWorld`: `model/vertex.glsl`,
  `scatter_instanced_vertex.glsl`, `impostor_bake_vertex.glsl`,
  `terrain/shaders/{vertex,depth_vertex,far_scatter_vertex,water_vertex}.glsl`,
  `water_fragment.glsl` (`project`, `worldAt` + `cameraOrigin`),
  `weather/{snow_layer_vertex,precipitation}.glsl`, `particles.glsl`,
  `line/vertex.glsl`, `taa/motion_vertex.glsl` (current/previous camera
  relative to their own origins: new `previousOrigin`).
- TAA camera velocity: `reprojection` from the relative cameras and the
  eye's move in f64. The RT denoisers keep their world reprojection
  (errors there are sub-millimetre camera shifts, not depth noise).
- Shadow cascades: `Lighting::apply` uploads `lightProjections` relative
  to `cameraPosition` (derived the same way as for drawing), and
  `cascadeCoord` uses `worldPos - cameraPosition`.
- RT: `inverse_relative` takes the registered relative matrix of the view
  (the exact one) instead of re-deriving it from the f32 world matrix.
- Scatter HiZ cull (`scatter/cull.rs`, `hiz.rs`): the pyramid's view is
  kept relative with its origin; the compute shader projects
  `corner - viewOrigin`, so its depths compare like for like.
- Unchanged: screen-space passes (hdr, ssao, text, texture, plane, sky,
  outline/debug fullscreen), point-light cube lookups (distance based),
  weather exposure lookups (orthographic, mm-level), editor picking (CPU
  rays), `ViewFrustum`.

## Results (2026-12-02)

- `camera_relative::tests::depth_seven_kilometres_out_comes_back_to_a_millimetre`:
  points 1-25 m in front of the Black Start city pose, depth turned back
  into distance: 0.34 mm worst now, 31 mm before (f32 NDC itself allows
  about 0.1-0.5 mm there with near 0.1).
- RT phantom check (temporary debug in `trace.glsl`: a primary ray's hit
  vs. the depth's distance, dark where they differ by more than 2 cm), at
  (-2692.1, 222.21, 6618.78): before, blotches in steps over roads, roofs,
  walls and grass; now only where the traced scene really differs from
  the drawn one (grass blades, foliage cards, far LODs).
- world_spots at that pose, default (High + RT), Low, Medium, TAA, MSAA
  off and GL: the same pictures, apart from run-to-run foliage noise and
  fixed artifacts (pavement/grass z-fighting decided by the geometry, a
  dark streak at a roof seam, shadow banding beside doors).
- city_bench (530 houses, 3 rounds each, alternating): render CPU median
  2.44 ms before, 2.39 ms now (each program's view is set only when it
  changes); GPU per pass unchanged.
- The 2026-12-01 stop-gap in `trace.glsl` stays: it is exact anyway.
