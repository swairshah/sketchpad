//! Recent displacement in screen pixels, independent of the UI's input batching.
use std::{
    collections::VecDeque,
    time::{Duration, SystemTime},
};

#[derive(Default)]
pub struct Motion {
    samples: VecDeque<(SystemTime, f32)>,
}

impl Motion {
    pub fn start(&mut self, at: SystemTime) {
        self.samples.clear();
        self.samples.push_back((at, 0.0));
    }

    pub fn drag(&mut self, at: SystemTime, dy: f32) {
        let Some(&(last, y)) = self.samples.back() else {
            return self.start(at);
        };
        if at < last || at.duration_since(last).unwrap_or_default() > Duration::from_millis(65) {
            return self.start(at);
        }
        if last == at {
            self.samples.pop_back();
        }
        self.samples.push_back((at, y + dy));
        while self.samples.len() > 2
            && at.duration_since(self.samples[1].0).unwrap_or_default() >= Duration::from_millis(55)
        {
            self.samples.pop_front();
        }
    }

    pub fn release(&self, at: SystemTime) -> f32 {
        self.velocity(at, 0.012)
    }

    pub fn touch_release(&self, at: SystemTime) -> f32 {
        // The screen reports lift separately from motion, sometimes one
        // finger at a time. Allow a short gap before treating it as braking.
        let speed = self.velocity(at, 0.032);
        // Keep fine adjustments precise and give a quick flick more carry.
        let boost = ((speed.abs() - 300.0) / 900.0).clamp(0.0, 1.0);
        (speed * (1.0 + 0.25 * boost)).clamp(-7200.0, 7200.0)
    }

    fn velocity(&self, at: SystemTime, grace: f32) -> f32 {
        let Some(&(last, y)) = self.samples.back() else {
            return 0.0;
        };
        let (first, start) = self.samples[0];
        let age = at
            .duration_since(last)
            .unwrap_or(Duration::MAX)
            .as_secs_f32();
        let dt = last.duration_since(first).unwrap_or_default().as_secs_f32();
        let travel = y - start;
        if age >= 0.065 || dt < 0.008 || travel.abs() < 7.0 {
            return 0.0;
        }
        // Don't fling in the old direction after braking or reversing.
        let recent = self
            .samples
            .iter()
            .rev()
            .find(|(t, _)| last.duration_since(*t).unwrap_or_default() >= Duration::from_millis(18))
            .unwrap_or(&self.samples[0]);
        if (y - recent.1) * travel <= 0.0 {
            return 0.0;
        }
        let v = travel / (dt + (age - grace).max(0.0));
        if v.abs() < 160.0 {
            0.0
        } else {
            v.clamp(-7200.0, 7200.0)
        }
    }
}

/// Integrate the exponential exactly so frame rate doesn't change fling distance.
pub fn coast(speed: &mut f32, dt: f32) -> f32 {
    // Fast flicks coast freely. Increase drag at low speed
    // so small adjustments stop promptly and the tail doesn't drift.
    const FAST: f32 = 1.95;
    const SLOW: f32 = 3.5;
    const CROSSOVER: f32 = 550.0;
    let initial = *speed;
    let fast_time = if initial.abs() > CROSSOVER {
        dt.min((initial.abs() / CROSSOVER).ln() / FAST)
    } else {
        0.0
    };
    let mid = initial * (-FAST * fast_time).exp();
    *speed = mid * (-SLOW * (dt - fast_time)).exp();
    (initial - mid) / FAST + (mid - *speed) / SLOW
}

#[cfg(test)]
mod tests {
    use super::*;
    fn time(ms: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_millis(ms)
    }

    #[test]
    fn speed_is_independent_of_event_rate_and_direction() {
        for step in [4, 8, 16] {
            for sign in [-1., 1.] {
                let mut m = Motion::default();
                m.start(time(0));
                for t in (step..=96).step_by(step as usize) {
                    m.drag(time(t), sign * 2.0 * step as f32);
                }
                assert!((m.release(time(104)) - sign * 2000.).abs() < 0.1);
                assert_eq!(m.release(time(180)), 0.);
            }
        }
    }

    #[test]
    fn touch_flick_survives_staggered_lift_without_boosting_slow_drags() {
        for sign in [-1., 1.] {
            let mut m = Motion::default();
            m.start(time(0));
            m.drag(time(50), 100. * sign);
            assert_eq!(m.release(time(50)), 2000. * sign);
            assert_eq!(m.touch_release(time(80)), 2500. * sign);
            assert_eq!(m.touch_release(time(120)), 0.);
            m.start(time(200));
            m.drag(time(250), 10. * sign);
            assert_eq!(m.touch_release(time(255)), 200. * sign);
            m.start(time(300));
            m.drag(time(320), 140. * sign);
            assert_eq!(m.touch_release(time(325)), 7200. * sign);
            m.drag(time(340), -20. * sign);
            assert_eq!(m.touch_release(time(345)), 0.);
        }
    }

    #[test]
    fn reversal_and_slow_drag_do_not_launch_a_fling() {
        let mut m = Motion::default();
        m.start(time(0));
        m.drag(time(20), 60.);
        m.drag(time(40), -10.);
        assert_eq!(m.release(time(41)), 0.);
        m.start(time(50));
        m.drag(time(110), 8.);
        assert_eq!(m.release(time(112)), 0.);
    }

    #[test]
    fn fast_flick_retains_speed_and_distance_across_frame_rates() {
        for fps in [30, 60, 120, 144] {
            let mut v = 2400.;
            let mut distance = 0.;
            for _ in 0..fps {
                distance += coast(&mut v, 1. / fps as f32);
            }
            assert!((distance - 1035.).abs() < 15., "{fps}: {distance}");
            assert!(v > 200. && v < 260.);
        }
        let mut v = -2400.;
        coast(&mut v, 0.1);
        assert!(v < -1950.);
    }
}
