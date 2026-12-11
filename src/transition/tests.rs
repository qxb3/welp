//! CPU-reference tests for the presets: endpoints, planes, canvases.

use super::*;

fn buffers(w: usize, h: usize) -> (Vec<u8>, Vec<u8>) {
    let from: Vec<u8> = (0..w * h)
        .flat_map(|_| [10u8, 20, 30, 255])
        .collect();
    let to: Vec<u8> = (0..w * h)
        .flat_map(|_| [200u8, 210, 220, 255])
        .collect();
    (from, to)
}

/// Non-uniform images, so transitions that resample (slide, zoom, ripple) actually
/// change pixels instead of re-reading a constant colour.
fn gradient_buffers(w: usize, h: usize) -> (Vec<u8>, Vec<u8>) {
    let mut from = Vec::with_capacity(w * h * 4);
    let mut to = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            from.extend_from_slice(&[(x * 4 % 256) as u8, (y * 9 % 256) as u8, 30, 255]);
            to.extend_from_slice(&[(200 - (x * 3 % 200)) as u8, (210 - (y * 5 % 210)) as u8, 220, 255]);
        }
    }
    (from, to)
}

/// Render one whole desktop in a single pass (the reference any multi-monitor
/// render must reproduce when its outputs are stitched back together).
#[allow(clippy::too_many_arguments)]
fn render(
    kind: Builtin,
    canvas: &Canvas,
    p: f32,
    from: &[u8],
    to: &[u8],
    src_w: usize,
    src_h: usize,
    w: usize,
    h: usize,
) -> Vec<u8> {
    let mut dst = vec![0u8; w * h * 4];
    blend_rows(kind, canvas, p, from, to, src_w, src_h, w, h, 0, h, &mut dst, Order::Rgba);
    dst
}

#[test]
fn every_builtin_has_a_shader_and_a_name() {
    for b in Builtin::ALL {
        assert!(!b.glsl().trim().is_empty(), "{} has no glsl", b.name());
        assert!(b.glsl().contains("void main"), "{} glsl has no main", b.name());
        assert_eq!(Builtin::from_name(b.name()), Some(*b));
    }
    assert_eq!(Builtin::from_name("Blinds"), Some(Builtin::Blinds));
    assert_eq!(Builtin::from_name("dissolve"), Some(Builtin::Dissolve));
    assert_eq!(Builtin::from_name(""), None);
}

#[test]
fn endpoints_are_exact_for_every_preset() {
    let (w, h) = (16usize, 9usize);
    let (from, to) = buffers(w, h);
    let canvas = Canvas::single(w, h);
    for b in Builtin::ALL {
        let out = render(*b, &canvas, 0.0, &from, &to, w, h, w, h);
        for px in out.chunks_exact(4) {
            assert_eq!(px, [10, 20, 30, 255], "{} at p=0", b.name());
        }
        let out = render(*b, &canvas, 1.0, &from, &to, w, h, w, h);
        for px in out.chunks_exact(4) {
            assert_eq!(px, [200, 210, 220, 255], "{} at p=1", b.name());
        }
    }
}

#[test]
fn mid_transition_blends_both_images() {
    let (w, h) = (32usize, 18usize);
    let (from, to) = gradient_buffers(w, h);
    let canvas = Canvas::single(w, h);
    for b in Builtin::ALL {
        let out = render(*b, &canvas, 0.5, &from, &to, w, h, w, h);
        let mut changed = 0;
        for (i, px) in out.chunks_exact(4).enumerate() {
            assert_eq!(px[3], 255, "{} left a transparent pixel", b.name());
            let same_from = px == &from[i * 4..i * 4 + 4];
            let same_to = px == &to[i * 4..i * 4 + 4];
            if !same_from && !same_to {
                changed += 1;
            }
        }
        assert!(
            changed > 0,
            "{} output was byte-identical to one of its inputs mid-transition",
            b.name()
        );
    }
}

#[test]
fn every_row_is_written_for_partial_slices() {
    let (w, h) = (8usize, 6usize);
    let (from, to) = gradient_buffers(w, h);
    let canvas = Canvas::single(w, h);
    let mut dst = vec![0u8; w * h * 4];
    // Exactly how the CPU backend splits a frame over threads: each thread gets
    // only its own rows, so offsets must be relative to y0.
    let half = 3 * w * 4;
    {
        let (top, bottom) = dst.split_at_mut(half);
        blend_rows(Builtin::Fade, &canvas, 0.5, &from, &to, w, h, w, h, 0, 3, top, Order::Rgba);
        blend_rows(Builtin::Fade, &canvas, 0.5, &from, &to, w, h, w, h, 3, 6, bottom, Order::Rgba);
    }
    for px in dst.chunks_exact(4) {
        assert_eq!(px[3], 255);
        assert_ne!(px, [0, 0, 0, 0]);
    }
    let single = render(Builtin::Fade, &canvas, 0.5, &from, &to, w, h, w, h);
    assert_eq!(dst, single);
}

#[test]
fn threaded_split_matches_single_thread_for_every_preset() {
    let (w, h) = (24usize, 16usize);
    let (from, to) = gradient_buffers(w, h);
    let canvas = Canvas::single(w, h);
    for b in Builtin::ALL {
        for p in [0.0f32, 0.37, 0.5, 0.82, 1.0] {
            let single = render(*b, &canvas, p, &from, &to, w, h, w, h);

            let mut split = vec![0u8; w * h * 4];
            let step = 5 * w * 4;
            let mut y = 0;
            for chunk in split.chunks_mut(step) {
                let rows = chunk.len() / (w * 4);
                blend_rows(
                    *b, &canvas, p, &from, &to, w, h, w, h, y, y + rows, chunk, Order::Rgba,
                );
                y += rows;
            }
            assert_eq!(single, split, "{} at p={p} differs when split", b.name());
        }
    }
}

/// The point of this module: rendering each monitor separately and stitching the
/// frames must reproduce a single desktop-sized render pixel for pixel. A preset
/// computed from per-output coordinates would disagree right at the seam.
#[test]
fn stitched_outputs_match_a_single_desktop_render() {
    let (dw, dh) = (96usize, 40usize);
    // Deliberately different sizes and a vertical offset, like a real setup.
    let panels = [(0usize, 0usize, 64usize, 24usize), (64, 16, 32, 24)];
    let (from, to) = gradient_buffers(dw, dh);

    // Presets that only mix (no resampling), so a per-output crop of the same
    // picture yields the same pixels as the desktop plane.
    let mixers = [
        Builtin::Fade,
        Builtin::Wipe,
        Builtin::Circle,
        Builtin::Dissolve,
        Builtin::Blinds,
    ];

    let origin_px = Canvas::desktop_centre((dw as f32, dh as f32));
    let mut full = Canvas::single(dw, dh);
    full.plane = Plane::Desktop;
    full.origin_px = origin_px;

    for b in Builtin::ALL {
        for p in [0.0f32, 0.2, 0.5, 0.8, 1.0] {
            let single = render(*b, &full, p, &from, &to, dw, dh, dw, dh);

            for plane in [Plane::Desktop, Plane::PerOutput] {
                if plane == Plane::PerOutput && !mixers.contains(b) {
                    continue; // resampling presets may read outside a panel
                }
                let mut stitched = vec![0u8; dw * dh * 4];
                let mut covered = vec![false; dw * dh];
                for (px, py, pw, ph) in panels {
                    let canvas = Canvas {
                        origin: (px as f32, py as f32),
                        size: (pw as f32, ph as f32),
                        desktop: (dw as f32, dh as f32),
                        scale: 1.0,
                        plane,
                        origin_px,
                        direction: (1.0, 0.0),
                    };
                    // The desktop plane samples the shared picture; the per-output
                    // plane samples that panel's own 1:1 crop of it.
                    let (f, t, sw, sh) = match plane {
                        Plane::Desktop => (from.clone(), to.clone(), dw, dh),
                        Plane::PerOutput => (
                            slice(&from, dw, px, py, pw, ph),
                            slice(&to, dw, px, py, pw, ph),
                            pw,
                            ph,
                        ),
                    };
                    let mut frame = vec![0u8; pw * ph * 4];
                    blend_rows(
                        *b, &canvas, p, &f, &t, sw, sh, pw, ph, 0, ph, &mut frame, Order::Rgba,
                    );
                    blit(&frame, pw, ph, &mut stitched, dw, px, py);
                    for row in 0..ph {
                        for col in 0..pw {
                            covered[(py + row) * dw + px + col] = true;
                        }
                    }
                }

                for y in 0..dh {
                    for x in 0..dw {
                        if !covered[y * dw + x] {
                            continue;
                        }
                        let i = (y * dw + x) * 4;
                        // Sampling a panel-sized crop and a desktop-sized image
                        // can differ by a rounding step; geometry must not.
                        for c in 0..3 {
                            let d = stitched[i + c].abs_diff(single[i + c]);
                            assert!(
                                d <= 2,
                                "{} ({:?}) at p={p}: pixel {x},{y} channel {c} differs \
                                 from the single-desktop render by {d} ({} vs {})",
                                b.name(),
                                plane,
                                stitched[i + c],
                                single[i + c]
                            );
                        }
                    }
                }
            }
        }
    }
}

/// 1:1 copy of a rectangle of the desktop image.
fn slice(src: &[u8], dw: usize, x: usize, y: usize, w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![0u8; w * h * 4];
    for row in 0..h {
        let si = ((y + row) * dw + x) * 4;
        out[row * w * 4..(row + 1) * w * 4].copy_from_slice(&src[si..si + w * 4]);
    }
    out
}

fn blit(src: &[u8], sw: usize, sh: usize, dst: &mut [u8], dw: usize, x: usize, y: usize) {
    for row in 0..sh {
        let si = row * sw * 4;
        let di = ((y + row) * dw + x) * 4;
        dst[di..di + sw * 4].copy_from_slice(&src[si..si + sw * 4]);
    }
}

#[test]
fn circle_reaches_every_corner_and_is_a_circle() {
    // A circle at the desktop centre must be finished at the farthest corner and
    // must keep a round shape on a wide desktop (pixel space, not uv space).
    let (dw, dh) = (200usize, 100usize);
    let canvas = Canvas {
        origin: (0.0, 0.0),
        size: (dw as f32, dh as f32),
        desktop: (dw as f32, dh as f32),
        scale: 1.0,
        plane: Plane::Desktop,
        origin_px: Canvas::desktop_centre((dw as f32, dh as f32)),
        direction: (1.0, 0.0),
    };
    assert!((canvas.max_radius() - (100.0f32 * 100.0 + 50.0 * 50.0).sqrt()).abs() < 0.5);

    let (from, to) = buffers(dw, dh);
    let out = render(Builtin::Circle, &canvas, 1.0, &from, &to, dw, dh, dw, dh);
    assert!(out.chunks_exact(4).all(|p| p == [200, 210, 220, 255]));

    // At 25% the revealed radius should be equal along +x and +y (round, not oval).
    let out = render(Builtin::Circle, &canvas, 0.25, &from, &to, dw, dh, dw, dh);
    let is_new = |x: usize, y: usize| out[(y * dw + x) * 4] == 200;
    let mut rx = 0;
    while 100 + rx < dw && is_new(100 + rx, 50) {
        rx += 1;
    }
    let mut ry = 0;
    while 50 + ry < dh && is_new(100, 50 + ry) {
        ry += 1;
    }
    assert!(
        (rx as i32 - ry as i32).abs() <= 2,
        "circle is not round: {rx} px across, {ry} px down"
    );
    assert!(rx > 10, "circle did not grow");
    // And it must not be clipped into a per-output shape: the left half mirrors.
    let mut lx = 0;
    while 100 - lx > 0 && is_new(100 - lx, 50) {
        lx += 1;
    }
    assert!((lx as i32 - rx as i32).abs() <= 2, "circle is lopsided: {lx} vs {rx}");
}

#[test]
fn origin_specs_parse_and_resolve() {
    assert_eq!(OriginSpec::parse("center").unwrap(), OriginSpec::Center);
    assert_eq!(OriginSpec::parse("TOP_LEFT").unwrap(), OriginSpec::TopLeft);
    assert_eq!(OriginSpec::parse("rand").unwrap(), OriginSpec::Random);
    assert_eq!(OriginSpec::parse("cursor").unwrap(), OriginSpec::Cursor);
    assert_eq!(OriginSpec::parse("300,20").unwrap(), OriginSpec::Point(300.0, 20.0));
    assert!(OriginSpec::parse("nope").is_err());
    assert!(OriginSpec::parse("300").is_err());

    let desktop = (2560.0, 2520.0);
    assert_eq!(OriginSpec::Center.resolve(desktop, None, 1), (1280.0, 1260.0));
    assert_eq!(OriginSpec::TopLeft.resolve(desktop, None, 1), (0.5, 0.5));
    assert_eq!(
        OriginSpec::BottomRight.resolve(desktop, None, 1),
        (2559.5, 2519.5)
    );
    assert_eq!(
        OriginSpec::Cursor.resolve(desktop, Some((10.0, 20.0)), 1),
        (10.0, 20.0)
    );
    assert_eq!(
        OriginSpec::Cursor.resolve(desktop, None, 1),
        (1280.0, 1260.0),
        "cursor falls back to the centre"
    );
    // Random stays on the desktop and differs between seeds.
    let a = OriginSpec::Random.resolve(desktop, None, 7);
    let b = OriginSpec::Random.resolve(desktop, None, 8);
    assert!(a.0 >= 0.0 && a.0 <= 2560.0 && a.1 >= 0.0 && a.1 <= 2520.0);
    assert_ne!(a, b);
}

#[test]
fn plane_parsing_is_forgiving() {
    assert_eq!(Plane::parse("desktop"), Some(Plane::Desktop));
    assert_eq!(Plane::parse("PER-OUTPUT"), Some(Plane::PerOutput));
    assert_eq!(Plane::parse("each"), Some(Plane::PerOutput));
    assert_eq!(Plane::parse("banana"), None);
    assert_eq!(Plane::default(), Plane::PerOutput);
}

/// The direct (nearest) read used by the mixing presets must land on exactly the
/// pixel the bilinear sampler would return, including for an output that is not at
/// the desktop origin.
#[test]
fn direct_pixel_path_reads_the_right_source_pixels() {
    // Wide enough that the wipe's 120 px feather leaves both a fully-old and a
    // fully-new region inside the output.
    let (dw, dh) = (2000usize, 100usize);
    let (from, to) = gradient_buffers(dw, dh);
    let (ow, oh) = (200usize, 60usize);
    let (ox, oy) = (900usize, 20usize);
    let canvas = Canvas {
        origin: (ox as f32, oy as f32),
        size: (ow as f32, oh as f32),
        desktop: (dw as f32, dh as f32),
        scale: 1.0,
        plane: Plane::Desktop,
        origin_px: Canvas::desktop_centre((dw as f32, dh as f32)),
        direction: (1.0, 0.0),
    };
    assert!(canvas.pixel_aligned());

    // A wipe at p=0.1 is still fully "old" across this output, so every pixel must
    // be the source pixel at the matching desktop position.
    let mut out = vec![0u8; ow * oh * 4];
    blend_rows(
        Builtin::Wipe, &canvas, 0.1, &from, &to, dw, dh, ow, oh, 0, oh, &mut out, Order::Rgba,
    );
    for y in 0..oh {
        for x in 0..ow {
            let si = ((oy + y) * dw + ox + x) * 4;
            let di = (y * ow + x) * 4;
            assert_eq!(
                &out[di..di + 4],
                &from[si..si + 4],
                "wipe old region wrong at {x},{y}"
            );
        }
    }

    // At p=0.5 the right part of the output is fully new: exact copy of `to`.
    let mut out = vec![0u8; ow * oh * 4];
    blend_rows(
        Builtin::Wipe, &canvas, 0.5, &from, &to, dw, dh, ow, oh, 0, oh, &mut out, Order::Rgba,
    );
    // Wipe m == 1 where px <= p*(dw+120) - 120.
    let fully_new_before = 0.5 * (dw as f32 + 120.0) - 120.0;
    let mut checked = 0;
    for y in 0..oh {
        for x in 0..ow {
            let px = ox as f32 + x as f32 + 0.5;
            if px > fully_new_before {
                continue;
            }
            let si = ((oy + y) * dw + ox + x) * 4;
            let di = (y * ow + x) * 4;
            assert_eq!(&out[di..di + 4], &to[si..si + 4], "wipe new region wrong at {x},{y}");
            checked += 1;
        }
    }
    assert!(checked > 1000, "test did not cover the new region");

    // Per-output plane: the source is the output's own crop, indexed from 0.
    let mut per = canvas;
    per.plane = Plane::PerOutput;
    let (from_small, to_small) = gradient_buffers(ow, oh);
    let mut small = vec![0u8; ow * oh * 4];
    blend_rows(
        Builtin::Wipe, &per, 0.1, &from_small, &to_small, ow, oh, ow, oh, 0, oh, &mut small,
        Order::Rgba,
    );
    for i in (0..small.len()).step_by(4) {
        assert_eq!(
            &small[i..i + 4],
            &from_small[i..i + 4],
            "per-output indexing wrong at byte {i}"
        );
    }
}

/// The slide has to be one sweep across the desktop in both planes: with a panel
/// that does not start at the desktop's left edge, the edge must arrive at the same
/// screen position as a desktop-wide slide puts it, and nothing may move before it
/// gets there. Panels used to run the whole transition themselves, so a narrow
/// monitor finished before the sweep reached it.
#[test]
fn per_output_slide_rides_the_desktop_sweep() {
    let (dw, dh) = (2560usize, 120usize);
    let (ow, oh) = (1920usize, 120usize);
    let ox = 320.0f32;
    let canvas = Canvas {
        origin: (ox, 0.0),
        size: (ow as f32, oh as f32),
        desktop: (dw as f32, dh as f32),
        scale: 1.0,
        plane: Plane::PerOutput,
        origin_px: (ox + ow as f32 / 2.0, oh as f32 / 2.0),
        direction: (1.0, 0.0),
    };
    let (from, to) = (vec![0u8; ow * oh * 4], vec![255u8; ow * oh * 4]);

    for p in [0.0, 0.1, 0.3, 0.5, 0.7, 0.9, 1.0] {
        let mut out = vec![0u8; ow * oh * 4];
        blend_rows(
            Builtin::Slide, &canvas, p, &from, &to, ow, oh, ow, oh, 0, oh, &mut out,
            Order::Rgba,
        );
        // Desktop column the edge sits at, and where that lands on this panel.
        let edge = (1.0 - p) * dw as f32;
        let local = edge - ox;
        if local <= 0.0 || local >= ow as f32 {
            let want = if local <= 0.0 { 255 } else { 0 };
            assert!(
                out.iter().step_by(4).all(|&v| v == want),
                "p={p}: edge at desktop x {edge} is off this panel, so it must be all {want}"
            );
        } else {
            let x = (0..ow)
                .find(|x| out[x * 4] >= 128)
                .expect("edge on this panel, so part of it is new");
            assert!(
                (x as f32 - local).abs() <= 1.5,
                "p={p}: edge at panel x {x}, desktop sweep puts it at {local}"
            );
        }
    }
}

/// Inside its turn the panel scrolls its own pair at 1:1, so no column is smeared:
/// the bug this pins down clamped most of a panel to a single edge column.
#[test]
fn per_output_slide_scrolls_one_panel_width() {
    let (ow, oh) = (300usize, 100usize);
    let ramp = |tint: u8| -> Vec<u8> {
        let mut img = Vec::with_capacity(ow * oh * 4);
        for y in 0..oh {
            for x in 0..ow {
                let u = (x * 255 / (ow - 1)) as u8;
                let v = (y * 255 / (oh - 1)) as u8;
                img.extend_from_slice(&[u, v, tint, 255]);
            }
        }
        img
    };
    let (from, to) = (ramp(20), ramp(240));
    // Panel at the desktop's left edge, one third of its width: the sweep arrives at
    // p = 2/3 and clears the panel at p = 1, so 5/6 is halfway through its turn.
    let canvas = Canvas {
        origin: (0.0, 0.0),
        size: (ow as f32, oh as f32),
        desktop: (900.0, 100.0),
        scale: 1.0,
        plane: Plane::PerOutput,
        origin_px: (150.0, 50.0),
        direction: (1.0, 0.0),
    };

    let p = 5.0 / 6.0;
    let mut out = vec![0u8; ow * oh * 4];
    blend_rows(
        Builtin::Slide, &canvas, p, &from, &to, ow, oh, ow, oh, 0, oh, &mut out, Order::Rgba,
    );

    // The seam sits at local x = 1 - q: left of it the old picture's right half
    // scrolls at 1:1 (output x shows source x + q*ow), right of it the new picture's
    // left half comes in the same way.
    let q = canvas.sweep(p);
    assert!((q - 0.5).abs() < 1e-4, "5/6 of the desktop is half of this panel's turn");
    let shift = (q * ow as f32) as usize;
    let seam = ow - shift;
    for y in 0..oh {
        for x in 0..ow {
            let (src, sx) = if x < seam { (&from, x + shift) } else { (&to, x - seam) };
            let di = (y * ow + x) * 4;
            let si = (y * ow + sx) * 4;
            for c in 0..3 {
                let d = out[di + c].abs_diff(src[si + c]);
                assert!(
                    d <= 2,
                    "slide at {x},{y} channel {c}: {} is not the scroll of {} ({d} off)",
                    out[di + c],
                    src[si + c]
                );
            }
        }
    }
}

#[test]
fn per_output_canvas_maps_to_its_own_crop() {
    // Second monitor of a wide desktop: local uv 0 maps to its own left edge.
    let canvas = Canvas {
        origin: (1280.0, 0.0),
        size: (1024.0, 768.0),
        desktop: (2304.0, 768.0),
        scale: 1.0,
        plane: Plane::PerOutput,
        origin_px: Canvas::desktop_centre((2304.0, 768.0)),
        direction: (1.0, 0.0),
    };
    let (u, v) = canvas.desktop_uv(0.0, 0.0);
    assert!((u - 1280.5 / 2304.0).abs() < 1e-6);
    let (su, sv) = canvas.source_uv((u, v));
    assert!(su.abs() < 1e-3 && sv.abs() < 1e-3);
    // Desktop plane samples the shared picture instead.
    let mut d = canvas;
    d.plane = Plane::Desktop;
    assert!((d.source_uv((u, v)).0 - u).abs() < 1e-6);
}

/// All numeric literals appearing in a shader body, parsed (so `120.0`, `1e-4`
/// style spellings compare equal to their CPU constants regardless of format).
fn shader_literals(source: &str) -> Vec<f32> {
    let mut out = Vec::new();
    let bytes = source.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_digit()
                    || bytes[i] == b'.'
                    || bytes[i] == b'e'
                    || bytes[i] == b'-'
                    || bytes[i] == b'E'
                    || bytes[i] == b'+')
            {
                // Stop an exponent sign from swallowing a following operator:
                // a sign is only part of the number right after `e`/`E`.
                if (bytes[i] == b'-' || bytes[i] == b'+')
                    && !(bytes[start..i].ends_with(b"e") || bytes[start..i].ends_with(b"E"))
                {
                    break;
                }
                i += 1;
            }
            if let Ok(v) = source[start..i].parse::<f32>() {
                out.push(v);
            }
        } else {
            i += 1;
        }
    }
    out
}

/// The presets exist twice (GLSL + scalar), so every shared numeric parameter
/// is pinned to the literal in its `.frag` counterpart. Changing only one
/// side — the classic drift — fails here in both directions.
#[test]
fn shared_parameters_match_shader_literals() {
    let cases: &[(Builtin, &[f32])] = &[
        (Builtin::Wipe, &[FEATHER_PX]),
        (Builtin::Circle, &[CIRCLE_OVERSHOOT, CIRCLE_FEATHER]),
        (Builtin::Dissolve, &[DISSOLVE_OVERSHOOT, DISSOLVE_FEATHER]),
        (
            Builtin::Ripple,
            &[
                RIPPLE_AMP,
                RIPPLE_FREQ,
                RIPPLE_SPEED,
                RIPPLE_EDGE,
                RIPPLE_SPAN,
                RIPPLE_MIN_LEN,
            ],
        ),
        (Builtin::Zoom, &[ZOOM_PUSH, ZOOM_FROM, ZOOM_SETTLE]),
        (Builtin::Blinds, &[FEATHER_PX, BAND_PX, BLINDS_SPAN, BLINDS_LAG]),
    ];
    for (kind, params) in cases {
        let literals = shader_literals(kind.glsl());
        for param in *params {
            assert!(
                literals.iter().any(|v| (v - param).abs() < 1e-9),
                "{}: CPU parameter {param} has no matching literal in its shader",
                kind.name()
            );
        }
    }
}

/// Mid-transition behaviour (not just endpoints): with solid source colours,
/// every frame of every preset must (a) keep each channel between the two
/// source colours — a selection/mix of the two images can never overshoot —
/// and (b) converge monotonically toward the new image as progress grows.
#[test]
fn mid_transition_converges_monotonically_for_every_preset() {
    let (w, h) = (32usize, 18usize);
    let (from, to) = buffers(w, h);
    let canvas = Canvas::single(w, h);
    let steps = [0.0f32, 0.25, 0.5, 0.75, 1.0];
    for kind in Builtin::ALL {
        let mut prev_distance = f64::INFINITY;
        for p in steps {
            let out = render(*kind, &canvas, p, &from, &to, w, h, w, h);
            let mut distance = 0f64;
            for px in out.chunks_exact(4) {
                for (c, &ch) in px.iter().enumerate().take(3) {
                    let v = ch as i32;
                    // from = [10,20,30], to = [200,210,220] per channel.
                    assert!(
                        (10 + 10 * c as i32) <= v && v <= (200 + 10 * c as i32),
                        "{} p={p}: channel {c} = {v} overshoots the source colours",
                        kind.name()
                    );
                    distance += (v - (200 + 10 * c as i32)).abs() as f64;
                }
                assert_eq!(px[3], 255, "{} p={p}: transparent pixel", kind.name());
            }
            assert!(
                distance <= prev_distance + 1e-9,
                "{}: distance to target went {} -> {} at p={p}",
                kind.name(),
                prev_distance,
                distance
            );
            prev_distance = distance;
        }
        assert_eq!(prev_distance, 0.0, "{}: never reaches the new image", kind.name());
    }
}

/// Both GLSL dialects (GLES2 and Vulkan) must carry the identical `ww_hash`
/// body, since the CPU reference replicates exactly one algorithm.
#[test]
fn gl_and_vk_preambles_share_the_same_hash() {
    fn hash_body(source: &str) -> &str {
        let start = source.find("float ww_hash").expect("ww_hash present");
        let brace = source[start..].find("{\n").unwrap() + start + 2;
        let end = source[brace..].find("\n}").unwrap() + brace;
        source[brace..end].trim()
    }
    assert_eq!(
        hash_body(SHADER_PREAMBLE),
        hash_body(SHADER_PREAMBLE_VK),
        "ww_hash differs between the GLES2 and Vulkan preambles"
    );
}

#[test]
fn direction_parses_names_angles_vectors_and_roundtrips() {
    let r = |s: &str| DirectionSpec::parse(s).unwrap().resolve(1);
    assert_eq!(r("right"), (1.0, 0.0));
    assert_eq!(r("Left"), (-1.0, 0.0));
    assert_eq!(r("DOWN"), (0.0, 1.0));
    assert_eq!(r("up"), (0.0, -1.0));
    let d = std::f32::consts::FRAC_1_SQRT_2;
    assert!((r("down-right").0 - d).abs() < 1e-6 && (r("down-right").1 - d).abs() < 1e-6);
    assert!((r("nw").0 + d).abs() < 1e-6 && (r("nw").1 + d).abs() < 1e-6);
    // Angle syntax: degrees clockwise from +x in y-down space.
    assert!((r("45deg").0 - d).abs() < 1e-6 && (r("45deg").1 - d).abs() < 1e-6);
    assert!((r("-90deg").0).abs() < 1e-6 && (r("-90deg").1 + 1.0).abs() < 1e-6);
    assert!((r("270deg").1 + 1.0).abs() < 1e-6);
    // Raw vectors normalize.
    assert!((r("3,4").0 - 0.6).abs() < 1e-6 && (r("3,4").1 - 0.8).abs() < 1e-6);
    assert!(DirectionSpec::parse("0,0").is_err());
    assert!(DirectionSpec::parse("sideways").is_err());
    assert_eq!(r(""), (1.0, 0.0)); // empty means the default, like OriginSpec
    // name() round-trips through parse().
    for spec in [
        DirectionSpec::Right,
        DirectionSpec::DownLeft,
        DirectionSpec::Angle(33.0),
        DirectionSpec::Angle(-12.5),
        DirectionSpec::Vector(0.6, -0.8),
        DirectionSpec::Random,
    ] {
        let again = DirectionSpec::parse(&spec.name()).unwrap();
        let (ax, ay) = spec.resolve(7);
        let (bx, by) = again.resolve(7);
        assert!((ax - bx).abs() < 1e-3 && (ay - by).abs() < 1e-3, "{spec:?} via {}", spec.name());
    }
    // Random always resolves to a unit vector.
    for seed in 1..32u64 {
        let (x, y) = DirectionSpec::Random.resolve(seed);
        assert!((x * x + y * y - 1.0).abs() < 1e-6, "seed {seed}");
    }
}

#[test]
fn directional_canvas_math_matches_shader_definitions() {
    // Down: along is the y fraction; perp counts pixels from the right edge.
    let mut c = Canvas::single(200, 100);
    c.direction = (0.0, 1.0);
    assert!(c.dir_along((0.5, 0.0)).abs() < 1e-6);
    assert!((c.dir_along((0.5, 1.0)) - 1.0).abs() < 1e-6);
    assert!((c.dir_along((0.5, 0.25)) - 0.25).abs() < 1e-6);
    assert!((c.dir_perp((0.0, 0.5)) - 200.0).abs() < 1e-4);
    assert!(c.dir_perp((1.0, 0.5)).abs() < 1e-4);
    assert!((c.dir_span() - 100.0).abs() < 1e-4);

    // Rightward sweep_dir reduces to the legacy sweep() on a panel canvas.
    let c = Canvas {
        origin: (320.0, 0.0),
        size: (1920.0, 120.0),
        desktop: (2560.0, 120.0),
        scale: 1.0,
        plane: Plane::PerOutput,
        origin_px: (0.0, 0.0),
        direction: (1.0, 0.0),
    };
    for p in [0.0, 0.1, 0.37, 0.5, 0.9, 1.0] {
        assert!((c.sweep_dir(p) - c.sweep(p)).abs() < 1e-6, "p={p}");
    }
    // Leftward: the same panel takes its turn mirrored.
    let mut l = c;
    l.direction = (-1.0, 0.0);
    assert!(l.sweep_dir(0.0).abs() < 1e-6);
    assert!((l.sweep_dir(1.0) - 1.0).abs() < 1e-6);
    assert!((l.sweep_dir(0.5) - 0.5).abs() < 1e-6);

    // Slide snaps to the dominant axis (diagonal translation of frame-sized
    // pictures would leave clamp-stretched corner triangles at the seam).
    let mut c = Canvas::single(64, 64);
    c.direction = (0.6, 0.8);
    assert_eq!(c.slide_dir(), (0.0, 1.0));
    c.direction = (0.8, 0.6);
    assert_eq!(c.slide_dir(), (1.0, 0.0));
    c.direction = (-0.3, -0.95);
    assert_eq!(c.slide_dir(), (0.0, -1.0));
    c.direction = (0.0, -1.0);
    assert_eq!(c.slide_dir(), (0.0, -1.0));
}

#[test]
fn wipe_and_blinds_follow_direction_on_cpu() {
    let (from, to) = (vec![10u8; 64 * 64 * 4], {
        let mut v = vec![0u8; 64 * 64 * 4];
        for px in v.chunks_exact_mut(4) {
            px.copy_from_slice(&[200, 210, 220, 255]);
        }
        v
    });
    let red = |img: &[u8], x: usize, y: usize| img[(y * 64 + x) * 4] as i32;

    // Downward wipe at p=0.25: top is revealing, bottom is still old.
    let mut c = Canvas::single(64, 64);
    c.direction = (0.0, 1.0);
    let out = render(Builtin::Wipe, &c, 0.25, &from, &to, 64, 64, 64, 64);
    assert!(red(&out, 32, 0) > red(&out, 32, 63) + 30, "down wipe gradient");
    assert_eq!(red(&out, 32, 63), 10);

    // Leftward wipe mirrors it horizontally: the reveal travels left, so it
    // starts at the right edge (along=0 there) and the left edge is still old.
    c.direction = (-1.0, 0.0);
    let out = render(Builtin::Wipe, &c, 0.25, &from, &to, 64, 64, 64, 64);
    assert!(red(&out, 63, 32) > red(&out, 0, 32) + 30, "left wipe gradient");
    assert_eq!(red(&out, 0, 32), 10);

    // Downward blinds on a wide canvas: bands run vertically (perp = x), odd
    // bands lag. At p=0.5 the far-right band (even) is done, the odd band
    // near the left-centre is mid-sweep.
    let (w, h) = (256usize, 256usize);
    let from2 = vec![10u8; w * h * 4];
    let mut to2 = vec![0u8; w * h * 4];
    for px in to2.chunks_exact_mut(4) {
        px.copy_from_slice(&[200, 210, 220, 255]);
    }
    let mut c = Canvas::single(w, h);
    c.direction = (0.0, 1.0);
    let out = render(Builtin::Blinds, &c, 0.5, &from2, &to2, w, h, w, h);
    let at = |x: usize, y: usize| out[(y * w + x) * 4] as i32;
    assert_eq!(at(255, 10), 200, "even band finished");
    let mid = at(120, 10);
    assert!(mid > 10 && mid < 200, "odd band mid-sweep, got {mid}");
}
