//! Animated-wallpaper plumbing for the daemon: one clock per animated
//! path, frame pushes into the painter, and the poll deadline that wakes
//! the loop for the next frame. Split out of `mod.rs`; as a submodule it
//! can still see the daemon's private state.

use std::path::Path;

use super::*;

impl Daemon {
    /// Open the animation for `path` if it is animated and not already
    /// running, pushing its first frame into the painter. Returns whether
    /// the path is animated. A path that failed to open is not retried
    /// until `ensure_animation_fresh` (i.e. the next explicit `set`).
    pub(super) fn ensure_animation(&mut self, path: &Path) -> Result<bool, String> {
        if self.animations.contains_key(path) || self.anim_failed.contains(path) {
            return Ok(self.animations.contains_key(path));
        }
        self.open_animation(path)
    }

    /// Like `ensure_animation`, but retries a previously failed path.
    /// Used by `apply` so `welp set broken.mp4` reports the error.
    pub(super) fn ensure_animation_fresh(&mut self, path: &Path) -> Result<bool, String> {
        self.anim_failed.remove(path);
        if self.animations.contains_key(path) {
            return Ok(true);
        }
        self.open_animation(path)
    }

    fn open_animation(&mut self, path: &Path) -> Result<bool, String> {
        if !crate::anim::is_animated(path) {
            return Ok(false);
        }
        // Decode at display size: a 4K60 clip scaled to the desktop box
        // costs a quarter of the pipe/upload traffic of its native frames.
        let max_scale = self
            .outputs
            .iter()
            .map(|o| o.scale.max(1) as f32)
            .reduce(f32::max)
            .unwrap_or(1.0);
        let target = (
            (self.desktop.0 * max_scale).round().max(1.0) as u32,
            (self.desktop.1 * max_scale).round().max(1.0) as u32,
        );
        // GPU backends take NV12 straight from ffmpeg (conversion in the
        // sampler/shader); the CPU backend converts itself.
        let yuv = self.painter.backend_name() != "cpu";
        let Some(mut anim) = crate::anim::Animation::open(path, Some(target), yuv)? else {
            return Ok(false);
        };
        // Video decodes on a thread: wait (bounded) for its first frame so
        // `prepare` uploads a real picture instead of trying to decode the
        // container as a still. GIFs return immediately.
        let deadline = Instant::now() + Duration::from_secs(5);
        let first = loop {
            if let Some(frame) = anim.frame_at(Instant::now())? {
                break frame;
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "timed out waiting for the first frame of {}",
                    path.display()
                ));
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        self.painter.set_live_frame(path, first.0, first.1);
        self.animations.insert(path.to_path_buf(), anim);
        Ok(true)
    }

    /// Decode and push the frame due at `now` for one path, if it changed.
    /// Returns whether a new frame was pushed. Failures are logged once and
    /// remembered in `anim_failed` so a broken animation cannot spin the
    /// event loop retrying every wakeup.
    fn refresh_animation(&mut self, path: &Path, now: Instant) -> bool {
        if !self.animations.contains_key(path) {
            match self.ensure_animation(path) {
                Ok(true) => {}
                Ok(false) => return false,
                Err(e) => {
                    eprintln!("welp: animated wallpaper {}: {e}", path.display());
                    self.anim_failed.insert(path.to_path_buf());
                    return false;
                }
            }
        }
        let result = {
            let Some(anim) = self.animations.get_mut(path) else { return false };
            anim.frame_at(now)
        };
        match result {
            Ok(Some((seq, image))) => {
                self.painter.set_live_frame(path, seq, image);
                true
            }
            Ok(None) => false,
            Err(e) => {
                eprintln!("welp: animated wallpaper {}: {e}", path.display());
                self.animations.remove(path);
                self.anim_failed.insert(path.to_path_buf());
                false
            }
        }
    }

    /// Refresh the given paths (the from/to of one output) for painting.
    pub(super) fn refresh_animation_paths(&mut self, now: Instant, paths: &[&Path]) {
        for path in paths {
            self.refresh_animation(path, now);
        }
    }

    /// Advance every running animation to `now`; returns the paths whose
    /// frame changed, so `tick` can mark their outputs dirty.
    pub(super) fn advance_animations(&mut self, now: Instant) -> Vec<PathBuf> {
        let paths: Vec<PathBuf> = self.animations.keys().cloned().collect();
        let mut changed = Vec::new();
        for path in &paths {
            if self.refresh_animation(path, now) {
                changed.push(path.clone());
            }
        }
        changed
    }

    /// Next animation frame deadline across all running animations.
    pub(super) fn next_animation_deadline(&self, now: Instant) -> Option<Instant> {
        self.animations.values().map(|a| a.next_deadline(now)).min()
    }

    /// Effective animation fps for an output (config ∘ refresh ∘ 60).
    pub(super) fn effective_fps(&self, out: &Output) -> f64 {
        self.user_config.effective_fps(&out.name, out.refresh_hz)
    }

    /// Effective transition repaint fps for an output (same fallback chain).
    pub(super) fn effective_transition_fps(&self, out: &Output) -> f64 {
        self.user_config.effective_transition_fps(&out.name, out.refresh_hz)
    }

    /// Whether the transition cap actually limits this output. When the
    /// cap is at or above the refresh rate, gating paints on our own
    /// due clock only introduces callback-phase skips (judder) with no
    /// saving — paint every callback instead.
    pub(super) fn transition_capped(&self, out: &Output) -> bool {
        if out.refresh_hz > 0 {
            return self.effective_transition_fps(out) < out.refresh_hz as f64;
        }
        // Refresh unknown (headless/VM compositors report 0): only an
        // explicitly configured cap limits. The 2ms epsilon in the call
        // sites absorbs callback-phase jitter when cap ≈ callback rate.
        self.user_config.transition_fps.is_some()
            || self
                .user_config
                .outputs
                .get(&out.name)
                .and_then(|o| o.transition_fps)
                .is_some()
    }

    /// Poll timeout for the event loop: the transition safety net (30 ms)
    /// and the next animation frame, whichever comes first; `-1` (sleep
    /// until woken) only when neither is running — a still wallpaper still
    /// costs zero wakeups.
    pub(super) fn poll_timeout_ms(&self, now: Instant) -> libc::c_int {
        let mut best: Option<i64> = None;
        if self.transition.is_some() {
            best = Some(30);
        }
        if let Some(deadline) = self.next_animation_deadline(now) {
            let ms = deadline.saturating_duration_since(now).as_millis() as i64;
            best = Some(match best {
                Some(b) => b.min(ms),
                None => ms,
            });
        }
        // Per-output pacing dues (animation caps and transition caps) can
        // be sooner than the next source frame: wake for them so a capped
        // output repaints on its own cadence, not the source's.
        for out in &self.outputs {
            let mut consider = |due: Instant| {
                let ms = due.saturating_duration_since(now).as_millis() as i64;
                best = Some(match best {
                    Some(b) => b.min(ms),
                    None => ms,
                });
            };
            for due in out.anim_due.values() {
                consider(*due);
            }
            if self.transition.is_some() {
                consider(out.transition_due);
            }
        }
        best.map(|ms| ms.min(i32::MAX as i64) as libc::c_int).unwrap_or(-1)
    }

    /// Drop animations (and remembered failures) no output references any
    /// more, so ended transitions/former wallpapers free their decoders —
    /// for video that also kills the ffmpeg child.
    pub(super) fn prune_animations(&mut self) {
        let referenced = |p: &PathBuf| {
            self.wallpaper.as_ref() == Some(p)
                || self
                    .outputs
                    .iter()
                    .any(|o| o.displayed.as_ref() == Some(p) || o.pending.as_ref() == Some(p))
        };
        self.animations.retain(|p, _| referenced(p));
        self.anim_failed.retain(|p| referenced(p));
        for out in &mut self.outputs {
            out.anim_due.retain(|p, _| self.animations.contains_key(p));
            out.presented_seq.retain(|p, _| self.animations.contains_key(p));
        }
    }
}
