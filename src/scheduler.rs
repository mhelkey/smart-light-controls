//! Runs schedules as local time passes.

use crate::place::local_minute;
use crate::store::{Schedule, Store};
use crate::wiz::{Wiz, MIN_DIMMING};
use chrono::{NaiveDateTime, TimeDelta, Utc};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// Long enough to cover the hour skipped when daylight saving time starts.
const CATCH_UP: TimeDelta = TimeDelta::minutes(65);
/// Retries for bulbs that don't answer, spread over about two minutes.
const ATTEMPTS: usize = 6;
const RETRY_DELAY: Duration = Duration::from_secs(20);
const AFTER_OFF: Duration = Duration::from_secs(5);
const FADE_TICK: Duration = Duration::from_millis(500);
/// Extra time for a bulb that is slow to answer to reach full brightness.
const FADE_GRACE: Duration = Duration::from_secs(120);
/// How long a fade takes, and how long the result stays on, when testing a schedule.
const PREVIEW_FADE: Duration = Duration::from_secs(15);
const PREVIEW_HOLD: Duration = Duration::from_secs(5);

pub fn run(store: &Store, wiz: &Arc<Wiz>) {
    let mut location = store.location();
    let mut last = local_minute(location.as_ref(), Utc::now());
    loop {
        thread::sleep(Duration::from_secs(1));
        let now = Utc::now();
        let before = local_minute(location.as_ref(), now);
        location = store.location();
        let minute = local_minute(location.as_ref(), now);
        // Moving to another time zone is not time passing: nothing is caught up or held back.
        last += minute - before;
        let (minutes, next) = minutes_to_run(last, minute);
        last = next;
        for minute in minutes {
            let (off, on) = store.take_due(minute);
            // When one schedule ends just as another begins, the one that begins wins.
            let delay = if off.is_empty() {
                Duration::ZERO
            } else {
                AFTER_OFF
            };
            for schedule in off {
                start(wiz.clone(), schedule, Duration::ZERO);
            }
            for schedule in on {
                start(wiz.clone(), schedule, delay);
            }
        }
    }
}

/// Returns the minutes to process, and the new "last processed" minute.
fn minutes_to_run(last: NaiveDateTime, now: NaiveDateTime) -> (Vec<NaiveDateTime>, NaiveDateTime) {
    if now <= last {
        // Hold still while an hour repeats (daylight saving time ending) so nothing runs
        // twice. A bigger step back means the clock was wrong, so start again from now.
        let clock_was_wrong = last - now > CATCH_UP;
        return (vec![], if clock_was_wrong { now } else { last });
    }
    let start = (last + TimeDelta::minutes(1)).max(now - CATCH_UP);
    let minutes = (0..=(now - start).num_minutes()).map(|m| start + TimeDelta::minutes(m));
    (minutes.collect(), now)
}

fn start(wiz: Arc<Wiz>, schedule: Schedule, delay: Duration) {
    thread::spawn(move || {
        thread::sleep(delay);
        if schedule.fade_minutes == 0 {
            let macs = schedule.macs.clone();
            apply(&wiz, &schedule, macs, &schedule.set, ATTEMPTS);
            return;
        }
        // Each bulb fades on its own, so an unreachable one doesn't hold up the others.
        let macs = schedule.macs.clone().unwrap_or_else(|| all_macs(&wiz));
        let total = Duration::from_secs(schedule.fade_minutes * 60);
        thread::scope(|scope| {
            for mac in &macs {
                scope.spawn(|| fade(&wiz, &schedule, mac, total, ATTEMPTS));
            }
        });
    });
}

fn all_macs(wiz: &Wiz) -> Vec<String> {
    let lights = wiz.lights().unwrap_or_default();
    let macs = lights.iter().filter_map(|l| l["mac"].as_str());
    macs.map(String::from).collect()
}

/// Applies `set`, retrying bulbs that don't answer. Returns whether all of them did.
fn apply(
    wiz: &Wiz,
    schedule: &Schedule,
    mut targets: Option<Vec<String>>,
    set: &Value,
    attempts: usize,
) -> bool {
    for attempt in 0..attempts {
        if attempt > 0 {
            thread::sleep(RETRY_DELAY);
        }
        if let Err(e) = wiz.lights() {
            eprintln!("schedule {}: discovery failed: {e}", schedule.id);
        }
        let result = wiz.set(targets.as_deref(), set);
        println!("schedule {} ({}): {result:?}", schedule.id, schedule.time);
        let failed: Vec<_> = result
            .iter()
            .filter(|(_, ok)| !**ok)
            .map(|(m, _)| m.clone())
            .collect();
        if failed.is_empty() && !result.is_empty() {
            return true;
        }
        if !failed.is_empty() {
            targets = Some(failed);
        }
    }
    eprintln!("schedule {}: gave up on {targets:?}", schedule.id);
    false
}

/// Turns a bulb on at its dimmest, then brightens it one step at a time. Stops if someone
/// changes the brightness or switches the light off in the meantime. Returns whether it
/// got all the way.
fn fade(wiz: &Wiz, schedule: &Schedule, mac: &str, total: Duration, attempts: usize) -> bool {
    let started = Instant::now();
    let target = schedule.set["dimming"].as_u64().unwrap_or(100);
    let mut first = schedule.set.clone();
    first["dimming"] = json!(MIN_DIMMING);
    let macs = [mac.to_string()];
    if !apply(wiz, schedule, Some(macs.to_vec()), &first, attempts) {
        return false;
    }

    let mut level = MIN_DIMMING;
    let mut unconfirmed = level; // Sent, but the bulb's answer may have been lost.
    while level < target && started.elapsed() < total + FADE_GRACE {
        thread::sleep(FADE_TICK);
        let next = level_at(started.elapsed(), total, target);
        if next <= level {
            continue;
        }
        let Some(state) = wiz.state(mac) else {
            let _ = wiz.lights(); // It may have a new IP address.
            continue;
        };
        let ours = [level, unconfirmed].iter().any(|l| state["dimming"] == *l);
        if state["state"] != true || !ours {
            println!("schedule {}: {mac} was changed, fade stopped", schedule.id);
            return false;
        }
        unconfirmed = next;
        let result = wiz.set(Some(&macs), &json!({"dimming": next}));
        if result.values().all(|ok| *ok) {
            level = next;
        }
    }
    println!("schedule {}: {mac} fade ended at {level}%", schedule.id);
    level >= target
}

/// Tries a schedule out now, with any fade sped up, then puts the lights back as they were.
/// Returns roughly how many seconds that takes.
pub fn preview(wiz: Arc<Wiz>, schedule: Schedule) -> Result<u64, String> {
    // A second test would mistake the first one's look for the original.
    if PREVIEWING.swap(true, Ordering::SeqCst) {
        return Err("a test is already running".into());
    }
    let running = Previewing;
    let fade_time = match schedule.fade_minutes {
        0 => Duration::ZERO,
        _ => PREVIEW_FADE,
    };
    thread::spawn(move || {
        let _running = running;
        let found = all_macs(&wiz); // Also refreshes addresses.
        let macs = schedule.macs.clone().unwrap_or(found);
        thread::scope(|scope| {
            for mac in &macs {
                scope.spawn(|| preview_one(&wiz, &schedule, mac, fade_time));
            }
        });
    });
    Ok((fade_time + PREVIEW_HOLD).as_secs())
}

static PREVIEWING: AtomicBool = AtomicBool::new(false);

/// Marks the preview as finished when dropped, even after a panic.
struct Previewing;

impl Drop for Previewing {
    fn drop(&mut self) {
        PREVIEWING.store(false, Ordering::SeqCst);
    }
}

fn preview_one(wiz: &Wiz, schedule: &Schedule, mac: &str, fade_time: Duration) {
    let Some(before) = wiz.state(mac) else {
        return;
    };
    let macs = [mac.to_string()];
    let done = if fade_time.is_zero() {
        apply(wiz, schedule, Some(macs.to_vec()), &schedule.set, 1)
    } else {
        fade(wiz, schedule, mac, fade_time, 1)
    };
    let shown = wiz.state(mac).map(|state| look(&state));
    thread::sleep(PREVIEW_HOLD);
    // Leave the light alone if someone changed it during the test.
    if done && shown.is_some() && wiz.state(mac).map(|state| look(&state)) == shown {
        wiz.set(Some(&macs), &look(&before));
    }
}

/// The part of a bulb's reported state that can be sent back to restore it.
fn look(state: &Value) -> Value {
    if state["state"] != true {
        return json!({"state": false});
    }
    let keys: &[&str] = if state["sceneId"].as_u64().unwrap_or(0) > 0 {
        &["sceneId"]
    } else if state["temp"].is_u64() {
        &["temp"]
    } else {
        &["r", "g", "b", "c", "w"]
    };
    let mut look = json!({"state": true});
    for key in keys.iter().chain(&["dimming"]) {
        if !state[*key].is_null() {
            look[*key] = state[*key].clone();
        }
    }
    look
}

fn level_at(elapsed: Duration, total: Duration, target: u64) -> u64 {
    let done = (elapsed.as_secs_f64() / total.as_secs_f64()).min(1.0);
    MIN_DIMMING + (target.saturating_sub(MIN_DIMMING) as f64 * done) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap()
    }

    #[test]
    fn fade_goes_from_dimmest_to_target() {
        let (total, s) = (Duration::from_secs(600), Duration::from_secs);
        assert_eq!(level_at(s(0), total, 80), 10);
        assert_eq!(level_at(s(300), total, 80), 45);
        assert_eq!(level_at(s(600), total, 80), 80);
        assert_eq!(level_at(s(900), total, 80), 80);
        assert_eq!(level_at(s(300), total, 10), 10);
    }

    #[test]
    fn look_keeps_only_what_restores_the_light() {
        let scene = json!({"mac": "x", "rssi": -60, "state": true, "sceneId": 11, "temp": 2700, "dimming": 74});
        assert_eq!(
            look(&scene),
            json!({"state": true, "sceneId": 11, "dimming": 74})
        );
        let color = json!({"state": true, "sceneId": 0, "r": 255, "g": 5, "b": 0, "c": 0, "w": 0, "dimming": 25});
        let expected =
            json!({"state": true, "r": 255, "g": 5, "b": 0, "c": 0, "w": 0, "dimming": 25});
        assert_eq!(look(&color), expected);
        assert_eq!(
            look(&json!({"state": false, "dimming": 50})),
            json!({"state": false})
        );
    }

    #[test]
    fn every_minute_runs_exactly_once() {
        let t = at("2026-12-27 07:30");
        assert_eq!(minutes_to_run(t, t), (vec![], t));
        let next = at("2026-12-27 07:31");
        assert_eq!(minutes_to_run(t, next), (vec![next], next));
    }

    #[test]
    fn spring_forward_still_runs_the_skipped_hour() {
        let (minutes, _) = minutes_to_run(at("2027-03-14 01:59"), at("2027-03-14 03:00"));
        assert!(minutes.contains(&at("2027-03-14 02:30")));
        assert_eq!(minutes.len(), 61);
    }

    #[test]
    fn fall_back_does_not_repeat() {
        let last = at("2026-11-01 01:59");
        assert_eq!(minutes_to_run(last, at("2026-11-01 01:00")), (vec![], last));
    }

    #[test]
    fn clock_corrections_do_not_replay_or_stall() {
        let (minutes, _) = minutes_to_run(at("2026-01-01 00:00"), at("2026-12-27 07:30"));
        assert_eq!(minutes.len(), 66);
        let now = at("2026-12-27 07:30");
        assert_eq!(minutes_to_run(at("2030-01-01 00:00"), now), (vec![], now));
    }
}
