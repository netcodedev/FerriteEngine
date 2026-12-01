# Render CPU optimisation — resume notes (delete when done)

Branch feat/m3-houses. Bench: `cargo build --release -p ferrite --example city_bench`,
run `target/release/examples/city_bench 530 10 24 400` (needs the display; hidden window).
Profile: `perf record -e cpu-clock:u -F 4000` on the bench (scratchpad).

Baseline (530 houses x 10 parts, 24 materials, RT on): scene.render median 5.17 ms.

Done:
1. RT collect: Fx-hashed BLAS cache by one geometry, Fx surface records, opacity
   sources / look params precomputed per graph, buffer addresses cached -> 4.27 ms.

2. Sampler bindings cached per program/unit, flat units -> 3.85 ms.
3. Models keep prepared RT meshes (material revision key) -> 3.50 ms.
4. Draw loop hoists per-model work; Material::bind same-material fast path -> 3.33 ms.
5. Streaming (CITY_BENCH_STREAM=4): BLAS scratch arena + batched builds: frame 12.3 -> 4.4 ms.
6. Model::init no Vec per vertex: making 4 houses 1.31 -> 0.90 ms.
Physics: engine wrapper inserts plainly; parry rebuild_range_binned comes from rapier's
broad-phase optimizer (inline when colliders were removed that step) and TriMesh building.

Next (old list): vulkan sampler_bindings / push_descriptors / set_uniform per draw; draw_meshes_as
per-mesh allocs + pipeline desc per model; Material::bind; streaming costs (BLAS builds
per frame budget, physics inserts) asked by the lead.
