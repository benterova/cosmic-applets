// SPDX-License-Identifier: GPL-3.0-only

//! Time until the battery is full or empty, and the swap between it and the percentage in the panel.

use crate::fl;
use cosmic::iced::Subscription;
use futures::{FutureExt, StreamExt, stream::BoxStream};
use std::time::{Duration, Instant, SystemTime};
use upower_zbus::{BatteryState, BatteryType, DeviceProxy, UPowerProxy};

/// How long one text stays before the other one comes, while charging and on battery.
const REST: Duration = Duration::from_secs(5);
const REST_ON_BATTERY: Duration = Duration::from_secs(10);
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

/// UPower switches the tablet off at 2 % (PercentageAction in UPower.conf), so as soon as less than 3 % is left.
const EMPTY: f64 = 3.0;
/// Seconds over which the use is averaged. What comes in the next hours is guessed best from about the last hour:
/// tried with 5 minutes to 4 hours on UPower's records of six days.
const AVERAGE_USE: f64 = 3600.0;
/// The gauge gives an average, so for a while after the screen comes on or the charger goes, it is still the old one.
const SETTLE_USE: Duration = Duration::from_secs(45);
/// So much use must be known before there is a time at all. This is only so after a start of the desktop.
const KNOWN_USE: Duration = Duration::from_secs(300);
/// UPower looks every 30 s. A longer pause means that the tablet slept or the screen was off.
const PAUSE: Duration = Duration::from_secs(50);
/// Minutes. Longer than this is no use with the screen on.
const LONGEST_USE: f64 = 30.0 * 60.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    pub charging: bool,
    pub discharging: bool,
    /// Whether the screen is on
    pub screen: bool,
    /// 0 to 100, with its fraction if the gauge has one
    pub percent: f64,
    /// Wh
    pub full: f64,
    /// W into the battery or out of it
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

/// Time left on battery, if the tablet is used as in about the last hour of screen time. The average outlives sleep,
/// charging and the time with the screen off; none of these counts as use.
#[derive(Debug, Clone, Default)]
pub struct Left {
    /// First and last sample since the screen came on or the charger went
    since: Option<(SystemTime, SystemTime)>,
    sum: f64,
    weight: f64,
    known: Duration,
    shown: Option<u32>,
}

impl Left {
    /// Minutes to show, already rounded.
    pub fn minutes(&self) -> Option<u32> {
        self.shown
    }

    /// The charger is there: no time, but the average stays for later.
    pub fn pause(&mut self) {
        self.since = None;
        self.shown = None;
    }

    pub fn add(&mut self, now: SystemTime, sample: Sample) {
        if !sample.discharging {
            return self.pause();
        }
        if sample.screen {
            let (start, last) = self
                .since
                .filter(|(_, last)| now.duration_since(*last).is_ok_and(|d| d <= PAUSE))
                .unwrap_or((now, now));
            self.since = Some((start, now));
            let step = now.duration_since(last).unwrap_or_default();
            if now.duration_since(start).is_ok_and(|d| d >= SETTLE_USE) && sample.rate > 0.0 {
                let keep = (-step.as_secs_f64() / AVERAGE_USE).exp();
                self.sum = self.sum * keep + sample.rate * (1.0 - keep);
                self.weight = self.weight * keep + 1.0 - keep;
                self.known += step;
            }
        } else {
            self.since = None;
        }
        if self.known < KNOWN_USE || self.weight <= 0.0 {
            return;
        }
        let energy = (sample.percent - EMPTY) / 100.0 * sample.full;
        let left = energy / (self.sum / self.weight) * 60.0;
        if left <= 0.0 || left > LONGEST_USE {
            self.shown = None;
            return;
        }
        let round = if left < 60.0 {
            5.0
        } else if left < 180.0 {
            15.0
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

/// Time left for the panel: "7h left", "45m left". Full hours, rounded down; nobody knows it better. The word is there
/// because the bolt in the icon is too small to tell this time from the one until full.
pub fn format_left(minutes: u32) -> String {
    if minutes < 120 {
        format!("{minutes}{} {}", fl!("minutes"), fl!("left"))
    } else {
        format!("{}{} {}", minutes / 60, fl!("hours"), fl!("left"))
    }
}

/// As wide as any time that comes soon, so that nothing beside it moves.
pub fn widest(minutes: u32, on_battery: bool) -> String {
    let widest = match (on_battery, minutes) {
        (false, 0..600) => format_minutes(60),
        (false, _) => format_minutes(600),
        (true, 0..120) => format_left(100),
        (true, 120..600) => format_left(120),
        (true, _) => format_left(600),
    };
    widest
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
    /// Without it the other text comes at once
    soft: bool,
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

    /// `soft` draws about ten pictures instead of one.
    pub fn begin(&mut self, soft: bool) {
        self.fade.get_or_insert(Fade {
            soft,
            ..Fade::default()
        });
    }

    pub fn frame(&mut self, now: Instant) {
        let Some(fade) = self.fade.as_mut() else {
            return;
        };
        let start = *fade.start.get_or_insert(now);
        let done = if fade.soft {
            now.saturating_duration_since(start).as_secs_f32() / FADE.as_secs_f32()
        } else {
            1.0
        };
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
    pub fn timer(&self, on_battery: bool) -> Subscription<()> {
        Subscription::run_with(("battery-swap", self.rest, on_battery), |(_, _, slow)| {
            futures::stream::once(tokio::time::sleep(if *slow {
                REST_ON_BATTERY
            } else {
                REST
            }))
        })
    }
}

/// Whether the panel can be seen. The compositor gives a hidden one, for example behind a video in full screen, only one
/// frame a second. Three frames in a row show which it is. They cost more than one swap, so this is done only with every
/// fourth update of the battery, every two minutes.
#[derive(Debug, Clone, Default)]
pub struct Sight {
    hidden: bool,
    updates: u8,
    /// The last frame and how many have come soon after the one before
    check: Option<(Option<Instant>, u8)>,
}

impl Sight {
    pub fn hidden(&self) -> bool {
        self.hidden
    }

    pub fn checking(&self) -> bool {
        self.check.is_some()
    }

    pub fn update(&mut self) {
        if self.updates % 4 == 0 {
            self.check();
        }
        self.updates = (self.updates + 1) % 4;
    }

    fn check(&mut self) {
        self.check = Some((None, 0));
    }

    pub fn frame(&mut self, now: Instant) {
        let Some((last, soon)) = self.check else {
            return;
        };
        let pause = last.map(|last| now.saturating_duration_since(last).as_millis());
        self.check = match pause {
            Some(700..3000) => {
                self.hidden = true;
                None
            }
            Some(0..700) if soon == 1 => {
                self.hidden = false;
                None
            }
            Some(0..700) => Some((Some(now), soon + 1)),
            // The first one, or the screen was off meanwhile
            _ => Some((Some(now), 0)),
        };
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Event {
    NoBattery,
    Update {
        on_battery: bool,
        percent: f64,
        sample: Option<Sample>,
    },
}

/// What UPower says about the battery.
pub fn subscription() -> Subscription<Event> {
    Subscription::run_with("battery", |_| {
        async {
            match events().await {
                Ok(stream) => stream,
                Err(err) => {
                    tracing::error!("No battery from upower: {err}");
                    futures::stream::pending().boxed()
                }
            }
        }
        .flatten_stream()
    })
}

/// Without a screen that can tell, it counts as on.
fn screen_on() -> bool {
    let Ok(connectors) = std::fs::read_dir("/sys/class/drm") else {
        return true;
    };
    let mut any = false;
    for connector in connectors.flatten() {
        if let Ok(power) = std::fs::read_to_string(connector.path().join("dpms")) {
            if power.trim() == "On" {
                return true;
            }
            any = true;
        }
    }
    !any
}

async fn events() -> zbus::Result<BoxStream<'static, Event>> {
    let connection = zbus::Connection::system().await?;
    let upower: UPowerProxy<'static> = UPowerProxy::new(&connection).await?;
    let mut has_battery = false;
    for path in upower.enumerate_devices().await? {
        let Ok(device) = DeviceProxy::builder(&connection).path(path).build().await else {
            continue;
        };
        if device.type_().await == Ok(BatteryType::Battery)
            && device.power_supply().await.unwrap_or_default()
        {
            has_battery = true;
            break;
        }
    }
    if !has_battery {
        return Ok(futures::stream::iter([Event::NoBattery]).boxed());
    }

    let device: DeviceProxy<'static> = upower.get_display_device().await?;
    let changes = futures::stream_select!(
        upower.receive_on_battery_changed().await.map(|_| ()),
        device.receive_state_changed().await.map(|_| ()),
        device.receive_energy_changed().await.map(|_| ()),
        device.receive_energy_rate_changed().await.map(|_| ()),
        device.receive_percentage_changed().await.map(|_| ()),
    );
    let mut before = None;
    // One update of UPower changes several of them together.
    Ok(changes
        .ready_chunks(8)
        .filter_map(move |_| {
            let on_battery = upower.cached_on_battery().ok().flatten();
            let percentage = device.cached_percentage().ok().flatten();
            let state = device.cached_state().ok().flatten();
            let screen = screen_on();
            // With the screen off only what can be seen when it comes on again.
            let seen = Some((on_battery, percentage, state));
            if !screen && before == seen {
                return futures::future::ready(None);
            }
            before = seen;
            let sample = (|| {
                let full = device.cached_energy_full().ok().flatten()?;
                let energy = device.cached_energy().ok().flatten();
                Some(Sample {
                    charging: state? == BatteryState::Charging,
                    discharging: state? == BatteryState::Discharging,
                    screen,
                    percent: energy
                        .filter(|energy| *energy > 0.0 && full > 0.0)
                        .map(|energy| energy / full * 100.0)
                        .or(percentage)?,
                    full,
                    rate: device.cached_energy_rate().ok().flatten()?,
                })
            })();
            futures::future::ready(Some(Event::Update {
                on_battery: on_battery.unwrap_or_default(),
                percent: percentage.unwrap_or_default(),
                sample,
            }))
        })
        .boxed())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: f64 = 23.4307;

    fn sample(percent: f64, rate: f64) -> Sample {
        Sample {
            charging: true,
            discharging: false,
            screen: true,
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
        assert_eq!(widest(5, false), "0h 00m");
        assert_eq!(widest(590, false), "0h 00m");
        assert_eq!(widest(630, false), "00h 00m");
        assert_eq!(format_left(45), "45m left");
        assert_eq!(format_left(105), "105m left");
        assert_eq!(format_left(450), "7h left");
        assert_eq!(widest(45, true), "000m left");
        assert_eq!(widest(450, true), "0h left");
        assert_eq!(widest(660, true), "00h left");
    }

    /// Times of frames as measured in the test container.
    #[test]
    fn sight() {
        let t = Instant::now();
        let mut sight = Sight::default();
        let mut see = |from: u64, frames: &[u64]| {
            sight.check();
            for ms in frames {
                sight.frame(t + Duration::from_millis(from + ms));
            }
            (sight.hidden(), sight.checking())
        };
        assert_eq!(see(0, &[0, 20, 52]), (false, false));
        assert_eq!(see(30_000, &[0, 134, 1144]), (true, false));
        // Still hidden while it is not known
        assert_eq!(see(60_000, &[0]), (true, true));
        assert_eq!(see(90_000, &[0, 0, 217, 1226]), (false, false));
        assert_eq!(see(120_000, &[217, 1226]), (true, false));
        // The screen was off in the middle
        assert_eq!(see(150_000, &[0, 20_000, 20_020, 20_050]), (false, false));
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
        swap.begin(true);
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
        swap.begin(true);
        swap.frame(ms(66_000));
        swap.frame(ms(67_000));
        assert!(!swap.shows_time() && !swap.fading());
        // Unplugged in the middle
        swap.begin(true);
        swap.frame(ms(70_000));
        swap.frame(ms(70_200));
        assert!(swap.shows_time());
        swap.stop();
        assert!(!swap.shows_time() && !swap.fading() && swap.opacity() == 1.0);
        // On battery the first frame brings the other text
        swap.begin(false);
        assert!(swap.waits_for_frame() && !swap.shows_time());
        swap.frame(ms(80_000));
        assert!(swap.shows_time() && !swap.fading());
    }

    fn used(percent: f64, rate: f64) -> Sample {
        Sample {
            charging: false,
            discharging: true,
            ..sample(percent, rate)
        }
    }

    /// Gives the samples every 30 s and returns the time after the last one.
    fn use_(left: &mut Left, from: SystemTime, samples: &[Sample]) -> SystemTime {
        for (i, s) in samples.iter().enumerate() {
            left.add(from + Duration::from_secs(30 * i as u64), *s);
        }
        from + Duration::from_secs(30 * samples.len() as u64)
    }

    #[test]
    fn time_left() {
        let mut left = Left::default();
        let t = use_(&mut left, SystemTime::now(), &[used(73.0, 2.0); 11]);
        assert_eq!(left.minutes(), None);
        let t = use_(&mut left, t, &[used(73.0, 2.0); 2]);
        // 70 % of 23.4 Wh at 2 W: 8.2 hours
        assert_eq!(left.minutes(), Some(8 * 60));
        // Little is left: down to where UPower switches off, not to 0 %
        let t = use_(&mut left, t, &[used(13.0, 2.0); 1]);
        assert_eq!(left.minutes(), Some(75));
        let t = use_(&mut left, t, &[used(3.1, 2.0); 1]);
        assert_eq!(left.minutes(), Some(5));
        use_(&mut left, t, &[used(2.9, 2.0); 1]);
        assert_eq!(left.minutes(), None);
    }

    #[test]
    fn sleep_and_screen_off_are_no_use() {
        let mut left = Left::default();
        let t = use_(&mut left, SystemTime::now(), &[used(73.0, 2.0); 14]);
        // Hours with the screen off, music playing
        let dark = Sample {
            screen: false,
            ..used(70.0, 0.4)
        };
        let t = use_(&mut left, t, &[dark; 300]);
        assert_eq!(left.minutes(), Some(8 * 60));
        // Screen on: the gauge still says what it was before
        let t = use_(&mut left, t, &[used(63.0, 0.4), used(63.0, 0.9)]);
        assert_eq!(left.minutes(), Some(7 * 60));
        // Eight hours of sleep, no sample at all: the right time with the first one
        let t = t + Duration::from_secs(8 * 3600);
        let t = use_(&mut left, t, &[used(53.0, 0.1), used(53.0, 0.5)]);
        assert_eq!(left.minutes(), Some(6 * 60));
        // Charger in: nothing. Out again: at once
        use_(&mut left, t, &[sample(60.0, 4.0)]);
        assert_eq!(left.minutes(), None);
        let t = use_(&mut left, t, &[sample(73.0, 4.0); 99]);
        use_(&mut left, t, &[used(73.0, 3.9)]);
        assert_eq!(left.minutes(), Some(8 * 60));
    }

    #[test]
    fn time_left_is_steady() {
        // From one minute to the next, on the tablet
        let rates = [1.7, 2.6, 1.4, 3.3, 1.9, 2.2, 4.1, 1.6, 2.0, 1.8];
        let samples: Vec<_> = (0..120)
            .map(|i| used(70.0 - f64::from(i) * 0.08, rates[i as usize % 10]))
            .collect();
        let (mut left, mut t, mut numbers) = (Left::default(), SystemTime::now(), Vec::new());
        for s in samples {
            t = use_(&mut left, t, &[s]);
            numbers.extend(left.minutes());
        }
        // One hour passes in steps of half an hour
        let changes = numbers.windows(2).filter(|w| w[0] != w[1]).count();
        assert!(changes <= 5, "{numbers:?}");
    }
}
