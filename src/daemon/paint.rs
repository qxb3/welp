//! Painting: drawing outputs at the shared clock's progress, dirty
//! tracking and transition completion. Split out of `mod.rs` (state,
//! event loop, IPC) — as a submodule it can still see private fields.

use std::path::Path;

use super::*;

impl Daemon {
    /// Draw one output at the current progress of the shared clock.
    pub(super) fn paint_output(&mut self, idx: usize) {
        if idx >= self.outputs.len() {
            return;
        }
        {
            let out = &self.outputs[idx];
            if !out.configured || out.size.0 == 0 || out.size.1 == 0 {
                return;
            }
        }

        let now = Instant::now();
        let out = &self.outputs[idx];
        let Some(to) = out.pending.clone().or_else(|| out.displayed.clone()) else {
            return;
        };
        let from = if out.pending.is_some() { out.displayed.clone() } else { None };
        let (progress, time) = match &self.transition {
            Some(tl) => (
                tl.progress(now),
                now.saturating_duration_since(tl.start).as_secs_f32(),
            ),
            None => (1.0, 0.0),
        };
        let geom = self.geom_for(out);
        // Animated sources: push the frame due now (no-op for stills and
        // for animated paths whose frame has not advanced).
        {
            let mut paths: Vec<&Path> = vec![to.as_path()];
            if let Some(f) = &from {
                paths.push(f.as_path());
            }
            self.refresh_animation_paths(now, &paths);
        }
        let scene = Scene {
            from: from.as_deref(),
            to: &to,
            progress,
            transition: &self.transition_name,
            time,
            geom,
            desktop_size: self.desktop,
            plane: self.plane,
            origin_px: self.origin_px,
            direction: self.direction_vec,
        };

        // Debug aid: snapshot the frame once per 25% of the transition.
        let bucket = (progress.clamp(0.0, 1.0) * 4.0).floor() as i32;
        let dump = self.dump_dir.as_ref().and_then(|dir| {
            let out = &self.outputs[idx];
            if bucket > out.last_dump_bucket {
                Some(dir.join(format!("{}-p{:03}.png", out.label(), bucket * 25)))
            } else {
                None
            }
        });

        // Timestamp before the draw, and the draw's own cost after it: pacing and
        // per-frame backend cost then come out of one log.
        let frame_ns = if self.frame_log.is_some() {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        } else {
            0
        };

        let animating = self.transition.is_some();
        // Pacing intervals for this paint's dues (config caps; see
        // config.rs). Computed before the mutable borrow below.
        let anim_paths: Vec<PathBuf> = [Some(to.clone()), from.clone()]
            .into_iter()
            .flatten()
            .filter(|p| self.animations.contains_key(p))
            .collect();
        let anim_interval = Duration::from_secs_f64(1.0 / self.effective_fps(&self.outputs[idx]));
        let trans_interval =
            Duration::from_secs_f64(1.0 / self.effective_transition_fps(&self.outputs[idx]));
        let trans_capped = self.transition_capped(&self.outputs[idx]);
        let presented_now: Vec<(PathBuf, u64)> = anim_paths
            .iter()
            .filter_map(|p| {
                self.animations
                    .get(p)
                    .and_then(|a| a.last_seq())
                    .map(|seq| (p.clone(), seq))
            })
            .collect();
        let out = &mut self.outputs[idx];
        if animating && out.callback_since.is_none() {
            out.surface.frame(&self.qh, OutputId(out.id));
            out.callback_since = Some(now);
        }
        // Transition fps cap: repaint at most this often per output. The
        // frame callback above is already re-requested, so the next vsync
        // re-evaluates; mask progress is clock-based, so capping paints
        // steps the mask instead of freezing it. Skipped entirely when
        // the cap is at/above refresh (gating then only phase-skips
        // half the callbacks); a 2ms tolerance absorbs clock jitter
        // when the cap is just below refresh.
        if animating
            && trans_capped
            && now + Duration::from_millis(2) < out.transition_due
        {
            return;
        }
        if dump.is_some() {
            out.last_dump_bucket = bucket;
        }

        let paint_start = std::time::Instant::now();
        let painted = self.painter.paint(out.id, &scene, dump.as_deref());
        let paint_us = paint_start.elapsed().as_micros();
        match painted {
            Ok(Some(buffer)) => {
                let (bw, bh) = geom.buffer_size();
                out.surface.attach(Some(&buffer), 0, 0);
                out.surface.damage_buffer(0, 0, bw, bh);
                out.surface.commit();
            }
            Ok(None) => {}
            Err(e) => eprintln!("welp: paint failed: {e}"),
        }
        out.needs_paint = false;
        for p in &anim_paths {
            out.anim_due.insert(p.clone(), now + anim_interval);
        }
        for (p, seq) in &presented_now {
            out.presented_seq.insert(p.clone(), *seq);
        }
        if animating {
            out.transition_due = now + trans_interval;
        }
        let label = self.outputs[idx].label();

        if let Some(path) = &self.frame_log {
            use std::io::Write as _;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = writeln!(f, "{label}\t{frame_ns}\t{progress:.4}\t{paint_us}");
            }
        }
    }

    pub(super) fn paint_dirty(&mut self) {
        for idx in 0..self.outputs.len() {
            if self.outputs[idx].needs_paint {
                self.paint_output(idx);
            }
        }
    }

    pub(super) fn finish_transition(&mut self) {
        for out in &mut self.outputs {
            if let Some(pending) = out.pending.take() {
                out.displayed = Some(pending);
            }
        }
        self.transition = None;
        self.prune_animations();
    }

    /// Drive the animation from wall-clock time. Callbacks normally call
    /// [`Daemon::paint_output`] directly; this is the safety net for compositors that
    /// stop sending frame callbacks (for example when the surface is occluded).
    pub(super) fn tick(&mut self) {
        let now = Instant::now();
        // Animated wallpapers advance on their own clock even when nothing
        // else wakes the loop; repaint whichever outputs show a new frame.
        // Push any newly decoded frames into the painters first.
        let _ = self.advance_animations(now);
        // Mark outputs whose presented sequence lags the live frame and
        // whose animation slot is due. Keying off the sequence (not off
        // advance's return value) matters: a frame presented into the
        // live texture must not lose its dirty signal just because the
        // due check raced it by a millisecond — that halved the
        // presented rate whenever cap == source fps.
        for out in &mut self.outputs {
            for p_opt in [&out.displayed, &out.pending] {
                let Some(p) = p_opt else { continue };
                let Some(seq) = self.animations.get(p).and_then(|a| a.last_seq()) else {
                    continue;
                };
                if out.presented_seq.get(p) == Some(&seq) {
                    continue;
                }
                if out.anim_due.get(p).map(|t| now >= *t).unwrap_or(true) {
                    out.needs_paint = true;
                }
            }
        }
        match self.transition {
            None => self.paint_dirty(),
            Some(tl) => {
                let done = tl.is_done(now);
                if done {
                    for out in &mut self.outputs {
                        out.needs_paint = true;
                    }
                }
                for idx in 0..self.outputs.len() {
                    let out = &self.outputs[idx];
                    if !out.configured {
                        continue;
                    }
                    let stalled = match out.callback_since {
                        Some(since) => now.saturating_duration_since(since) > Duration::from_millis(50),
                        None => true,
                    };
                    let cap_due = now + Duration::from_millis(2) >= out.transition_due;
                    let due_ok = !self.transition_capped(out) || cap_due;
                    // When frame callbacks stop (occluded surface) the safety net
                    // watches the transition's due cadence too: buffer-release
                    // events from our own commits wake poll immediately, so
                    // painting on every stalled wakeup would spin the loop.
                    let stalled_due = stalled && cap_due;
                    if (out.needs_paint && due_ok) || stalled_due {
                        self.paint_output(idx);
                    }
                }
                if done {
                    self.finish_transition();
                }
            }
        }
    }
}
