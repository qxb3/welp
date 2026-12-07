// slide — the old image slides out to the left and the new one follows it in, as one
// strip that sweeps the whole desktop once. The image plane only changes what the strip
// is made of: one desktop-wide picture, or each panel's own pair.

void main() {
    // Driven by the desktop-wide sweep, so the edge is at the same screen position in
    // both planes and a narrow monitor takes its turn when the sweep reaches it instead
    // of rushing its own copy of the transition.
    float p = ww_sweep(u_progress);
    vec2 uv = ww_picture(v_uv) + vec2(p, 0.0);
    if (uv.x < 1.0) {
        gl_FragColor = ww_from_p(uv);
    } else {
        gl_FragColor = ww_to_p(uv - vec2(1.0, 0.0));
    }
}
