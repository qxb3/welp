// slide — the old image slides out to the left and the new one follows it in, as one
// plane. With the desktop image plane the picture crosses the bezel seamlessly; with
// per-output images each screen slides its own copy in lockstep.

void main() {
    float p = u_progress;
    if (v_uv.x + p < 1.0) {
        gl_FragColor = ww_from(v_uv + vec2(p, 0.0));
    } else {
        gl_FragColor = ww_to(v_uv - vec2(1.0 - p, 0.0));
    }
}
