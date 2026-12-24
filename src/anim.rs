//! Time-based animation values. Nothing here owns a timer: the app calls
//! `tick(dt)` once per frame while anything still reports that it is moving.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, Ordering};

static ENABLED: AtomicBool = AtomicBool::new(true);

/// When off, every value goes straight to its target.
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

fn clean(dt: f32) -> f32 {
    if dt.is_finite() { dt.max(0.0) } else { 0.0 }
}

/// A critically damped spring, solved exactly, so the path does not depend on
/// the frame rate. It never passes its target.
pub struct Spring {
    value: f32,
    target: f32,
    velocity: f32,
    speed: f32,
    rest: f32,
}

impl Spring {
    pub fn new(v: f32) -> Self {
        Self::with_speed(v, 18.0)
    }

    /// Higher is snappier; about 6 / speed seconds to look settled.
    pub fn with_speed(v: f32, speed: f32) -> Self {
        Spring { value: v, target: v, velocity: 0.0, speed: speed.max(1.0), rest: 0.001 }
    }

    pub fn value(&self) -> f32 {
        self.value
    }

    pub fn target(&self) -> f32 {
        self.target
    }

    pub fn set(&mut self, target: f32) {
        if !target.is_finite() || target == self.target {
            return;
        }
        self.target = target;
        if !enabled() {
            return self.jump(target);
        }
        let d = self.value - target;
        // Close enough to be invisible, whether the value is in pixels or 0..1.
        self.rest = (d.abs() * 0.001).clamp(0.0001, 0.1);
        // Arriving faster than this would carry it past the target.
        let limit = -self.speed * d;
        self.velocity = if d > 0.0 { self.velocity.max(limit) } else { self.velocity.min(limit) };
    }

    pub fn jump(&mut self, v: f32) {
        if v.is_finite() {
            self.value = v;
            self.target = v;
            self.velocity = 0.0;
        }
    }

    /// Returns true while still moving.
    pub fn tick(&mut self, dt: f32) -> bool {
        if self.value == self.target && self.velocity == 0.0 {
            return false;
        }
        if !enabled() {
            self.jump(self.target);
            return false;
        }
        let dt = clean(dt);
        let d = self.value - self.target;
        let b = self.velocity + self.speed * d;
        let decay = (-self.speed * dt).exp();
        let now = (d + b * dt) * decay;
        self.velocity = (b - self.speed * (d + b * dt)) * decay;
        self.value = self.target + now;
        if now.abs() <= self.rest && self.velocity.abs() <= self.rest * self.speed {
            self.jump(self.target);
            return false;
        }
        true
    }
}

/// A one-shot 0..1 run, fast at first and gentle at the end.
pub struct Tween {
    at: f32,
    length: f32,
}

impl Tween {
    pub fn done() -> Self {
        Tween { at: 1.0, length: 1.0 }
    }

    pub fn start(seconds: f32) -> Self {
        if !enabled() || !(seconds > 0.0) {
            return Self::done();
        }
        Tween { at: 0.0, length: seconds }
    }

    pub fn value(&self) -> f32 {
        if self.at >= self.length {
            return 1.0;
        }
        let left = 1.0 - self.at / self.length;
        1.0 - left * left * left
    }

    /// Returns true while still running.
    pub fn tick(&mut self, dt: f32) -> bool {
        if self.at >= self.length {
            return false;
        }
        self.at = if enabled() { self.at + clean(dt) } else { self.length };
        self.at < self.length
    }
}

/// Many 0..1 values, one per element: hover glows, selection fades.
pub struct Fades<K: Eq + Hash + Clone> {
    rate: f32,
    // progress, and whether it is heading to 1
    items: HashMap<K, (f32, bool)>,
}

impl<K: Eq + Hash + Clone> Fades<K> {
    /// `seconds` is the time for a full fade.
    pub fn new(seconds: f32) -> Self {
        Fades { rate: 1.0 / seconds.max(0.001), items: HashMap::new() }
    }

    pub fn set(&mut self, key: K, on: bool) {
        if !enabled() {
            if on {
                self.items.insert(key, (1.0, true));
            } else {
                self.items.remove(&key);
            }
        } else if let Some(item) = self.items.get_mut(&key) {
            item.1 = on;
        } else if on {
            self.items.insert(key, (0.0, true));
        }
    }

    pub fn get(&self, key: &K) -> f32 {
        self.items.get(key).map_or(0.0, |&(t, _)| t * t * (3.0 - 2.0 * t))
    }

    /// Returns true while anything is still fading.
    pub fn tick(&mut self, dt: f32) -> bool {
        let step = if enabled() { clean(dt) * self.rate } else { 1.0 };
        let mut moving = false;
        self.items.retain(|_, (t, on)| {
            *t = if *on { (*t + step).min(1.0) } else { (*t - step).max(0.0) };
            let going = if *on { *t < 1.0 } else { *t > 0.0 };
            moving |= going;
            *on || going
        });
        moving
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    // set_enabled is global, so the tests take turns.
    static TURN: Mutex<()> = Mutex::new(());
    fn turn(on: bool) -> MutexGuard<'static, ()> {
        let guard = TURN.lock().unwrap_or_else(|e| e.into_inner());
        set_enabled(on);
        guard
    }

    #[test]
    fn spring_settles_exactly() {
        let _g = turn(true);
        for (from, to) in [(0.0, 1000.0), (1000.0, 0.0), (0.0, 1.0), (5.0, 5.2)] {
            let mut s = Spring::new(from);
            s.set(to);
            let mut n = 0;
            while s.tick(1.0 / 60.0) {
                n += 1;
                assert!(n < 60, "too slow");
            }
            assert_eq!(s.value(), to);
            assert!(!s.tick(0.016));
        }
    }

    #[test]
    fn spring_does_not_depend_on_frame_rate() {
        let _g = turn(true);
        let run = |steps: i32| {
            let mut s = Spring::new(0.0);
            s.set(500.0);
            for _ in 0..steps {
                s.tick(0.15 / steps as f32);
            }
            s.value()
        };
        assert!((run(1) - run(50)).abs() < 0.05, "{} {}", run(1), run(50));
        assert!((run(9) - run(36)).abs() < 0.05);
    }

    #[test]
    fn spring_never_passes_target_even_when_retargeted() {
        let _g = turn(true);
        for at in 1..20 {
            for next in [120.0, 300.0, 900.0, 1500.0, 0.0] {
                let mut s = Spring::new(0.0);
                s.set(1000.0);
                for _ in 0..at {
                    s.tick(0.008);
                }
                let above = s.value() > next;
                s.set(next);
                while s.tick(0.005) {
                    assert!((0.0..=1500.0).contains(&s.value()));
                    if above {
                        assert!(s.value() >= next - 0.01, "{} {next}", s.value());
                    } else {
                        assert!(s.value() <= next + 0.01, "{} {next}", s.value());
                    }
                }
                assert_eq!(s.value(), next);
            }
        }
    }

    #[test]
    fn odd_time_steps_are_harmless() {
        let _g = turn(true);
        let mut s = Spring::new(0.0);
        s.set(10.0);
        s.tick(f32::NAN);
        s.tick(-5.0);
        assert_eq!(s.value(), 0.0);
        s.set(f32::NAN);
        assert_eq!(s.target(), 10.0);
        assert!(!s.tick(1.0e9));
        assert_eq!(s.value(), 10.0);
        let mut t = Tween::start(0.2);
        assert!(!t.tick(1.0e9));
        assert_eq!(t.value(), 1.0);
        let mut f = Fades::new(0.1);
        f.set(1, true);
        assert!(!f.tick(1.0e9));
        assert_eq!(f.get(&1), 1.0);
    }

    #[test]
    fn tween_rises_from_zero_to_one() {
        let _g = turn(true);
        let mut t = Tween::start(0.2);
        let mut last = t.value();
        assert_eq!(last, 0.0);
        while t.tick(0.01) {
            assert!(t.value() > last && t.value() < 1.0);
            last = t.value();
        }
        assert_eq!(t.value(), 1.0);
        assert_eq!(Tween::start(0.0).value(), 1.0);
    }

    #[test]
    fn fades_come_and_go() {
        let _g = turn(true);
        let mut f = Fades::new(0.1);
        f.set("a", false);
        assert!(f.items.is_empty());
        f.set("a", true);
        assert_eq!(f.get(&"a"), 0.0);
        assert!(f.tick(0.05));
        assert!((f.get(&"a") - 0.5).abs() < 0.001);
        assert!(!f.tick(0.06));
        assert_eq!(f.get(&"a"), 1.0);
        assert!(!f.tick(0.06));
        f.set("a", false);
        while f.tick(0.016) {}
        assert_eq!(f.get(&"a"), 0.0);
        assert!(f.items.is_empty());
    }

    #[test]
    fn disabled_means_instant() {
        let _g = turn(false);
        let mut s = Spring::new(0.0);
        s.set(10.0);
        assert_eq!(s.value(), 10.0);
        assert!(!s.tick(0.0));
        assert_eq!(Tween::start(1.0).value(), 1.0);
        let mut f = Fades::new(1.0);
        f.set(1, true);
        assert_eq!(f.get(&1), 1.0);
        f.set(1, false);
        assert_eq!(f.get(&1), 0.0);
        // Turned off half way through.
        set_enabled(true);
        s.set(20.0);
        s.tick(0.01);
        let mut t = Tween::start(1.0);
        f.set(2, true);
        set_enabled(false);
        assert!(!s.tick(0.01) && !t.tick(0.01) && !f.tick(0.0));
        assert_eq!((s.value(), t.value(), f.get(&2)), (20.0, 1.0, 1.0));
        set_enabled(true);
    }
}