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

[[vk::binding(2, 0)]]
Texture2D<float4> sampled_images[];

[[vk::binding(4, 0)]]
SamplerState samplers[];

[[vk::push_constant]]
cbuffer PC {
    BlurPush pc;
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
    float2 step = float2(pc.texel_x, pc.texel_y) * float2(pc.dir_x, pc.dir_y);
    float sigma = max(pc.sigma, 0.001);
    float sigma2 = sigma * sigma;

    // Linear sampling pairs two adjacent taps, halving fetches for the
    // same 20px kernel radius.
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
