// zoom — the old image pushes towards the viewer, the new one settles from 1.15x.
// Both scale about the centre of the desktop, so the push is one motion rather than
// one per screen.

void main() {
    float p = u_progress;
    vec2 centre = u_desktop_size * 0.5;
    vec2 pxy = ww_px(v_uv);
    float za = 1.0 + 0.25 * p;
    float zb = 1.15 - 0.15 * p;
    vec4 a = ww_from((centre + (pxy - centre) / za) / u_desktop_size);
    vec4 b = ww_to((centre + (pxy - centre) / zb) / u_desktop_size);
    gl_FragColor = mix(a, b, smoothstep(0.0, 1.0, p * 1.15));
}
