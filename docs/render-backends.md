# Render backends: plan

Status (2026-11-20, branch `feat/render-backends`): stage A and B done
(only window/context creation and GL diagnostics still call GL outside
`core/gfx/gl_backend.rs`); stage C done in the form described under C
below; stage D in progress.

Goal: the engine renders through a backend-agnostic layer (`gfx`) with two
backends, the existing OpenGL renderer and a new Vulkan one (`ash`),
chosen at start-up, so the two can be compared frame for frame. The layer
is shaped so hardware ray tracing (Vulkan `VK_KHR_acceleration_structure`,
`ray_query`, `ray_tracing_pipeline`) can be added later without another
rewrite.

Non-goals for now: ray tracing itself, multithreaded command recording,
switching backends while running, macOS/Metal.

## Where we start

An inventory of the GL use (2026-11-20):

- ~1000 raw `gl::` calls in ~52 files: engine renderer and terrain (~925),
  editor (~83: outline, previews, stats, screenshots), engine-ui (~22:
  stencil clipping, popups). Game scripts, `game`, `server` and `mcp` call
  no GL.
- Drawing is immediate: every `Component::render` issues GL calls in the
  pass `Scene::render_passes_lit` runs. The pass is told through globals
  (`depth_pass::is_active`, the bound framebuffer via
  `framebuffer::bound_draw`, `ssao::in_depth_pass`, exposure/ground flags).
- Pipeline state is toggled ad hoc and often left changed; later code
  relies on it (see the inventory notes in this file's history).
- 32 vertex+fragment programs, 53 GLSL files, assembled in Rust by
  `concat!`/`format!`, ~200 loose uniforms set by name, samplers on fixed
  texture units 0–18, four buffer blocks (lights, cluster grid/ranges/
  indices). Game scripts supply terrain shaders at runtime
  (`TerrainSource::shaders`) and get the GL `Shader` in `load_textures`.
- GL conventions baked in: depth in [-1,1] (shader math in ssao, blur,
  water, particles, lighting cascades and cube shadows, weather maps,
  precipitation; Rust projections and unprojections), bottom-left origin
  (`gl_FragCoord`, viewport rects, `ReadPixels` flips), an 8× MSAA default
  framebuffer with stencil that is read back for screenshots.

## Decisions

1. **One layer, two backends, chosen at start-up.** `gfx` lives in the
   engine crate (`core/gfx`). The device is a backend enum
   (`Gl(GlDevice) | Vulkan(VkDevice)`) behind free functions on a
   thread-local, like today's global GL context; resources are typed
   handles (`BufferId`, `TextureId`, `SamplerId`, `PipelineId`,
   `ShaderId`, `RenderTargetId`) into slot maps. Selection:
   `--renderer vulkan|gl` / `FERRITE_RENDERER`, saved per project later.
   Vulkan is the default since 2026-11-20 (where the build has the
   `vulkan` feature); `FERRITE_RENDERER=gl` picks OpenGL, which also
   draws when Vulkan cannot start.

2. **Vulkan 1.3 with dynamic rendering**, no `VkRenderPass` objects;
   `gpu-allocator` for memory; `ash-window`-style surface creation through
   GLFW's `vulkan` feature (window created with `ClientApi(NoApi)`).
   Two frames in flight. Deferred destruction of every resource by frame
   index (today only vertex arrays are deferred).

3. **Same conventions in both backends, so shaders and Rust math are
   shared:**
   - Depth range stays GL's [-1,1]: Vulkan enables
     `VK_EXT_depth_clip_control` (`negativeOneToOne`, supported by the
     NVIDIA and Mesa drivers here), so every projection, unprojection and
     the shader formulas that assume [-1,1] stay as they are. (Moving both
     to [0,1] with reversed Z is a later, separate step.)
   - Image rows: row 0 is NDC y = −1 in both APIs (with a plain,
     positive-height Vulkan viewport), and so is `gl_FragCoord`'s origin,
     so offscreen rendering, sampling and viewport rects agree without
     flipping. Vulkan sets the front face to clockwise to match GL's
     counter-clockwise, and flips once when the final image goes to the
     swapchain.
   - The "window" is a render target of its own (`RenderTarget::WINDOW`):
     GL's multisampled default framebuffer, and in Vulkan an offscreen
     target like it (colour at the window's sample count, depth-stencil),
     resolved and blitted (flipped) to the swapchain at present.
     Screenshots read it through `gfx`, so the MCP bridge works the same
     on both.

4. **Pipelines are objects.** A `PipelineDesc` (shader, vertex layout,
   topology, depth test/func/write, blend, cull, colour mask, polygon
   mode, target formats, sample count) is hashed and cached. GL applies
   the difference to the last state (and stops leaking state); Vulkan
   creates a `VkPipeline` (with a pipeline cache). Viewport and scissor
   are dynamic. Stencil ops for the UI clipping are part of the desc.

5. **Binding model** (planned as four sets; built as one push set, see
   stage C):
   - set 0 *frame*: frame UBO (camera, sun/moon, clouds, weather, SSAO,
     exposure…), lights UBO, cluster buffers, shadow maps, SSAO result,
     weather maps, cloud noise, loaded-columns map.
   - set 1 *pass*: pass UBO (view-projection, pass kind, …) and pass
     inputs (opaque scene colour/depth, cloud targets).
   - set 2 *material*: material UBO + textures (PBR maps, terrain arrays,
     impostor arrays).
   - set 3 *draw*: per-draw data larger than push constants (bones).
   Per-draw constants (model matrix, tint, flags; ≤128 bytes) are push
   constants in Vulkan and a UBO at a reserved binding in GL. Uniform data
   is written into a per-frame ring buffer (`gfx::frame_uniforms`).
   In GLSL this is written once with macros: `SET(s, b)` expands to
   `layout(set = s, binding = b)` for Vulkan and to
   `layout(binding = s * 16 + b)` for GL; `PUSH_CONSTANTS` likewise.
   Vulkan binds with push descriptors (`VK_KHR_push_descriptor`), which
   keeps GL's "bind this texture here, then draw" model and needs no
   descriptor pools; bindless material tables come with ray tracing.

6. **Shaders: one GLSL 4.60 source, compiled at runtime.** A small
   preprocessor resolves `#include "name"` against a registry of engine
   sources and script-supplied sources, adds defines and the stage, and
   checks interfaces. GL compiles the text as today (no SPIR-V needed,
   hot reload unchanged); Vulkan compiles it to SPIR-V with `shaderc`
   (the system's library in the editor; exported games build shaderc
   from its sources and link it in, `standalone` feature, so they need
   nothing extra and run Vulkan on Linux and Windows. Which programs a
   game compiles depends on its graphics settings and materials, so no
   SPIR-V is shipped: the player's first run compiles and caches it, in
   `~/.cache/ferrite/vulkan` or `%LOCALAPPDATA%\ferrite\vulkan`). A test compiles every engine shader for both
   targets, so SPIR-V breakage shows up in `cargo test` long before the
   Vulkan backend draws. Ray tracing stages (`GL_EXT_ray_tracing`) need
   only new stage kinds later.

7. **Pass context is explicit.** `Scene` begins each pass with a
   `PassDesc` (kind: SunShadow, LightShadow, Exposure, Ground, Prepass,
   Opaque, Transparent, Overlay, Preview…; target; view-projection). The
   existing query functions (`depth_pass::is_active`, `hdr::draws_to_view`,
   `ssao::in_depth_pass`, `exposure::in_*_pass`) stay as a facade over
   it, so components and scripts keep working; nothing reads GL state to
   find out where it draws.

8. **Script API stays source compatible where it can.**
   `Component::render`/`render_transparent`/`render_overlay`,
   `Model::render`, `render_meshes`, `set_tint`, `generated::build_model`,
   `ScatterInstances::draw`, `LineRenderer`, `Text`, `Plane`,
   `Texture::new/load_material_map/share` keep their signatures.
   `TerrainSource::shaders()` keeps returning GLSL, now using the
   include/macro conventions; `load_textures(&Shader)` becomes
   `load_textures() -> TerrainTextures` (per-layer parameters go into the
   terrain material UBO instead of `set_uniform` calls). The demo is
   updated in the same change.

9. **Ray tracing readiness, without building it yet:**
   - Meshes become engine resources (`MeshId`: vertex + index buffers,
     layout, bounds) created through `gfx`, with a `keep_for_rt` usage
     flag (Vulkan: `SHADER_DEVICE_ADDRESS` +
     `ACCELERATION_STRUCTURE_BUILD_INPUT_READ_ONLY`), so a BLAS can be
     built from GPU buffers without keeping CPU copies.
   - Every opaque draw goes through one submission function
     (`gfx::draw_mesh(mesh, material, transform, …)`), which is where a
     later frame collector gathers TLAS instances.
   - Materials become bindless-friendly (material index + texture
     indices), which is what hit shaders need.

## Stages

Each stage ends with the editor running the demo and a screenshot
comparison against the stage before.

### A. `gfx` core on GL
- `core/gfx`: device enum, handles and slot maps, buffers (static,
  dynamic, stream/ring), textures (2D, 2D array, 3D, cube array; all
  formats in use; mips, sub-updates), samplers (incl. compare), render
  targets (colour/depth attachments, layers, MSAA, resolve, blits),
  pipelines and the state cache, the encoder (`begin_pass`,
  `set_pipeline`, `bind`, `push_constants`, `draw*`, `end_pass`),
  timestamp queries, readback, deferred destruction.
- Window target and present.
- Shader preprocessor with `#include`, defines and stage injection;
  `Shader` keeps `set_uniform_*` as a GL-only shim for now so the port can
  be done file by file.

### B. Port everything onto `gfx`
In dependency order: shader/vertex arrays/textures/framebuffers →
models and the PBR path → terrain, water, scatter, far scatter,
impostors → sky, HDR, SSAO, shadows, lights → weather (exposure,
shelter, snow, snow layer, precipitation), particles → line, plane,
text, texture renderer, debug views → engine-ui (stencil clip) →
editor (outline, previews, stats, screenshots). Afterwards no file
outside `core/gfx/backend/gl` calls `gl::`. Explicit `PassDesc`
replaces the global pass flags.

### C. Uniform blocks and SPIR-V
As built (it differs from the first plan, for less risk and an
unchanged GL baseline): the GLSL sources stay as they are, and the GL
backend compiles them as before. For Vulkan, `gfx::glsl` rewrites a
program's two stages together: all loose uniforms of both stages
become one std140 block (`FerriteParams`) whose layout it computes, so
the by-name setters (`Device::set_uniform`, which the GL backend does
with `glProgramUniform*`) write into it; loose samplers get bindings,
mapped at draw time to the texture bound on the unit the program set
for them; buffer blocks keep their slot. Everything is in descriptor
set 0, filled with push descriptors (one push set per pipeline is all
Vulkan allows; 32 descriptors are enough). `FERRITE_SHADER_DUMP=<dir>`
writes every program's sources; an ignored test rewrites and compiles
them all with `glslc` for Vulkan 1.3. Hand-designed per-frame/per-pass
blocks and push constants remain an optimisation for later.

### D. Vulkan backend
Instance/device (validation layers with `FERRITE_VK_VALIDATION=1`), swapchain,
frames in flight, `gpu-allocator`, the `gfx` resource and encoder
implementation, pipeline cache, timestamps, readback, present with the
flip. Then pass by pass to parity with GL, comparing screenshots.
Editor statistics show the backend and its GPU/CPU frame times.

As built (`core/gfx/vulkan`, feature `vulkan`; the default backend since
2026-11-20, `FERRITE_RENDERER=gl` for OpenGL, which is also fallen back to
when Vulkan cannot start):
- Commands are recorded in call order into one command buffer per frame;
  rendering begins lazily at the first draw or clear of a pass and is
  ended by copies, blits, readback, texture uploads and layout changes of
  sampled textures. Buffer uploads go into a command buffer of their own
  that runs before the frame's. Every rendering begin and transfer is
  preceded by a global memory barrier (to be made finer).
- Multisampled depth is resolved by a render pass that only resolves
  (sample 0), as copies and blits cannot read it.
- GLSL varyings are linked by name in the SPIR-V (shaderc numbers each
  stage on its own); `gl_Position` is invariant; multisampling uses GL's
  sample positions (`VK_EXT_sample_locations`).
- `FERRITE_VK_VALIDATION=1` (off by default: it costs ~4× the CPU time) turns the
  validation layer on; its messages go to the log.
- Left over against GL: alpha-tested foliage covers slightly fewer pixels
  (isolated pixels across tree crowns), cause not found yet.

### Upload staging in system memory (2026-11-21)

The per-frame staging memory that buffer and texture uploads go through
used to be `MemoryLocation::CpuToGpu`. With resizable BAR that is the GPU's
own memory behind the PCIe window; writing freshly mapped pages there ran
at ~60–100 MB/s, so loading the demo's start scene (0.7 GB and 1.1 GB of
uploads in two frames) stalled the editor for 12 s and 17 s, and each
asset browser thumbnail for ~3 s. Staging is only read by transfer copies,
so it now lives in cached system memory (`GpuToCpu`, always coherent in
gpu-allocator): the same frames take 2.5 s and 1.5 s, a thumbnail 5–100 ms.
Found with `perf record -e cpu-clock:u` (call graphs are refused at
`perf_event_paranoid=2`): `rep movsb` in libc took ~100 % of the main
thread during the stalls. `FERRITE_SPIKES` now also prints the MB staged
per slow frame.

Then the same frames were mostly JPEG and PNG decoding of model and
terrain maps, one file after the other on the main thread. Loaders now
gather the files first and decode them on all cores
(`renderer::texture::decode`): `Model::init` (external, by-name and
embedded maps), the texture assets of a model's material assets
(`material::asset::apply_to_model`) and the terrain layers. The demo's
start: 0.6 / 2.3 / 1.3 s frames → 0.37 / 1.3 / 0.8 s. What is left in them
has no single hot spot (drawing, trimesh mass properties for colliders,
the 1.1 GB of uploads).

### Loading in two steps for the scene (2026-11-21)

Measured on the demo's start (`FERRITE_SPIKES=1`, probes per component):

| frame | before (ms) | what | after (ms) |
|---|---|---|---|
| 1 | 330 | building the scene: Mannequin.fbx (230), campfire | 333 |
| 2 | 1280 | first terrain update: world from cache 150, scatter models 355 (Acer tree pack 300), the landscape script's `sync_scene` 733 | 233 (world 188) |
| 3 | 800 | the `Structure` script on 'house': 19 building parts, ~40 ms each | 112 (house 98, towns and bridges 48) |
| – | – | scatter models uploaded once read | 106 |

What changed:

1. **Map textures shared across models** (`model_materials::shared_map`):
   uploaded map textures by file, colour space and processing, held by the
   models as `Rc` and freed with the last one. The building parts share a
   few texture files; a second model with the same maps neither decodes
   nor uploads them. Files some model holds already are not decoded ahead
   either (`file_in_use`).
2. **Scatter models read in the background** (`model::background`, two
   `model-loader` threads running `PreparedModel::load`):
   `ScatterModel::load_asset_background` gives `None` until the file is
   read, then uploads it. A scatter layer is planted once all its models
   are there; until then what it planted before stays. `background::pending`
   counts the files being read: `Terrain::loading_status` reports it, and
   the demo's loading screen waits for it, so the game shows nothing
   before everything is there; at runtime the game goes on smoothly and
   the models appear when read.
3. **Model components stay blocking**: scripts (seats, anchors, bones) use
   a component's model right after making it. They gain from (1).
4. **The demo's bridges** baked their road texture (and read the stone
   maps) on the main thread the first time one was made (~0.8 s); that
   now runs on a thread of its own, and bridges wait for it (counted as
   pending, so the loading screen waits too).

What is left in the start frames: the player's Mannequin (230 ms, read
and uploaded when the scene is built), reading the world from its cache
(~190 ms), uploading the Acer tree pack (~100 ms).

### Draw submission CPU in a big city (2026-12-01)

The game's big city (thousands of procedural houses, one model of up to
a dozen meshes each) held the editor at 30–80 fps with the main thread's
render CPU at 11–13 ms. `examples/city_bench` stands in for it on the
real device, headless (a hidden window): 530 houses of 10 meshes on a
grid around a camera at street level, 24 Standard PBR materials with
maps (every eighth cut out), ray traced shadows, lamps and AO, ~134
models drawn. `CITY_BENCH_STREAM=n` adds n houses a frame instead
(flying over a city); `CITY_BENCH_SHOT` saves the last frame (pictures
before and after each change were compared: mean difference <0.01/255);
`CITY_BENCH_RT=0`, `CITY_BENCH_TAA=1`, `CITY_BENCH_UP=1` (look at the
sky), `CITY_BENCH_GPU=0` vary it. It prints the scene's render time
(wall and thread CPU), the frame, the wait for the GPU and GPU time per
pass.

| city_bench (RTX 4070 Ti, busy machine) | before | after |
|---|---|---|
| scene.render, steady, median | 5.0 ms | 2.8 ms |
| 4 houses (40 meshes) added a frame: making them | 2.7 ms | 0.9 ms |
| … frame (GPU wait) | 12.8 ms (6–10) | 4.3 ms (2) |
| 8 houses a frame: frame mean / p95 | 13.6 / 24.1 ms | 4.8 / 6.2 ms |

What changed (each its own commit):
- Ray traced scene: see docs/ray-tracing.md (prepared meshes per model,
  Fx-hashed BLAS cache by one geometry, no SipHash or graph walks per
  mesh, buffer addresses cached per storage, records copied as one).
- New BLASes of a frame built in one batch, scratch from a per-frame
  arena (`accel.rs`): the per-build scratch buffers had fragmented
  gpu-allocator's free list, whose best-fit search then took 41 % of the
  main thread while streaming, and the serialized builds ~9 ms of GPU.
- Sampler bindings: texture units are a flat list; each program keeps
  every sampler's resolved binding with what its unit held
  (`binding_epoch` covers passes, textures, samplers, targets coming or
  going). Readiness of sampled textures is checked again only when they
  or a layout changed (`layout_epoch`).
- Descriptors: a program's buffer and structure descriptors are worked
  out once per frame (`buffer_epoch`); only the descriptors that changed
  since the last push with the same layout are pushed (push descriptors
  stay until overwritten); scratch lists instead of allocations.
- Uniforms: values written as one run of bytes; `Material::bind` skips
  its loop for the program's last material; models set the bone
  identity, layouts and their transform once per model, not per mesh.
- `Model::init` no longer allocates a Vec per vertex.

Not in the bench: terrain, scatter (`gpu_instances::key_of` now uses Fx),
physics. Colliders: the engine's `PhysicsEngine::add_collider` inserts
plainly; parry's `Bvh::rebuild_range_binned` on the main thread comes
from building a `TriMesh` (with its pseudo-normals and flags, the
game's) and from rapier's broad-phase optimizer, which runs inline in
the step that removed colliders. What is left per draw is mostly the
driver's command recording and the lit programs' many descriptors.

### Scatter draws merged across blocks (2026-12-16)

Measured before in the editor (village view, High, Vulkan, RTX 4070 Ti):
5900 draws a frame, 4700 of them scatter (2348 per pass, depth prepass
and shading): 1404 landscape runs (trees, bushes, rocks; culled per cell
on the CPU, drawn directly) and 928 detail jobs (grass; culled per
instance on the GPU, drawn indirectly), each block of each chunk on its
own. Every such draw set the block's `parentTransform`,
`instanceOrigin`, `instanceExtent`, uploaded the program's whole params
block (1.2 MB a frame) and bound it. Main thread 89 % busy, ~25 % of it
recording draws.

As built (`terrain/scatter/cull.rs`, `ScatterInstances::cull_on_gpu`
and `draw_merged`):
- `Terrain::cull_scatter` hands every scatter block, landscape too, to
  the GPU cull at the start of the terrain's part of a pass. Its jobs
  (the CPU's runs of cells, tiered as before) form groups: everything
  drawn with the same program set-up (the layer's model, its look: range,
  fade, fade mode, wind, normals-up; the variant and the tier). Each
  group has one room in `visible` and one indirect command per submesh.
- The cull shader writes each kept instance unpacked: the three rows of
  its transform to the world (parent included) and the packed tail (16
  words). The vertex shader reads those (`scatterMerged` 1, locations 5,
  6, 8 and 4) instead of unpacking the six packed words per vertex. A
  workgroup's kept instances of a group take their places together, one
  atomic per group, so neighbours stay neighbours in the draw.
- The terrain draws the groups at the end of its part of the pass, by
  material; the blocks culled into them draw nothing more in that pass.
  Anything not culled (ray tracing collection, ground maps, previews, no
  compute) draws as before.
- In the depth prepass a group holds one block alone. Merged there, the
  same instances (checked by reading the counts back) took 1.3 ms
  instead of 0.85: not their order (near to far, trees or grass first,
  distance bands, the cell order kept), not their size (a 128-byte
  stride costs the same), only the size of the draws, which a group per
  block avoids. The shading and shadow passes, cheap per pixel (`EQUAL`
  after the prepass), take the groups whole.

Result at the village view: draws 5900 → ~3600 a frame (scatter in the
shading pass 2348 → 275), render CPU 7.5–8.3 → 5.1–5.5 ms, GPU 7.4–7.6
→ 7.7–7.9 ms, frame 8.7–9.1 → 8.1–8.3 ms. Screenshots before and after
differ only by clouds and wind; the GL backend draws the same.

## Verification

- `cargo test` (engine, scripts) green at every commit.
- Reference frames: the editor captures the demo scene from fixed
  editor cameras (`FERRITE_CAPTURE`), with the clock frozen, before
  stage A; after each stage the same frames are captured and compared
  per pixel (small tolerance for MSAA/precision; differences shown as
  images, not judged from numbers alone).
- Vulkan: no validation errors in a session through the demo (walk,
  drive, night, snow, editor previews).

## Open questions (for later, not blocking)

- [0,1] depth with reversed Z for the far terrain (precision), in both
  backends at once.
- Whether the GL backend should eventually also consume SPIR-V
  (`ARB_gl_spirv`) instead of GLSL text.
