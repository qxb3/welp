// slide — the old image slides out one way and the new one follows it in,
// along u_direction, as one strip that sweeps the whole desktop once. The
// image plane only changes what the strip is made of: one desktop-wide
// picture, or each panel's own pair.

void main() {
    // Driven by the directional sweep, so the seam is at the same screen
    // position in both planes and a narrow monitor takes its turn when the
    // sweep reaches it instead of rushing its own copy of the transition.
    float s = ww_sweep_dir(u_progress);
    vec2 q = ww_picture(v_uv);
    vec2 shift = ww_pic_shift(s);
    if (ww_along_pic(q) < 1.0 - s) {
        gl_FragColor = ww_from_p(q + shift);
    } else {
        gl_FragColor = ww_to_p(q + shift - ww_pic_shift(1.0));
    }
}
