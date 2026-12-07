//! The shared animation clock.
//!
//! A transition is *not* advanced per surface. There is exactly one [`Timeline`] per
//! running transition, and every output derives its progress from that one timeline.
//! Two monitors at 60 Hz and 144 Hz therefore show the same instant of the animation
//! on every frame the compositor asks for, instead of drifting apart on their own
//! frame counters.

use std::time::{Duration, Instant};

/// Easing applied to the raw 0..1 progress of a transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Easing {
    Linear,
    InQuad,
    OutQuad,
    InOutQuad,
    InCubic,
    OutCubic,
    InOutCubic,
    InSine,
    OutSine,
    InOutSine,
    InExpo,
    OutExpo,
    InOutExpo,
    OutBack,
}

impl Easing {
    pub const DEFAULT: Easing = Easing::InOutCubic;

    pub const ALL: &'static [Easing] = &[
        Easing::Linear,
        Easing::InQuad,
        Easing::OutQuad,
        Easing::InOutQuad,
        Easing::InCubic,
        Easing::OutCubic,
        Easing::InOutCubic,
        Easing::InSine,
        Easing::OutSine,
        Easing::InOutSine,
        Easing::InExpo,
        Easing::OutExpo,
        Easing::InOutExpo,
        Easing::OutBack,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Easing::Linear => "linear",
            Easing::InQuad => "in-quad",
            Easing::OutQuad => "out-quad",
            Easing::InOutQuad => "in-out-quad",
            Easing::InCubic => "in-cubic",
            Easing::OutCubic => "out-cubic",
            Easing::InOutCubic => "in-out-cubic",
            Easing::InSine => "in-sine",
            Easing::OutSine => "out-sine",
            Easing::InOutSine => "in-out-sine",
            Easing::InExpo => "in-expo",
            Easing::OutExpo => "out-expo",
            Easing::InOutExpo => "in-out-expo",
            Easing::OutBack => "out-back",
        }
    }

    pub fn from_name(name: &str) -> Option<Easing> {
        let needle = name.trim().to_ascii_lowercase().replace('_', "-");
        Easing::ALL.iter().copied().find(|e| e.name() == needle)
    }

    /// Map raw progress to eased progress. Both ends are exact.
    pub fn apply(self, t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        if t <= 0.0 {
            return 0.0;
        }
        if t >= 1.0 {
            return 1.0;
        }
        match self {
            Easing::Linear => t,
            Easing::InQuad => t * t,
            Easing::OutQuad => 1.0 - (1.0 - t) * (1.0 - t),
            Easing::InOutQuad => {
                if t < 0.5 {
                    2.0 * t * t
                } else {
                    1.0 - (-2.0 * t + 2.0).powi(2) / 2.0
                }
            }
            Easing::InCubic => t * t * t,
            Easing::OutCubic => 1.0 - (1.0 - t).powi(3),
            Easing::InOutCubic => {
                if t < 0.5 {
                    4.0 * t * t * t
                } else {
                    1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
                }
            }
            Easing::InSine => 1.0 - (t * std::f32::consts::FRAC_PI_2).cos(),
            Easing::OutSine => (t * std::f32::consts::FRAC_PI_2).sin(),
            Easing::InOutSine => -((std::f32::consts::PI * t).cos() - 1.0) / 2.0,
            Easing::InExpo => (2.0f32).powf(10.0 * t - 10.0),
            Easing::OutExpo => 1.0 - (2.0f32).powf(-10.0 * t),
            Easing::InOutExpo => {
                if t < 0.5 {
                    (2.0f32).powf(20.0 * t - 10.0) / 2.0
                } else {
                    (2.0 - (2.0f32).powf(-20.0 * t + 10.0)) / 2.0
                }
            }
            Easing::OutBack => {
                const C1: f32 = 1.70158;
                const C3: f32 = C1 + 1.0;
                let u = t - 1.0;
                1.0 + C3 * u * u * u + C1 * u * u
            }
        }
    }
}

/// One transition, shared by every output.
#[derive(Clone, Copy, Debug)]
pub struct Timeline {
    pub start: Instant,
    pub duration: Duration,
    pub easing: Easing,
}

impl Timeline {
    pub fn new(duration: Duration, easing: Easing) -> Timeline {
        Timeline { start: Instant::now(), duration, easing }
    }

    /// Raw linear progress, saturating at 1.0.
    pub fn raw(&self, now: Instant) -> f32 {
        let elapsed = now.saturating_duration_since(self.start);
        if self.duration.is_zero() {
            return 1.0;
        }
        (elapsed.as_secs_f32() / self.duration.as_secs_f32()).min(1.0)
    }

    /// Eased progress used to drive the transition.
    pub fn progress(&self, now: Instant) -> f32 {
        self.easing.apply(self.raw(now))
    }

    pub fn is_done(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.start) >= self.duration
    }

    /// Milliseconds until the transition completes.
    pub fn remaining(&self, now: Instant) -> Duration {
        self.duration.saturating_sub(now.saturating_duration_since(self.start))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn easing_ends_are_exact() {
        for e in Easing::ALL {
            assert_eq!(e.apply(0.0), 0.0, "{} start", e.name());
            assert_eq!(e.apply(1.0), 1.0, "{} end", e.name());
            // Out of range input is clamped, not extrapolated.
            assert_eq!(e.apply(-3.0), 0.0, "{} clamp low", e.name());
            assert_eq!(e.apply(7.0), 1.0, "{} clamp high", e.name());
        }
    }

    #[test]
    fn easing_names_round_trip() {
        for e in Easing::ALL {
            assert_eq!(Easing::from_name(e.name()), Some(*e));
        }
        assert_eq!(Easing::from_name("out_cubic"), Some(Easing::OutCubic));
        assert_eq!(Easing::from_name("  Linear "), Some(Easing::Linear));
        assert_eq!(Easing::from_name("nope"), None);
    }

    #[test]
    fn easing_is_monotonic() {
        for e in Easing::ALL {
            // OutBack intentionally overshoots; check it stays finite and hits the ends.
            let mut prev = e.apply(0.0);
            for i in 1..=100 {
                let v = e.apply(i as f32 / 100.0);
                assert!(v.is_finite(), "{} produced {}", e.name(), v);
                if *e != Easing::OutBack {
                    assert!(
                        v >= prev - 1e-6,
                        "{} went backwards at {i}: {prev} -> {v}",
                        e.name()
                    );
                }
                prev = v;
            }
        }
    }

    #[test]
    fn timeline_progress_clamps_at_one() {
        let mut tl = Timeline::new(Duration::from_millis(100), Easing::Linear);
        tl.start -= Duration::from_millis(250);
        let now = Instant::now();
        assert_eq!(tl.raw(now), 1.0);
        assert_eq!(tl.progress(now), 1.0);
        assert!(tl.is_done(now));
        assert_eq!(tl.remaining(now), Duration::ZERO);
    }

    #[test]
    fn zero_duration_transition_is_instant() {
        let tl = Timeline::new(Duration::ZERO, Easing::InOutCubic);
        assert_eq!(tl.progress(Instant::now()), 1.0);
        assert!(tl.is_done(Instant::now()));
    }

    #[test]
    fn mid_transition_progress_tracks_elapsed() {
        let mut tl = Timeline::new(Duration::from_millis(1000), Easing::Linear);
        tl.start -= Duration::from_millis(500);
        let p = tl.progress(Instant::now());
        assert!((p - 0.5).abs() < 0.05, "expected ~0.5, got {p}");
    }
}
