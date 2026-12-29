// Unified UI shaders for std.ui: instanced primitives, separable blur,
// blurred layer composite, SDF merge (solid & glass), and final composite.

struct Group {
    float2 offset;
    float2 pad;
    float4 clip;
}

struct UiPush {
    uint instances;
    uint instance_base;
    float screen_width;
    float screen_height;
    uint sampler;
    uint backdrop;
    float pad3;
    float pad4;
    uint groups;
    float time;
}

struct BlurPush {
    uint source;
    uint sampler;
    float texel_x;
    float texel_y;
    float dir_x;
    float dir_y;
    float sigma;
    float pad;
}

struct LayerPush {
    uint image;
    uint sampler;
    float screen_x;
    float screen_y;
    float x;
    float y;
    float width;
    float height;
    float radius;
    float pad0;
}

struct MergePush {
    uint shapes;
    uint count;
    float screen_width;
    float screen_height;
    float merge_radius;
    uint glass;
    uint backdrop;
    uint sampler;
    float tint;
    float tint_alpha;
    float pad0;
    float pad1;
}

struct CompositePush {
    uint image;
    uint sampler;
    float pad0;
    float pad1;
}

[[vk::binding(0, 0)]]
StructuredBuffer<float4> read_buffers[];

[[vk::binding(1, 0)]]
StructuredBuffer<Group> group_buffers[];

[[vk::binding(2, 0)]]
Texture2D<float4> sampled_images[];

[[vk::binding(4, 0)]]
SamplerState samplers[];

struct UiVertexOutput {
    float4 position : SV_Position;
    float2 uv;
    float2 local;
    float2 size;
    float2 shape;
    float2 inset;
    float2 world;
    float4 color;
    float4 clip;
    float mode;
    float px_range;
    float atlas;
}

struct FullscreenOutput {
    float4 position : SV_Position;
    float2 uv;
}

static const float2 corners[6] = {
    float2(0.0, 0.0),
    float2(1.0, 0.0),
    float2(0.0, 1.0),
    float2(0.0, 1.0),
    float2(1.0, 0.0),
    float2(1.0, 1.0),
};

float median3(float3 v) {
    return max(min(v.r, v.g), min(max(v.r, v.g), v.b));
}

float3 srgbToLinear(float3 c) {
    float3 low = c / 12.92;
    float3 high = pow((c + 0.055) / 1.055, float3(2.4, 2.4, 2.4));
    return lerp(low, high, step(0.04045, c));
}

float3 unpackColor(float value) {
    float red = floor(value / 65536.0) % 256.0;
    float green = floor(value / 256.0) % 256.0;
    float blue = value % 256.0;
    return srgbToLinear(float3(red, green, blue) / 255.0);
}

float roundedBoxSdf(float2 p, float2 half_size, float radius) {
    float r = clamp(radius, 0.0, min(half_size.x, half_size.y));
    float2 q = abs(p) - (half_size - r);
    return length(max(q, float2(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - r;
}

float3 frostedGlass(float3 blurred, float3 tint, float tint_alpha, float2 world_pos) {
    float3 color = lerp(blurred, tint, tint_alpha);
    float luma = dot(color, float3(0.2126, 0.7152, 0.0722));
    color = lerp(float3(luma, luma, luma), color, 1.15);
    float noise = frac(sin(dot(world_pos, float2(12.9898, 78.233))) * 43758.5453);
    return color + (noise - 0.5) * 0.012;
}

// 0.5 * erfc(x / sqrt(2)): a gaussian-blurred half-plane edge.
float gaussianEdge(float distance, float sigma) {
    float x = distance / (sigma * 1.41421356237);
    float ax = abs(x);
    float t = 1.0 / (1.0 + 0.3275911 * ax);
    float poly = t * (0.254829592 + t * (-0.284496736 + t * (1.421413741 +
        t * (-1.453152027 + t * 1.061405429))));
    float erf = 1.0 - poly * exp(-ax * ax);
    if (x < 0.0) {
        erf = -erf;
    }
    return 0.5 * (1.0 - erf);
}

float smoothUnion(float a, float b, float k) {
    float h = saturate(0.5 + 0.5 * (b - a) / k);
    return lerp(b, a, h) - k * h * (1.0 - h);
}

// Shared fullscreen triangle vertex shader used by blur, layer, merge, and composite passes.
[shader("vertex")]
FullscreenOutput fullscreenVertex(uint vertex_id : SV_VertexID) {
    float2 uv = float2((vertex_id << 1) & 2, vertex_id & 2);
    FullscreenOutput output;
    output.position = float4(uv * 2.0 - 1.0, 0.0, 1.0);
    output.uv = uv;
    return output;
}

// Instanced UI primitives (rect, MSDF glyph, shadow, rounded rect/top, backdrop glass).
[shader("vertex")]
UiVertexOutput uiVertex(
    uint vertex_id : SV_VertexID,
    uint instance_id : SV_InstanceID,
    [[vk::push_constant]] uniform UiPush pc
) {
    uint base = (instance_id + pc.instance_base) * 4u;
    float4 w0 = read_buffers[pc.instances][base + 0u];
    float4 w1 = read_buffers[pc.instances][base + 1u];
    float4 w2 = read_buffers[pc.instances][base + 2u];
    float4 w3 = read_buffers[pc.instances][base + 3u];

    float2 inst_pos = w0.xy;
    float2 inst_size = w0.zw;
    float2 inst_uv0 = w1.xy;
    float2 inst_uv1 = w1.zw;

    uint packed_atlas = uint(w3.x + 0.5);
    float px_range = float(packed_atlas & 15u);
    uint atlas = (packed_atlas >> 4) & 511u;
    uint wobble = (packed_atlas >> 13) & 7u;
    uint packed_mode = uint(w3.y + 0.5);
    uint mode = packed_mode & 7u;
    uint group_id = packed_mode >> 3;
    uint rgba = uint(w3.z + 0.5) | (uint(w3.w + 0.5) << 16);
    float4 color = float4(
        float((rgba >> 16) & 255u),
        float((rgba >> 8) & 255u),
        float(rgba & 255u),
        float((rgba >> 24) & 255u)
    ) / 255.0;

    Group group = group_buffers[pc.groups][group_id];
    float2 corner = corners[vertex_id];
    float2 p = inst_pos + group.offset + corner * inst_size;
    if (wobble > 0u) {
        p.y += sin(pc.time * 3.0 + inst_pos.x * 0.08 + inst_pos.y * 0.13) * float(wobble);
    }
    float2 ndc = float2(
        p.x / pc.screen_width * 2.0 - 1.0,
        p.y / pc.screen_height * 2.0 - 1.0
    );

    float4 clip = w2;
    clip.xy += group.offset;
    clip.zw += group.offset;
    clip.xy = max(clip.xy, group.clip.xy);
    clip.zw = min(clip.zw, group.clip.zw);

    UiVertexOutput output;
    output.position = float4(ndc, 0.0, 1.0);
    output.uv = inst_uv0 + corner * (inst_uv1 - inst_uv0);
    output.local = corner * inst_size;
    output.size = inst_size;
    output.shape = inst_uv1;
    output.inset = inst_uv0;
    output.world = p;
    output.color = color;
    output.clip = clip;
    output.mode = float(mode);
    output.px_range = px_range;
    output.atlas = float(atlas);
    return output;
}

[shader("fragment")]
float4 uiFragment(
    UiVertexOutput input,
    [[vk::push_constant]] uniform UiPush pc
) : SV_Target0 {
    if (input.world.x < input.clip.x || input.world.y < input.clip.y ||
        input.world.x >= input.clip.z || input.world.y >= input.clip.w) {
        discard;
    }

    if (input.mode > 4.5) {
        float2 half_size = input.size * 0.5;
        float dist = roundedBoxSdf(input.local - half_size, half_size, input.shape.x);
        float mask = saturate(0.5 - dist);
        if (mask <= 0.0) {
            discard;
        }
        float2 uv = input.world / float2(pc.screen_width, pc.screen_height);
        float3 blurred = sampled_images[pc.backdrop].Sample(samplers[pc.sampler], uv).rgb;
        float3 color = frostedGlass(blurred, srgbToLinear(input.color.rgb), input.color.a, input.world);
        return float4(color, mask);
    }

    if (input.mode > 1.5) {
        float2 inset = input.inset;
        float2 inner = max(input.size - inset * 2.0, float2(0.0, 0.0));
        float2 half_size = inner * 0.5;
        float2 p = input.local - inset - half_size;
        float radius = input.shape.x;
        if (input.mode > 3.5 && p.y >= 0.0) {
            radius = 0.0;
        }
        float dist = roundedBoxSdf(p, half_size, radius);
        float alpha;
        if (input.mode > 2.5) {
            alpha = saturate(0.5 - dist);
        } else {
            float sigma = max(input.shape.y * 0.5, 0.001);
            alpha = gaussianEdge(dist, sigma) * input.color.a;
        }
        return float4(srgbToLinear(input.color.rgb), alpha);
    }

    if (input.mode > 0.5) {
        float3 msd = sampled_images[uint(input.atlas + 0.5)].Sample(samplers[pc.sampler], input.uv).rgb;
        float sd = median3(msd);
        float alpha = saturate(input.px_range * (sd - 0.5) + 0.5);
        return float4(srgbToLinear(input.color.rgb), input.color.a * alpha);
    }

    return float4(srgbToLinear(input.color.rgb), input.color.a);
}

// Separable Gaussian blur pass.
[shader("fragment")]
float4 blurFragment(
    FullscreenOutput input,
    [[vk::push_constant]] uniform BlurPush pc
) : SV_Target0 {
    float2 step = float2(pc.texel_x, pc.texel_y) * float2(pc.dir_x, pc.dir_y);
    float sigma = max(pc.sigma, 0.001);
    float sigma2 = sigma * sigma;

    float4 sum = sampled_images[pc.source].Sample(samplers[pc.sampler], input.uv);
    float weight_sum = 1.0;
    int pairs = int(min(ceil(sigma * 1.5), 10.0));
    for (int i = 1; i <= pairs; i++) {
        float a = float(2 * i - 1);
        float b = a + 1.0;
        float weight = exp(-0.5 * a * a / sigma2) + exp(-0.5 * b * b / sigma2);
        float2 offset = step * (a + 0.5);
        sum += sampled_images[pc.source].Sample(samplers[pc.sampler], input.uv + offset) * weight;
        sum += sampled_images[pc.source].Sample(samplers[pc.sampler], input.uv - offset) * weight;
        weight_sum += weight * 2.0;
    }
    return sum / weight_sum;
}

// Rounded-mask composite for blurred composition layers.
[shader("fragment")]
float4 layerFragment(
    FullscreenOutput input,
    [[vk::push_constant]] uniform LayerPush pc
) : SV_Target0 {
    float4 color = sampled_images[pc.image].Sample(samplers[pc.sampler], input.uv);
    float alpha = color.a;
    if (alpha <= 0.0001) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }
    float2 half_size = float2(pc.width, pc.height) * 0.5;
    float2 p = input.uv * float2(pc.screen_x, pc.screen_y) - float2(pc.x, pc.y) - half_size;
    float dist = roundedBoxSdf(p, half_size, pc.radius);
    float mask = saturate(0.5 - dist);
    if (mask <= 0.0) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }
    return float4(color.rgb / alpha, mask);
}

// Smooth SDF union for merged solid and frosted-glass shapes.
[shader("fragment")]
float4 mergeFragment(
    FullscreenOutput input,
    [[vk::push_constant]] uniform MergePush pc
) : SV_Target0 {
    float2 p = input.uv * float2(pc.screen_width, pc.screen_height);
    float union_distance = 100000.0;
    float nearest_distance = 100000.0;
    float second_distance = 100000.0;
    float nearest_color = 0.0;
    float second_color = 0.0;

    for (uint i = 0; i < pc.count; i++) {
        uint base = i * 2u;
        float4 s0 = read_buffers[pc.shapes][base + 0u];
        float4 s1 = read_buffers[pc.shapes][base + 1u];
        float2 half_size = s0.zw * 0.5;
        float distance = roundedBoxSdf(p - s0.xy - half_size, half_size, s1.x);
        union_distance = smoothUnion(union_distance, distance, pc.merge_radius);

        if (distance < nearest_distance) {
            second_distance = nearest_distance;
            second_color = nearest_color;
            nearest_distance = distance;
            nearest_color = s1.y;
        } else if (distance < second_distance) {
            second_distance = distance;
            second_color = s1.y;
        }
    }

    float alpha = saturate(0.5 - union_distance);
    if (alpha <= 0.0) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }

    if (pc.glass > 0) {
        float3 blurred = sampled_images[pc.backdrop].Sample(samplers[pc.sampler], input.uv).rgb;
        float3 color = frostedGlass(blurred, unpackColor(pc.tint), pc.tint_alpha, p);
        return float4(color, alpha);
    }

    float blend = saturate(0.5 + 0.5 * (second_distance - nearest_distance) / 12.0);
    float3 color = lerp(unpackColor(second_color), unpackColor(nearest_color), blend);
    return float4(color, alpha);
}

// Final offscreen-to-swapchain composite pass.
[shader("fragment")]
float4 compositeFragment(
    FullscreenOutput input,
    [[vk::push_constant]] uniform CompositePush pc
) : SV_Target0 {
    return sampled_images[pc.image].Sample(samplers[pc.sampler], input.uv);
}
