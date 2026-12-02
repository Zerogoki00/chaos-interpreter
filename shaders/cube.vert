#version 450

layout(location = 0) in vec3 inPos;
layout(location = 1) in vec2 inUv;

layout(push_constant) uniform CubeTransform {
    vec4 row0;
    vec4 row1;
    vec4 row2;
    vec4 row3;
} pc;

layout(location = 0) out vec2 fragUv;

void main() {
    // Native D3D9 row-vector multiplication: p_clip = [pos, 1] * (View * Proj).
    vec4 clip = inPos.x * pc.row0 + inPos.y * pc.row1 + inPos.z * pc.row2 + pc.row3;
    // Flip Y from D3D9 (+Y up) to Vulkan (+Y down); Z is already in [0, w].
    gl_Position = vec4(clip.x, -clip.y, clip.z, clip.w);
    fragUv = inUv;
}
