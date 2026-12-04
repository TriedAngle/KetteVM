struct Instance {
    float2 pos;
    float2 size;
    float2 uv0;
    float2 uv1;
    float4 clip;
    float px_atlas;
    float group_mode;
    float color_lo;
    float color_hi;
}

struct Group {
    float2 offset;
    float2 pad;
    float4 clip;
}

struct PushData {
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

[[vk::binding(0, 0)]]
StructuredBuffer<Instance> instance_buffers[];

[[vk::binding(1, 0)]]
StructuredBuffer<Group> group_buffers[];

[[vk::binding(2, 0)]]
Texture2D<float4> sampled_images[];

[[vk::binding(4, 0)]]
SamplerState samplers[];

[[vk::push_constant]]
cbuffer PC {
    PushData pc;
}

struct VertexOutput {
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

[shader("vertex")]
VertexOutput vertexMain(uint vertex_id : SV_VertexID, uint instance_id : SV_InstanceID) {
    Instance instance = instance_buffers[pc.instances][instance_id + pc.instance_base];

    uint packed_atlas = uint(instance.px_atlas + 0.5);
    float px_range = float(packed_atlas & 15u);
    uint atlas = (packed_atlas >> 4) & 511u;
    uint wobble = (packed_atlas >> 13) & 7u;
    uint packed_mode = uint(instance.group_mode + 0.5);
    uint mode = packed_mode & 7u;
    uint group_id = packed_mode >> 3;
    uint rgba = uint(instance.color_lo + 0.5) | (uint(instance.color_hi + 0.5) << 16);
    float4 color = float4(
        float((rgba >> 16) & 255u),
        float((rgba >> 8) & 255u),
        float(rgba & 255u),
        float((rgba >> 24) & 255u)
    ) / 255.0;

    Group group = group_buffers[pc.groups][group_id];
    float2 corner = corners[vertex_id];
    float2 p = instance.pos + group.offset + corner * instance.size;
    if (wobble > 0u) {
        float amplitude = float(wobble);
        p.y += sin(pc.time * 3.0 + instance.pos.x * 0.08 + instance.pos.y * 0.13) * amplitude;
    }
    float2 ndc = float2(
        p.x / pc.screen_width * 2.0 - 1.0,
        p.y / pc.screen_height * 2.0 - 1.0
    );

    float4 clip = instance.clip;
    clip.xy += group.offset;
    clip.zw += group.offset;
    clip.xy = max(clip.xy, group.clip.xy);
    clip.zw = min(clip.zw, group.clip.zw);

    VertexOutput output;
    output.position = float4(ndc, 0.0, 1.0);
    output.uv = instance.uv0 + corner * (instance.uv1 - instance.uv0);
    output.local = corner * instance.size;
    output.size = instance.size;
    output.shape = instance.uv1;
    output.inset = instance.uv0;
    output.world = p;
    output.color = color;
    output.clip = clip;
    output.mode = float(mode);
    output.px_range = px_range;
    output.atlas = float(atlas);
    return output;
}

[shader("fragment")]
float4 fragmentMain(VertexOutput input) : SV_Target0 {
    if (input.world.x < input.clip.x || input.world.y < input.clip.y ||
        input.world.x >= input.clip.z || input.world.y >= input.clip.w) {
        discard;
    }

    if (input.mode > 4.5) {
        float2 halfSize = input.size * 0.5;
        float2 p = input.local - halfSize;
        float radius = clamp(input.shape.x, 0.0, min(halfSize.x, halfSize.y));
        float2 q = abs(p) - (halfSize - radius);
        float dist = length(max(q, float2(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - radius;
        float mask = saturate(0.5 - dist);
        if (mask <= 0.0) {
            discard;
        }

        float2 screen = float2(pc.screen_width, pc.screen_height);
        float2 uv = input.world / screen;
        float4 blurred = sampled_images[pc.backdrop].Sample(samplers[pc.sampler], uv);
        float3 tint = srgbToLinear(input.color.rgb);
        float3 color = lerp(blurred.rgb, tint, input.color.a);
        float luma = dot(color, float3(0.2126, 0.7152, 0.0722));
        color = lerp(float3(luma, luma, luma), color, 1.15);

        float noise = frac(sin(dot(input.world, float2(12.9898, 78.233))) * 43758.5453);
        color += (noise - 0.5) * 0.012;
        return float4(color, mask);
    }

    if (input.mode > 1.5) {
        float2 inset = input.inset;
        float2 inner = max(input.size - inset * 2.0, float2(0.0, 0.0));
        float2 halfSize = inner * 0.5;
        float2 p = input.local - inset - halfSize;
        float radius = clamp(input.shape.x, 0.0, min(halfSize.x, halfSize.y));
        if (input.mode > 3.5) {
            radius = p.y < 0.0 ? radius : 0.0;
        }
        float2 q = abs(p) - (halfSize - radius);
        float dist = length(max(q, float2(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - radius;
        float alpha;
        if (input.mode > 2.5) {
            alpha = saturate(0.5 - dist);
        } else {
            // CSS-style blur radius: standard deviation is half the radius.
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
