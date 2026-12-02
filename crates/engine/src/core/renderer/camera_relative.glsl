// Camera-relative clip space (`renderer/camera_relative.rs`, see
// docs/camera-relative-rendering.md). `gfx::Program` puts this after the
// `#version` line of every stage that calls `clipFromWorld` or reads
// `cameraOrigin`.
//
// `viewProjection` maps positions relative to `cameraOrigin` (the camera's
// eye). The subtraction runs on world positions while they are exact and
// the projection on numbers of metres, so depth keeps its precision
// kilometres from the world's origin.
uniform mat4 viewProjection;
uniform vec3 cameraOrigin;

vec4 clipFromWorld(vec3 worldPos) {
    return viewProjection * vec4(worldPos - cameraOrigin, 1.0);
}
