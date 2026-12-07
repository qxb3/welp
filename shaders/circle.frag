// circle — one circle growing from u_origin across the whole desktop. It is round in
// pixels (ww_dist works in desktop pixels), so a wide setup does not turn it into an
// oval, and it keeps expanding into the next monitor after leaving the first one.

void main() {
    float dist = ww_dist(v_uv);
    float m = smoothstep(0.0, 1.0, clamp((u_progress * 1.15 - dist) / 0.15, 0.0, 1.0));
    gl_FragColor = mix(ww_from(v_uv), ww_to(v_uv), m);
}
