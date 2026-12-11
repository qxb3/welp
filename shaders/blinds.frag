// blinds — bands sweep across the desktop along u_direction, odd bands a
// beat behind. Band index comes from the perpendicular coordinate, so the
// bands turn with the direction (horizontal travel = horizontal bands as
// before; vertical travel = vertical bands). Band height is a fixed number
// of pixels, so the bands line up across monitors instead of starting over
// on each screen.

void main() {
    float feather = 120.0;
    float band = floor(ww_perp(v_uv) / 120.0);
    float odd = mod(band, 2.0);
    float bp = clamp(u_progress * 1.6 - odd * 0.6, 0.0, 1.0);
    float span = ww_dir_span();
    float m = clamp(
        (bp * (span + feather) - ww_along(v_uv) * span) / feather,
        0.0, 1.0);
    gl_FragColor = mix(ww_from(v_uv), ww_to(v_uv), m);
}
