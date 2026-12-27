// What the graphics card does with every triangle of egui. `opengl.rs` puts a
// few lines before this, which tell the two parts apart. The pixels are those of
// egui's own painter for OpenGL.

// A place in a large picture takes all the digits that there are.
#if defined(CORNER) || defined(GL_FRAGMENT_PRECISION_HIGH)
precision highp float;
#else
precision mediump float;
#endif

#ifdef CORNER

// Two divided by the size of the window in points.
uniform vec2 scale;
IN vec2 place;
IN vec2 uv;
IN vec4 color;
OUT vec2 at_uv;
OUT vec4 at_color;

void main() {
    gl_Position = vec4(place.x * scale.x - 1.0, 1.0 - place.y * scale.y, 0.0, 1.0);
    at_uv = uv;
    at_color = color;
}

#else

uniform sampler2D picture;
IN vec2 at_uv;
IN vec4 at_color;

// So little that nobody sees it, but slow changes of color get no stripes.
float noise(vec2 at) {
    return fract(52.9829189 * fract(dot(at, vec2(0.06711056, 0.00583715))));
}

void main() {
    vec4 color = at_color * SAMPLE(picture, at_uv);
    color.rgb += (noise(gl_FragCoord.xy) - 0.5) * 0.95 / 255.0;
    PIXEL = color;
}

#endif
