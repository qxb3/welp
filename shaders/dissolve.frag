// dissolve — per-pixel noise threshold. The noise lives in desktop pixels, so the
// grain is continuous across monitor borders instead of repeating per screen.

void main() {
    float n = ww_hash(floor(ww_px(v_uv)));
    // 1.12 rather than 1.0 so every speck has landed by the final frame.
    float m = clamp((u_progress * 1.12 - n) / 0.12, 0.0, 1.0);
    gl_FragColor = mix(ww_from(v_uv), ww_to(v_uv), m);
}
