layout (location = 0) in vec3 position;
layout (location = 1) in vec3 normal;
layout (location = 2) in vec2 texCoords;
// Per-instance attributes: the instance packed into six words (see
// `terrain/scatter/packed.rs`), its position relative to the box of its
// block (`instanceOrigin`, `instanceExtent`).
layout (location = 3) in uvec4 instanceWords;
layout (location = 4) in uvec2 instanceTail;
uniform vec3 instanceOrigin;
uniform vec3 instanceExtent;
// Culled on the GPU and drawn together across blocks (`cull`,
// `scatterMerged` 1): each instance comes unpacked, the rows of its
// transform to the world (parent included) at 5, 6 and 8, its packed tail
// at 4 as above; the words at 3 and the frame uniforms are not read.
layout (location = 5) in vec4 instanceRow0;
layout (location = 6) in vec4 instanceRow1;
layout (location = 8) in vec4 instanceRow2;
uniform int scatterMerged;
// RGBA, 8 bits each (white where the file has none).
layout (location = 7) in uint vertexColor;

uniform mat4 parentTransform;
// Detail instances (grass): the camera's x and z, the range they are
// planted to, and the share of it at its end over which they fade away. A
// range of 0: not a detail instance. They shrink about their base, or with
// `fadeThin` each vanishes whole at its own point of the fade (a number of
// its own, from where it stands), so they thin out.
uniform vec4 detailFade;
uniform int fadeThin;
// The depth-only program (`depth_pass`) runs this shader too; the shading
// pass tests LEQUAL against the prepass' depth.
invariant gl_Position;

// The instance's transform, as `Placement::matrix` builds it: moved to
// its base, leaned from upright onto its up vector (the shortest arc),
// turned about its own upright axis and scaled.
// The box's origin and extent come as arguments (the uniforms', or the
// merged job's frame), named as the uniforms they hide.
mat4 unpackInstance(uvec4 w, uvec2 tail, vec3 instanceOrigin, vec3 instanceExtent) {
    vec2 xz = unpackUnorm2x16(w.x);
    float y = unpackUnorm2x16(w.y).x;
    vec3 base = instanceOrigin + vec3(xz.x, y, xz.y) * instanceExtent;
    float yaw = float(w.y >> 16u) * (6.2831853 / 65536.0);
    // Octahedral, y the axis whose upper half lies inside.
    vec2 o = unpackSnorm2x16(w.z);
    vec3 up = vec3(o.x, 1.0 - abs(o.x) - abs(o.y), o.y);
    if (up.y < 0.0) {
        vec2 s = vec2(o.x < 0.0 ? -1.0 : 1.0, o.y < 0.0 ? -1.0 : 1.0);
        up.xz = (1.0 - abs(o.yx)) * s;
    }
    up = normalize(up);
    // Shortest arc from +y to `up`: axis y × up, half angle from 1 + y·up.
    vec4 q = up.y < -0.999999 ? vec4(1.0, 0.0, 0.0, 0.0) : normalize(vec4(up.z, 0.0, -up.x, 1.0 + up.y));
    float qx = q.x, qy = q.y, qz = q.z, qw = q.w;
    mat3 lean = mat3(
        1.0 - 2.0 * (qy * qy + qz * qz), 2.0 * (qx * qy + qz * qw), 2.0 * (qx * qz - qy * qw),
        2.0 * (qx * qy - qz * qw), 1.0 - 2.0 * (qx * qx + qz * qz), 2.0 * (qy * qz + qx * qw),
        2.0 * (qx * qz + qy * qw), 2.0 * (qy * qz - qx * qw), 1.0 - 2.0 * (qx * qx + qy * qy));
    float c = cos(yaw), s = sin(yaw);
    mat3 turn = mat3(c, 0.0, -s, 0.0, 1.0, 0.0, s, 0.0, c);
    vec2 sxy = unpackHalf2x16(w.w);
    float sz = unpackHalf2x16(tail.x).x;
    mat3 m = lean * turn * mat3(sxy.x, 0.0, 0.0, 0.0, sxy.y, 0.0, 0.0, 0.0, sz);
    return mat4(vec4(m[0], 0.0), vec4(m[1], 0.0), vec4(m[2], 0.0), vec4(base, 1.0));
}

// After the material's vertex code (`materialWorldOffset`), which moves
// the vertices (the wind among others).
void main() {
    Tint = vec3(unpackHalf2x16(instanceTail.x).y, unpackHalf2x16(instanceTail.y));
    mat4 modelTransform;
    if (scatterMerged == 1) {
        modelTransform = transpose(mat4(instanceRow0, instanceRow1, instanceRow2, vec4(0.0, 0.0, 0.0, 1.0)));
    } else {
        modelTransform = parentTransform * unpackInstance(instanceWords, instanceTail, instanceOrigin, instanceExtent);
    }
    vec3 pivot = (modelTransform * vec4(0.0, 0.0, 0.0, 1.0)).xyz;
    float shrink = 1.0;
    if (detailFade.z > 0.0) {
        vec2 base = pivot.xz;
        float start = detailFade.z * (1.0 - clamp(detailFade.w, 0.0, 1.0));
        float d = distance(base, detailFade.xy);
        // No fade share: a hard edge (smoothstep is undefined for equal
        // edges).
        float left = start < detailFade.z ? 1.0 - smoothstep(start, detailFade.z, d) : (d < detailFade.z ? 1.0 : 0.0);
        if (fadeThin == 1) {
            // Culled on the GPU, what thins away is left out there (`cull`).
            float own = fract(sin(dot(base, vec2(12.9898, 78.233))) * 43758.5453);
            shrink = scatterMerged == 1 || own < left ? 1.0 : 0.0;
        } else {
            shrink = left;
        }
    }
    vec4 worldPos = modelTransform * vec4(position * shrink, 1.0);
    // Inverse transpose: the parent entity may be scaled non-uniformly.
    // Written as the cofactor matrix over the determinant, which is the
    // same matrix for a fraction of what `inverse` costs per vertex.
    mat3 m = mat3(modelTransform);
    vec3 c0 = cross(m[1], m[2]);
    Normal = (mat3(c0, cross(m[2], m[0]), cross(m[0], m[1])) * normal) / dot(m[0], c0);
    MaterialInputs i;
    i.worldPos = worldPos.xyz;
    i.normal = normalize(Normal);
    i.objectNormal = normal;
    i.uv = texCoords;
    i.color = unpackUnorm4x8(vertexColor);
    i.objectPos = position;
    i.pivot = pivot;
    i.tint = Tint;
    worldPos.xyz += materialWorldOffset(i);
    gl_Position = clipFromWorld(worldPos.xyz);
    WorldPos = worldPos.xyz;
    TexCoords = texCoords;
    VertexColor = i.color;
    ObjectPos = position;
    PivotPos = pivot;
}
