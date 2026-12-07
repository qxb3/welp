// blinds — horizontal bands sweep across the desktop, odd bands a beat behind. Band
// height is a fixed number of pixels, so the bands line up across monitors instead of
// starting over on each screen.

void main() {
    float feather = 120.0;
    float band = floor(ww_px(v_uv).y / 120.0);
    float odd = mod(band, 2.0);
    float bp = clamp(u_progress * 1.6 - odd * 0.6, 0.0, 1.0);
    float m = clamp(
        (bp * (u_desktop_size.x + feather) - ww_px(v_uv).x) / feather,
        0.0, 1.0);
    gl_FragColor = mix(ww_from(v_uv), ww_to(v_uv), m);
}
