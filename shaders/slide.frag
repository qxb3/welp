// slide — the old image slides out to the left and the new one follows it in, as one
// strip. With the desktop image plane the strip is the whole desktop, so the picture
// crosses the bezel seamlessly; with per-output images each screen scrolls its own
// pair by its own width.

void main() {
    float p = u_progress;
    // Picture space: 0..1 over this output's image, or over the desktop picture.
    vec2 uv = ww_picture(v_uv);
    if (uv.x + p < 1.0) {
        gl_FragColor = ww_from_p(uv + vec2(p, 0.0));
    } else {
        gl_FragColor = ww_to_p(uv - vec2(1.0 - p, 0.0));
    }
}
