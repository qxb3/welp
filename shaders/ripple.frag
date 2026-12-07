// ripple — a radial wave from u_origin refracts the old image as the new one floods
// in behind it. Distances and displacement are in desktop pixels, so the rings stay
// round on a wide desktop and travel from one monitor into the next.

void main() {
    float dist = ww_dist(v_uv);
    vec2 d = ww_px(v_uv) - u_origin;
    float len = max(length(d), 0.0001);
    // Amplitude fades in and out so both endpoints are clean frames.
    float amp = 0.035 * sin(u_progress * 3.14159265);
    float wave = sin(dist * 18.0 - u_progress * 12.0) * amp;
    vec2 shift = (d / len) * wave * u_radius / max(u_desktop_size, vec2(1.0));
    vec4 a = ww_from(v_uv + shift);
    float m = smoothstep(0.0, 0.25, u_progress * 1.35 - dist);
    gl_FragColor = mix(a, ww_to(v_uv), m);
}
