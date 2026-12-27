//! Light names and schedules, kept in one JSON file.

use chrono::{Datelike, NaiveDateTime, NaiveTime, TimeDelta};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::{fs, io};

const MAX_SCHEDULES: usize = 100;
const MAX_NAME: usize = 40;
const MAX_FADE_MINUTES: u64 = 120;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Schedule {
    /// 0 when creating.
    #[serde(default)]
    pub id: u64,
    /// Optional, may be empty.
    #[serde(default)]
    pub name: String,
    pub enabled: bool,
    /// Local time, `HH:MM`.
    pub time: String,
    /// 0 = Sunday. Empty means "run once, then switch off".
    pub days: Vec<u32>,
    /// `None` means every light.
    #[serde(default)]
    pub macs: Option<Vec<String>>,
    pub set: Value,
    /// When not 0, start dim and brighten to `set.dimming` over this many minutes.
    #[serde(default)]
    pub fade_minutes: u64,
    /// When to turn the lights off again, `HH:MM`. Earlier than `time` means the next day.
    #[serde(default)]
    pub off_time: Option<String>,
    /// Set by the server while a one-time schedule waits for its off time.
    #[serde(default)]
    started: bool,
}

impl Schedule {
    pub fn validated(mut self) -> Result<Self, String> {
        self.name = clean_name(&self.name)?;
        let time = &self.time;
        if !is_time(time) {
            return Err("time must be HH:MM".into());
        }
        if self.days.iter().any(|d| *d > 6) {
            return Err("days must be from 0 to 6".into());
        }
        self.days.sort_unstable();
        self.days.dedup();
        if self.macs.as_ref().is_some_and(|m| m.is_empty()) {
            return Err("choose at least one light".into());
        }
        self.set = crate::wiz::validate(&self.set)?;
        if self.fade_minutes > MAX_FADE_MINUTES {
            return Err(format!("fade_minutes must be at most {MAX_FADE_MINUTES}"));
        }
        let brightens = self.set["state"] == true && self.set["dimming"].is_u64();
        if self.fade_minutes > 0 && !brightens {
            return Err("fade_minutes needs state: true and a dimming value".into());
        }
        if let Some(off_time) = &self.off_time {
            if !is_time(off_time) || *off_time == self.time {
                return Err("off_time must be HH:MM and differ from time".into());
            }
            if self.set["state"] != true {
                return Err("off_time needs state: true".into());
            }
        }
        self.started = false;
        Ok(self)
    }

    fn is_due(&self, minute: NaiveDateTime) -> bool {
        self.enabled && !self.started && is_at(&self.time, minute) && self.runs_on(minute)
    }

    fn is_off_due(&self, minute: NaiveDateTime) -> bool {
        let Some(off_time) = self.off_time.as_ref().filter(|t| is_at(t, minute)) else {
            return false;
        };
        if self.days.is_empty() {
            return self.enabled && self.started;
        }
        // An off time before the on time belongs to the day after.
        let overnight = *off_time < self.time;
        let started_on = minute - TimeDelta::days(overnight.into());
        self.enabled && self.runs_on(started_on)
    }

    fn runs_on(&self, day: NaiveDateTime) -> bool {
        self.days.is_empty() || self.days.contains(&day.weekday().num_days_from_sunday())
    }
}

fn is_at(time: &str, minute: NaiveDateTime) -> bool {
    time == minute.format("%H:%M").to_string()
}

/// Replaces a file so that even after a power cut it holds either the old or the new
/// content, by getting the new file onto the disk before swapping it into place.
fn replace_file(path: &Path, temp: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = File::create(temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(temp, path)?;
    let folder = path.parent().filter(|p| !p.as_os_str().is_empty());
    File::open(folder.unwrap_or(Path::new(".")))?.sync_all()
}

fn clean_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.chars().count() > MAX_NAME {
        return Err(format!("name is longer than {MAX_NAME} characters"));
    }
    Ok(name.into())
}

fn is_time(time: &str) -> bool {
    time.len() == 5 && NaiveTime::parse_from_str(time, "%H:%M").is_ok()
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(default)]
struct Data {
    names: BTreeMap<String, String>,
    schedules: Vec<Schedule>,
}

pub struct Store {
    path: PathBuf,
    data: Mutex<Data>,
}

impl Store {
    /// An unreadable file is an error, so that it is never silently overwritten.
    pub fn open(path: PathBuf) -> io::Result<Self> {
        let data = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Data::default(),
            Err(e) => return Err(e),
        };
        Ok(Store {
            path,
            data: Mutex::new(data),
        })
    }

    /// Applies a change and saves it. On any error nothing is changed.
    fn update<T>(&self, change: impl FnOnce(&mut Data) -> Result<T, String>) -> Result<T, String> {
        let mut data = self.data.lock().unwrap();
        let mut next = data.clone();
        let result = change(&mut next)?;
        let temp = self.path.with_extension("tmp");
        serde_json::to_vec_pretty(&next)
            .map_err(io::Error::from)
            .and_then(|bytes| replace_file(&self.path, &temp, &bytes))
            .map_err(|e| format!("could not save: {e}"))?;
        *data = next;
        Ok(result)
    }

    pub fn names(&self) -> BTreeMap<String, String> {
        self.data.lock().unwrap().names.clone()
    }

    pub fn schedules(&self) -> Vec<Schedule> {
        self.data.lock().unwrap().schedules.clone()
    }

    /// An empty name goes back to the default.
    pub fn rename(&self, mac: &str, name: &str) -> Result<(), String> {
        let name = clean_name(name)?;
        if mac.len() != 12 || !mac.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid mac".into());
        }
        self.update(|data| {
            if name.is_empty() {
                data.names.remove(mac);
            } else {
                data.names.insert(mac.into(), name);
            }
            Ok(())
        })
    }

    /// Creates the schedule when its id is 0, otherwise replaces the one with that id.
    pub fn save_schedule(&self, mut schedule: Schedule) -> Result<Schedule, String> {
        schedule = schedule.validated()?;
        self.update(|data| {
            if schedule.id == 0 {
                if data.schedules.len() >= MAX_SCHEDULES {
                    return Err("too many schedules".into());
                }
                schedule.id = data.schedules.iter().map(|s| s.id).max().unwrap_or(0) + 1;
                data.schedules.push(schedule.clone());
            } else {
                let found = data.schedules.iter_mut().find(|s| s.id == schedule.id);
                *found.ok_or("no such schedule")? = schedule.clone();
            }
            Ok(schedule)
        })
    }

    pub fn delete_schedule(&self, id: u64) -> Result<(), String> {
        self.update(|data| {
            data.schedules.retain(|s| s.id != id);
            Ok(())
        })
    }

    /// Returns what is due at this minute, as `(turn off, turn on)`. Switching off at a
    /// schedule's off time is returned as a schedule that just turns its lights off.
    pub fn take_due(&self, minute: NaiveDateTime) -> (Vec<Schedule>, Vec<Schedule>) {
        let all = self.schedules();
        let off = all.iter().filter(|s| s.is_off_due(minute));
        let off: Vec<_> = off
            .map(|s| Schedule {
                set: json!({"state": false}),
                fade_minutes: 0,
                ..s.clone()
            })
            .collect();
        let on: Vec<_> = all.into_iter().filter(|s| s.is_due(minute)).collect();
        if off.iter().chain(&on).any(|s| s.days.is_empty()) {
            let result = self.update(|data| {
                for s in data.schedules.iter_mut().filter(|s| s.days.is_empty()) {
                    if s.is_off_due(minute) || (s.is_due(minute) && s.off_time.is_none()) {
                        s.enabled = false;
                        s.started = false;
                    } else if s.is_due(minute) {
                        s.started = true;
                    }
                }
                Ok(())
            });
            if let Err(e) = result {
                eprintln!("one-time schedule: {e}");
            }
        }
        (off, on)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schedule(days: &[u32]) -> Schedule {
        Schedule {
            id: 0,
            name: " Morning ".into(),
            enabled: true,
            time: "07:30".into(),
            days: days.to_vec(),
            macs: None,
            set: json!({"state": true, "temp": 2700}),
            fade_minutes: 0,
            off_time: None,
            started: false,
        }
    }

    fn at(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap()
    }

    fn temp_store(name: &str) -> Store {
        let path = std::env::temp_dir().join(format!("slc-{}-{name}.json", std::process::id()));
        let _ = fs::remove_file(&path);
        Store::open(path).unwrap()
    }

    #[test]
    fn due_only_on_its_days_and_time() {
        let weekdays = schedule(&[1, 2, 3, 4, 5]);
        assert!(weekdays.is_due(at("2026-12-28 07:30"))); // Monday
        assert!(!weekdays.is_due(at("2026-12-27 07:30"))); // Sunday
        assert!(!weekdays.is_due(at("2026-12-28 07:31")));
        assert!(!Schedule {
            enabled: false,
            ..weekdays
        }
        .is_due(at("2026-12-28 07:30")));
    }

    #[test]
    fn one_time_schedule_runs_once_and_survives_reload() {
        let store = temp_store("once");
        store.save_schedule(schedule(&[])).unwrap();
        store.save_schedule(schedule(&[0])).unwrap();
        store.rename("aabbccddeeff", " Desk ").unwrap();
        assert_eq!(store.take_due(at("2026-12-27 07:30")).1.len(), 2);

        let reloaded = Store::open(store.path.clone()).unwrap();
        assert_eq!(reloaded.names()["aabbccddeeff"], "Desk");
        assert_eq!(reloaded.schedules()[0].name, "Morning");
        assert_eq!(reloaded.take_due(at("2027-01-03 07:30")).1.len(), 1);
        fs::remove_file(&store.path).unwrap();
    }

    #[test]
    fn overnight_off_time_belongs_to_the_day_it_started() {
        let friday = Schedule {
            time: "21:00".into(),
            off_time: Some("01:00".into()),
            ..schedule(&[5])
        };
        assert!(friday.is_due(at("2027-01-01 21:00"))); // Friday
        assert!(friday.is_off_due(at("2027-01-02 01:00")));
        assert!(!friday.is_off_due(at("2027-01-01 01:00")));
        let same_day = Schedule {
            off_time: Some("23:00".into()),
            ..friday
        };
        assert!(same_day.is_off_due(at("2027-01-01 23:00")));
        assert!(!same_day.is_off_due(at("2027-01-02 23:00")));
    }

    #[test]
    fn one_time_schedule_waits_for_its_off_time() {
        let store = temp_store("once-off");
        let once = Schedule {
            off_time: Some("09:00".into()),
            ..schedule(&[])
        };
        store.save_schedule(once).unwrap();
        // It hasn't turned on yet, so this off time isn't its own.
        let (off, on) = store.take_due(at("2026-12-26 09:00"));
        assert!(off.is_empty() && on.is_empty());

        let (off, on) = store.take_due(at("2026-12-27 07:30"));
        assert_eq!((off.len(), on.len()), (0, 1));
        assert!(store.schedules()[0].enabled);

        let (off, on) = store.take_due(at("2026-12-27 09:00"));
        assert_eq!((off.len(), on.len()), (1, 0));
        assert_eq!(off[0].set, json!({"state": false}));
        assert!(!store.schedules()[0].enabled);
        fs::remove_file(&store.path).unwrap();
    }

    #[test]
    fn invalid_schedules_are_rejected() {
        let store = temp_store("invalid");
        let ok = schedule(&[1]);
        for bad in [
            Schedule {
                time: "7:30".into(),
                ..ok.clone()
            },
            Schedule {
                time: "24:00".into(),
                ..ok.clone()
            },
            Schedule {
                days: vec![7],
                ..ok.clone()
            },
            Schedule {
                macs: Some(vec![]),
                ..ok.clone()
            },
            Schedule {
                set: json!({"ssid": "x"}),
                ..ok.clone()
            },
            Schedule {
                id: 99,
                ..ok.clone()
            },
            Schedule {
                off_time: Some(ok.time.clone()),
                ..ok.clone()
            },
            Schedule {
                off_time: Some("9pm".into()),
                ..ok.clone()
            },
            Schedule {
                name: "x".repeat(MAX_NAME + 1),
                ..ok.clone()
            },
            // No dimming to brighten towards.
            Schedule {
                fade_minutes: 10,
                ..ok.clone()
            },
        ] {
            assert!(store.save_schedule(bad.clone()).is_err(), "{bad:?}");
        }
        assert!(store.schedules().is_empty());
    }
}
