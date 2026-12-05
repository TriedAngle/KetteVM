struct Shape {
    float x;
    float y;
    float width;
    float height;
    float radius;
    float color;
    float pad0;
    float pad1;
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

[[vk::binding(0, 0)]]
StructuredBuffer<Shape> shape_buffers[];

[[vk::binding(2, 0)]]
Texture2D<float4> sampled_images[];

[[vk::binding(4, 0)]]
SamplerState samplers[];

[[vk::push_constant]]
cbuffer PC {
    MergePush pc;
}

struct VertexOutput {
    float4 position : SV_Position;
    float2 uv;
}

float smoothUnion(float a, float b, float k) {
    float h = saturate(0.5 + 0.5 * (b - a) / k);
    return lerp(b, a, h) - k * h * (1.0 - h);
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

[shader("vertex")]
VertexOutput vertexMain(uint vertex_id : SV_VertexID) {
    float2 uv = float2((vertex_id << 1) & 2, vertex_id & 2);
    VertexOutput output;
    output.position = float4(uv * 2.0 - 1.0, 0.0, 1.0);
    output.uv = uv;
    return output;
}

[shader("fragment")]
float4 fragmentMain(VertexOutput input) : SV_Target0 {
    float2 p = input.uv * float2(pc.screen_width, pc.screen_height);
    float union_distance = 100000.0;
    float nearest_distance = 100000.0;
    float second_distance = 100000.0;
    float nearest_color = 0.0;
    float second_color = 0.0;

    for (uint i = 0; i < pc.count; i++) {
        Shape shape = shape_buffers[pc.shapes][i];
        float2 half_size = float2(shape.width, shape.height) * 0.5;
        float radius = clamp(shape.radius, 0.0, min(half_size.x, half_size.y));
        float2 q = abs(p - float2(shape.x, shape.y) - half_size) - (half_size - radius);
        float distance = length(max(q, float2(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - radius;
        union_distance = smoothUnion(union_distance, distance, pc.merge_radius);

        if (distance < nearest_distance) {
            second_distance = nearest_distance;
            second_color = nearest_color;
            nearest_distance = distance;
            nearest_color = shape.color;
        } else if (distance < second_distance) {
            second_distance = distance;
            second_color = shape.color;
        }
    }

    float alpha = saturate(0.5 - union_distance);
    if (alpha <= 0.0) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }

    if (pc.glass > 0) {
        float3 blurred = sampled_images[pc.backdrop].Sample(samplers[pc.sampler], input.uv).rgb;
        float3 tint = unpackColor(pc.tint);
        float3 color = lerp(blurred, tint, pc.tint_alpha);
        float luma = dot(color, float3(0.2126, 0.7152, 0.0722));
        color = lerp(float3(luma, luma, luma), color, 1.15);
        float noise = frac(sin(dot(p, float2(12.9898, 78.233))) * 43758.5453);
        color += (noise - 0.5) * 0.012;
        return float4(color, alpha);
    }

    float blend = saturate(0.5 + 0.5 * (second_distance - nearest_distance) / 12.0);
    float3 color = lerp(unpackColor(second_color), unpackColor(nearest_color), blend);
    return float4(color, alpha);
}
