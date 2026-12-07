// fade — straight cross-dissolve, the same on every monitor.

void main() {
    gl_FragColor = mix(ww_from(v_uv), ww_to(v_uv), smoothstep(0.0, 1.0, u_progress));
}
