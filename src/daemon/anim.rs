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
        let Some(mut anim) = crate::anim::Animation::open(path)? else {
            return Ok(false);
        };
        if let Some((seq, image)) = anim.frame_at(Instant::now())? {
            self.painter.set_live_frame(path, seq, image);
        }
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
    }
}
