// wipe — one soft edge sweeps the whole desktop from left to right, so it crosses
// monitor borders instead of restarting on each screen. The feather is in pixels,
// which keeps the edge the same thickness whatever the desktop size.

void main() {
    float feather = 120.0;
    float m = clamp(
        (u_progress * (u_desktop_size.x + feather) - ww_px(v_uv).x) / feather,
        0.0, 1.0);
    gl_FragColor = mix(ww_from(v_uv), ww_to(v_uv), m);
}
