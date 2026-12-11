// slide — the old image slides out one way and the new one follows it in,
// as one strip that sweeps the whole desktop once. The image plane only
// changes what the strip is made of: one desktop-wide picture, or each
// panel's own pair. Translation follows the dominant axis of u_direction
// (see ww_slide_dir): translating frame-sized pictures along a true
// diagonal would leave corner triangles neither picture covers, which
// render as stretched smears at the seam.

void main() {
    // Driven by the directional sweep, so the seam is at the same screen
    // position in both planes and a narrow monitor takes its turn when the
    // sweep reaches it instead of rushing its own copy of the transition.
    vec2 sd = ww_slide_dir();
    float s = ww_sweep_dir_d(u_progress, sd);
    vec2 q = ww_picture(v_uv);
    vec2 shift = ww_pic_shift_d(s, sd);
    if (ww_along_pic_d(q, sd) < 1.0 - s) {
        gl_FragColor = ww_from_p(q + shift);
    } else {
        gl_FragColor = ww_to_p(q + shift - ww_pic_shift_d(1.0, sd));
    }
}
