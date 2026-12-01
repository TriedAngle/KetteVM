struct CompositePush {
    uint image;
    uint sampler;
    float pad0;
    float pad1;
}

[[vk::binding(2, 0)]]
Texture2D<float4> sampled_images[];

[[vk::binding(4, 0)]]
SamplerState samplers[];

[[vk::push_constant]]
cbuffer PC {
    CompositePush pc;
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
    return sampled_images[pc.image].Sample(samplers[pc.sampler], input.uv);
}
