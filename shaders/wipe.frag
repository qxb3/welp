// wipe — one soft edge sweeps the whole desktop along u_direction, so it
// crosses monitor borders instead of restarting on each screen. The feather
// is in pixels along the travel axis, which keeps the edge the same
// thickness whatever the desktop size or direction.

void main() {
    float feather = 120.0;
    float span = ww_dir_span();
    float m = clamp(
        (u_progress * (span + feather) - ww_along(v_uv) * span) / feather,
        0.0, 1.0);
    gl_FragColor = mix(ww_from(v_uv), ww_to(v_uv), m);
}
