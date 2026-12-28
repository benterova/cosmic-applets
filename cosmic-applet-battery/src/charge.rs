// SPDX-License-Identifier: GPL-3.0-only

//! Time until the battery is full, and the swap between it and the percentage in the panel.

use crate::fl;
use cosmic::iced::Subscription;
use futures::{FutureExt, Stream, StreamExt};
use std::time::{Duration, Instant};
use upower_zbus::{BatteryState, DeviceProxy, UPowerProxy};

/// How long one text stays before the other one comes.
const REST: Duration = Duration::from_secs(5);
/// The old text goes in the first half of this, the new one comes in the second.
const FADE: Duration = Duration::from_millis(360);
/// Time between two pictures of the change. Every frame of the screen would cost four times as much.
const STEP: Duration = Duration::from_millis(40);

/// After a plug the gauge needs this long before its average current means something.
const SETTLE: Duration = Duration::from_secs(60);
/// The power is averaged over about this time: what the screen and the programs take changes all the time.
const AVERAGE: f64 = 600.0;
/// Longer than this counts as "does not gain".
const LONGEST: f64 = 16.0 * 60.0;
/// Minutes the cell itself needs from this percentage to the next, however strong the charger is: near the end the
/// charger holds the voltage and the current falls. Measured on the tablet (7040 mAh) in a charge from 26 to 100 %.
const SLOW: [(u8, f64); 8] = [
    (90, 3.3),
    (91, 3.5),
    (92, 4.0),
    (93, 4.5),
    (94, 5.0),
    (95, 6.0),
    (96, 8.0),
    (97, 10.5),
];
/// From 98 % until the charger stops.
const LAST: f64 = 8.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    pub charging: bool,
    /// 0 to 100, with its fraction if the gauge has one
    pub percent: f64,
    /// Wh
    pub full: f64,
    /// W into the battery
    pub rate: f64,
}

/// Minutes from `percent` to `target` at `rate` watts.
fn minutes_left(percent: f64, target: f64, full: f64, rate: f64) -> f64 {
    let steady = full / 100.0 * 60.0 / rate;
    let end = target.min(98.0);
    let (mut minutes, mut p) = (0.0, percent);
    while p < end {
        let next = (p.floor() + 1.0).min(end);
        let slow = SLOW.iter().find(|s| f64::from(s.0) == p.floor());
        minutes += (next - p) * steady.max(slow.map_or(0.0, |s| s.1));
        p = next;
    }
    if target > 98.0 {
        minutes += LAST * (99.0 - percent).clamp(0.125, 1.0);
    }
    minutes
}

#[derive(Debug, Clone, Default)]
pub struct Estimate {
    start: Option<Instant>,
    last: Option<Instant>,
    sum: f64,
    weight: f64,
    shown: Option<u32>,
}

impl Estimate {
    /// Minutes to show, already rounded.
    pub fn minutes(&self) -> Option<u32> {
        self.shown
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn add(&mut self, now: Instant, sample: Sample, target: f64) {
        if !sample.charging || sample.percent >= target {
            return self.clear();
        }
        if !(sample.rate > 0.0 && sample.full > 0.0) {
            self.shown = None;
            return;
        }
        let start = *self.start.get_or_insert(now);
        let step = self
            .last
            .map_or(1.0, |last| (now - last).as_secs_f64().min(60.0));
        self.last = Some(now);
        let keep = (-step / AVERAGE).exp();
        self.sum = self.sum * keep + sample.rate * (1.0 - keep);
        self.weight = self.weight * keep + 1.0 - keep;
        if now - start < SETTLE || self.weight <= 0.0 {
            return;
        }
        let left = minutes_left(
            sample.percent,
            target,
            sample.full,
            self.sum / self.weight,
        );
        if left > LONGEST {
            self.shown = None;
            return;
        }
        // Coarser far away. The number only moves when the new one is clearly another one.
        let round = if left < 120.0 {
            5.0
        } else if left < 300.0 {
            10.0
        } else {
            30.0
        };
        if self
            .shown
            .is_none_or(|shown| (left - f64::from(shown)).abs() > round * 0.7)
        {
            self.shown = Some(((left / round).round() * round).max(5.0) as u32);
        }
    }
}

/// "45m", "1h 05m"
pub fn format_minutes(minutes: u32) -> String {
    if minutes < 60 {
        format!("{minutes}{}", fl!("minutes"))
    } else {
        format!(
            "{}{} {:02}{}",
            minutes / 60,
            fl!("hours"),
            minutes % 60,
            fl!("minutes")
        )
    }
}

/// As wide as any time that comes from here on, so that nothing beside it moves.
pub fn widest(minutes: u32) -> String {
    format_minutes(if minutes < 600 { 0 } else { 10 * 60 } + 60)
        .chars()
        .map(|c| if c.is_ascii_digit() { '0' } else { c })
        .collect()
}

/// Which of the two texts is in the panel. A timer runs only while both are wanted and nothing moves. A change waits for
/// a frame of the window, which does not come while the screen is off or the panel is hidden, so then nothing wakes.
#[derive(Debug, Clone, Default)]
pub struct Swap {
    time: bool,
    fade: Option<Fade>,
    /// Another number for each rest, so that each one gets a timer of its own
    rest: u64,
}

#[derive(Debug, Clone, Copy, Default)]
struct Fade {
    start: Option<Instant>,
    done: f32,
}

impl Swap {
    pub fn shows_time(&self) -> bool {
        self.time
    }

    pub fn fading(&self) -> bool {
        self.fade.is_some()
    }

    /// The change waits for a first frame. After that it has its own clock.
    pub fn waits_for_frame(&self) -> bool {
        self.fade.is_some_and(|fade| fade.start.is_none())
    }

    pub fn steps(&self) -> Subscription<Instant> {
        cosmic::iced::time::every(STEP)
    }

    pub fn opacity(&self) -> f32 {
        self.fade.map_or(1.0, |fade| (1.0 - 2.0 * fade.done).abs())
    }

    /// Only the percentage, at once.
    pub fn stop(&mut self) {
        self.time = false;
        self.fade = None;
    }

    pub fn begin(&mut self) {
        self.fade.get_or_insert_default();
    }

    pub fn frame(&mut self, now: Instant) {
        let Some(fade) = self.fade.as_mut() else {
            return;
        };
        let start = *fade.start.get_or_insert(now);
        let done = now.saturating_duration_since(start).as_secs_f32() / FADE.as_secs_f32();
        if fade.done < 0.5 && done >= 0.5 {
            self.time = !self.time;
        }
        fade.done = done;
        if done >= 1.0 {
            self.fade = None;
            self.rest += 1;
        }
    }

    /// Fires once, when the present text has been there long enough.
    pub fn timer(&self) -> Subscription<()> {
        Subscription::run_with(("battery-swap", self.rest), |_| {
            futures::stream::once(tokio::time::sleep(REST))
        })
    }
}

/// What UPower says about charging. To be used only while the charger is connected.
pub fn subscription() -> Subscription<Sample> {
    Subscription::run_with("battery-charge", |_| {
        async {
            match samples().await {
                Ok(stream) => stream.boxed(),
                Err(err) => {
                    tracing::error!("No charging power from upower: {err}");
                    futures::stream::pending().boxed()
                }
            }
        }
        .flatten_stream()
    })
}

async fn samples() -> zbus::Result<impl Stream<Item = Sample> + Send> {
    let connection = zbus::Connection::system().await?;
    let device: DeviceProxy<'static> = UPowerProxy::new(&connection)
        .await?
        .get_display_device()
        .await?;
    let changes = futures::stream_select!(
        device.receive_state_changed().await.map(|_| ()),
        device.receive_energy_changed().await.map(|_| ()),
        device.receive_energy_rate_changed().await.map(|_| ()),
        device.receive_percentage_changed().await.map(|_| ()),
    );
    // One update of UPower changes several of them together.
    Ok(changes.ready_chunks(8).filter_map(move |_| {
        let full = device.cached_energy_full().ok().flatten();
        let energy = device.cached_energy().ok().flatten();
        let percentage = device.cached_percentage().ok().flatten();
        let state = device.cached_state().ok().flatten();
        let rate = device.cached_energy_rate().ok().flatten();
        let sample = (|| {
            let full = full?;
            Some(Sample {
                charging: state? == BatteryState::Charging,
                percent: energy
                    .filter(|energy| *energy > 0.0 && full > 0.0)
                    .map(|energy| energy / full * 100.0)
                    .or(percentage)?,
                full,
                rate: rate?,
            })
        })();
        futures::future::ready(sample)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: f64 = 23.4307;

    fn sample(percent: f64, rate: f64) -> Sample {
        Sample {
            charging: true,
            percent,
            full: FULL,
            rate,
        }
    }

    /// Half a minute between two samples, like UPower. Gives every number that was shown.
    fn feed(estimate: &mut Estimate, from: Instant, samples: &[Sample]) -> Vec<Option<u32>> {
        samples
            .iter()
            .enumerate()
            .map(|(i, s)| {
                estimate.add(from + Duration::from_secs(30 * i as u64), *s, 100.0);
                estimate.minutes()
            })
            .collect()
    }

    #[test]
    fn text() {
        assert_eq!(format_minutes(5), "5m");
        assert_eq!(format_minutes(55), "55m");
        assert_eq!(format_minutes(60), "1h 00m");
        assert_eq!(format_minutes(80), "1h 20m");
        assert_eq!(format_minutes(615), "10h 15m");
        assert_eq!(widest(5), "0h 00m");
        assert_eq!(widest(590), "0h 00m");
        assert_eq!(widest(630), "00h 00m");
    }

    #[test]
    fn nothing_right_after_the_plug() {
        let shown = feed(
            &mut Estimate::default(),
            Instant::now(),
            &[sample(50.0, 4.3); 4],
        );
        assert_eq!(shown[0], None);
        assert_eq!(shown[1], None);
        assert!(shown[2].is_some());
    }

    /// Points of the charge on the 24th of December 2026, with the minutes that were really left.
    #[test]
    fn real_charge() {
        for (percent, rate, real) in [
            (40.7, 4.6, 215),
            (65.5, 4.5, 135),
            (80.2, 4.3, 84),
            (92.5, 3.9, 44),
            (96.3, 2.3, 24),
            (98.0, 1.3, 8),
        ] {
            let mut estimate = Estimate::default();
            feed(
                &mut estimate,
                Instant::now(),
                &[sample(percent, rate); 5],
            );
            let shown = estimate.minutes().unwrap();
            assert!(
                shown.abs_diff(real) <= 5 + real / 10,
                "{percent} %: {shown} instead of {real}"
            );
        }
    }

    #[test]
    fn steady_with_a_jumping_rate() {
        // The rates UPower gave within five minutes, while the tablet was used
        let rates = [4.2, 3.9, 5.4, 4.6, 4.8, 3.6, 5.2, 4.1, 4.9, 4.4];
        let samples: Vec<_> = (0..60)
            .map(|i| sample(50.0 + f64::from(i) * 0.15, rates[i as usize % 10]))
            .collect();
        let shown = feed(&mut Estimate::default(), Instant::now(), &samples);
        let numbers: Vec<_> = shown.into_iter().flatten().collect();
        let changes = numbers.windows(2).filter(|w| w[0] != w[1]).count();
        // 30 minutes pass in steps of 10
        assert!(changes <= 7, "{changes} changes: {numbers:?}");
        assert!(numbers.windows(2).all(|w| w[1] <= w[0] + 10), "{numbers:?}");
    }

    #[test]
    fn no_time_without_a_gain() {
        let start = Instant::now();
        let mut estimate = Estimate::default();
        feed(&mut estimate, start, &[sample(50.0, 4.3); 5]);
        assert!(estimate.minutes().is_some());
        // Full, discharging or waiting at a limit
        let now = start + Duration::from_secs(200);
        let still = Sample {
            charging: false,
            ..sample(50.0, 4.3)
        };
        estimate.add(now, still, 100.0);
        assert_eq!(estimate.minutes(), None);
        // A PC's port that gives almost nothing
        feed(&mut estimate, now, &[sample(50.0, 0.3); 20]);
        assert_eq!(estimate.minutes(), None);
        feed(&mut estimate, now, &[sample(50.0, 0.0); 20]);
        assert_eq!(estimate.minutes(), None);
        // At the limit, and just below it
        estimate.clear();
        for i in 0..5 {
            estimate.add(now + Duration::from_secs(i * 30), sample(80.0, 4.3), 80.0);
        }
        assert_eq!(estimate.minutes(), None);
        for i in 0..5 {
            estimate.add(now + Duration::from_secs(i * 30), sample(70.0, 4.3), 80.0);
        }
        assert_eq!(estimate.minutes(), Some(35));
    }

    #[test]
    fn never_zero() {
        let mut estimate = Estimate::default();
        feed(&mut estimate, Instant::now(), &[sample(99.9, 1.0); 9]);
        assert_eq!(estimate.minutes(), Some(5));
    }

    #[test]
    fn swap() {
        let t = Instant::now();
        let ms = |ms| t + Duration::from_millis(ms);
        let mut swap = Swap::default();
        swap.frame(t);
        assert!(!swap.shows_time() && !swap.fading());
        swap.begin();
        assert_eq!(swap.opacity(), 1.0);
        assert!(swap.waits_for_frame());
        // The first frame may come much later, for example when the screen goes on
        swap.frame(ms(60_000));
        assert_eq!(swap.opacity(), 1.0);
        assert!(!swap.waits_for_frame() && swap.fading());
        swap.frame(ms(60_090));
        assert!(!swap.shows_time() && (swap.opacity() - 0.5).abs() < 0.01);
        swap.frame(ms(60_200));
        assert!(swap.shows_time() && swap.fading());
        swap.frame(ms(60_400));
        assert!(swap.shows_time() && !swap.fading() && swap.opacity() == 1.0);
        // One late frame is enough for the whole change
        swap.begin();
        swap.frame(ms(66_000));
        swap.frame(ms(67_000));
        assert!(!swap.shows_time() && !swap.fading());
        // Unplugged in the middle
        swap.begin();
        swap.frame(ms(70_000));
        swap.frame(ms(70_200));
        assert!(swap.shows_time());
        swap.stop();
        assert!(!swap.shows_time() && !swap.fading() && swap.opacity() == 1.0);
    }
}
