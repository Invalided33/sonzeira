// What the graphics card does with every triangle of egui. `build.rs` compiles
// this. The pixels are those of egui's own painter for OpenGL.

cbuffer Screen : register(b0) {
    // Two divided by the size of the window in points.
    float2 scale;
};
Texture2D picture : register(t0);
SamplerState smooth : register(s0);

struct Corner {
    float4 place : SV_Position;
    float2 uv : UV;
    float4 color : COLOR;
};

Corner corner(float2 place : PLACE, float2 uv : UV, float4 color : COLOR) {
    Corner made;
    made.place = float4(place.x * scale.x - 1, 1 - place.y * scale.y, 0, 1);
    made.uv = uv;
    made.color = color;
    return made;
}

// So little that nobody sees it, but slow changes of color get no stripes.
float noise(float2 at) {
    return frac(52.9829189 * frac(dot(at, float2(0.06711056, 0.00583715))));
}

float4 pixel(Corner at) : SV_Target {
    float4 color = at.color * picture.Sample(smooth, at.uv);
    color.rgb += (noise(at.place.xy) - 0.5) * 0.95 / 255;
    return color;
}
