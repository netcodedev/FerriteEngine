# Render CPU optimisation — resume notes (delete when done)

Branch feat/m3-houses. Bench: `cargo build --release -p ferrite --example city_bench`,
run `target/release/examples/city_bench 530 10 24 400` (needs the display; hidden window).
Profile: `perf record -e cpu-clock:u -F 4000` on the bench (scratchpad).

Baseline (530 houses x 10 parts, 24 materials, RT on): scene.render median 5.17 ms.

Done:
1. RT collect: Fx-hashed BLAS cache by one geometry, Fx surface records, opacity
   sources / look params precomputed per graph, buffer addresses cached -> 4.27 ms.

Next: vulkan sampler_bindings / push_descriptors / set_uniform per draw; draw_meshes_as
per-mesh allocs + pipeline desc per model; Material::bind; streaming costs (BLAS builds
per frame budget, physics inserts) asked by the lead.
