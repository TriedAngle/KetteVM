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

[[vk::binding(2, 0)]]
Texture2D<float4> sampled_images[];

[[vk::binding(4, 0)]]
SamplerState samplers[];

[[vk::push_constant]]
cbuffer PC {
    LayerPush pc;
}

struct VertexOutput {
    float4 position : SV_Position;
    float2 uv;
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
    float4 color = sampled_images[pc.image].Sample(samplers[pc.sampler], input.uv);
    float alpha = color.a;
    if (alpha <= 0.0001) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }

    float2 half_size = float2(pc.width, pc.height) * 0.5;
    float2 p = input.uv * float2(pc.screen_x, pc.screen_y) - float2(pc.x, pc.y) - half_size;
    float radius = clamp(pc.radius, 0.0, min(half_size.x, half_size.y));
    float2 q = abs(p) - (half_size - radius);
    float dist = length(max(q, float2(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - radius;
    float mask = saturate(0.5 - dist);
    if (mask <= 0.0) {
        return float4(0.0, 0.0, 0.0, 0.0);
    }
    return float4(color.rgb / alpha, mask);
}
