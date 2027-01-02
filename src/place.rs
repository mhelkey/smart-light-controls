//! Where the lights are: the local time there, and when the sun rises and sets.

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, NaiveTime, Offset, TimeDelta};
use chrono::{TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use sunrise::{Coordinates, SolarDay, SolarEvent};

const MAX_NAME: usize = 120;
const MAX_OFFSET_MINUTES: i64 = 180;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Location {
    /// The city, as shown on the page.
    pub name: String,
    pub latitude: f64,
    pub longitude: f64,
    pub timezone: Tz,
}

impl Location {
    pub fn validated(mut self) -> Result<Self, String> {
        self.name = self.name.trim().into();
        if self.name.is_empty() || self.name.chars().count() > MAX_NAME {
            return Err(format!(
                "the city needs a name of up to {MAX_NAME} characters"
            ));
        }
        if Coordinates::new(self.latitude, self.longitude).is_none() {
            return Err("invalid latitude or longitude".into());
        }
        Ok(self)
    }

    /// Local time of a sunrise or sunset. `None` when there is none that day, near the poles.
    fn sun(&self, event: SolarEvent, offset: TimeDelta, day: NaiveDate) -> Option<NaiveDateTime> {
        let noon = day.and_hms_opt(12, 0, 0)?;
        let utc_offset = self.timezone.offset_from_utc_datetime(&noon).fix();
        // A few Pacific islands keep the date from across the date line, so their calendar
        // is a day ahead of what their longitude suggests.
        let degrees = f64::from(utc_offset.local_minus_utc()) / 240.0 - self.longitude;
        let solar_day = day - TimeDelta::days((degrees / 360.0).round() as i64);
        let coordinates = Coordinates::new(self.latitude, self.longitude)?;
        let time = SolarDay::new(coordinates, solar_day).event_time(event)? + offset;
        Some(whole_minute(
            time.with_timezone(&self.timezone).naive_local(),
        ))
    }
}

/// The current minute at `location`, or in the system time zone when none is set.
pub fn local_minute(location: Option<&Location>, now: DateTime<Utc>) -> NaiveDateTime {
    whole_minute(match location {
        Some(l) => now.with_timezone(&l.timezone).naive_local(),
        None => now.with_timezone(&Local).naive_local(),
    })
}

fn whole_minute(time: NaiveDateTime) -> NaiveDateTime {
    time.with_second(0)
        .and_then(|t| t.with_nanosecond(0))
        .unwrap_or(time)
}

/// A time of day: `HH:MM`, or `sunrise` / `sunset` with an optional offset in minutes such
/// as `sunset-30`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum When {
    Clock(NaiveTime),
    Sunrise(TimeDelta),
    Sunset(TimeDelta),
}

impl When {
    pub fn parse(text: &str) -> Option<Self> {
        if let Some(offset) = text.strip_prefix("sunrise") {
            return Some(When::Sunrise(parse_offset(offset)?));
        }
        if let Some(offset) = text.strip_prefix("sunset") {
            return Some(When::Sunset(parse_offset(offset)?));
        }
        let time = NaiveTime::parse_from_str(text, "%H:%M").ok()?;
        (text.len() == 5).then_some(When::Clock(time))
    }

    pub fn is_sun(self) -> bool {
        !matches!(self, When::Clock(_))
    }

    /// Whether this is in the first half of the day.
    pub fn is_morning(self) -> bool {
        match self {
            When::Clock(time) => time.hour() < 12,
            When::Sunrise(_) => true,
            When::Sunset(_) => false,
        }
    }

    /// The local time this falls on for `day`, if there is one.
    pub fn on(self, day: NaiveDate, location: Option<&Location>) -> Option<NaiveDateTime> {
        match self {
            When::Clock(time) => Some(day.and_time(time)),
            When::Sunrise(offset) => location?.sun(SolarEvent::Sunrise, offset, day),
            When::Sunset(offset) => location?.sun(SolarEvent::Sunset, offset, day),
        }
    }
}

fn parse_offset(text: &str) -> Option<TimeDelta> {
    if text.is_empty() {
        return Some(TimeDelta::zero());
    }
    let (sign, digits) = match text.split_at_checked(1)? {
        ("+", digits) => (1, digits),
        ("-", digits) => (-1, digits),
        _ => return None,
    };
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let minutes: i64 = digits.parse().ok()?;
    (minutes <= MAX_OFFSET_MINUTES).then(|| TimeDelta::minutes(sign * minutes))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn place(latitude: f64, longitude: f64, timezone: Tz) -> Location {
        Location {
            name: "Test".into(),
            latitude,
            longitude,
            timezone,
        }
    }

    pub fn toronto() -> Location {
        place(43.6532, -79.3832, Tz::America__Toronto)
    }

    fn day(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    fn assert_near(actual: Option<NaiveDateTime>, expected: &str) {
        let expected = NaiveDateTime::parse_from_str(expected, "%Y-%m-%d %H:%M").unwrap();
        let actual = actual.unwrap();
        let apart = (actual - expected).num_minutes().abs();
        assert!(apart <= 3, "{actual} is not close to {expected}");
    }

    #[test]
    fn only_valid_times_parse() {
        for good in ["07:30", "sunrise", "sunset", "sunset-30", "sunrise+180"] {
            assert!(When::parse(good).is_some(), "{good}");
        }
        for bad in [
            "",
            "7:30",
            "24:00",
            "sunset-",
            "sunset30",
            "sunset+181",
            "sunset+-5",
            "sunset é",
            "sunset+99999999999999999999",
            "Sunset",
            "dusk",
        ] {
            assert!(When::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn sun_times_follow_daylight_saving() {
        let (toronto, sunset) = (toronto(), When::parse("sunset").unwrap());
        let on = |d| sunset.on(day(d), Some(&toronto));
        assert_near(on("2016-01-01"), "2016-01-01 16:51");
        assert_near(on("2026-06-21"), "2026-06-21 21:03");
        // The clocks go forward on March 14, 2027.
        assert_near(on("2027-03-13"), "2027-03-13 18:18");
        assert_near(on("2027-03-14"), "2027-03-14 19:19");
    }

    #[test]
    fn sun_times_fall_on_the_right_day_everywhere() {
        let noon_ish = |l: Location| {
            let date = day("2026-03-20");
            let on = |w: &str| When::parse(w).unwrap().on(date, Some(&l)).unwrap();
            let (rise, set) = (on("sunrise"), on("sunset"));
            assert_eq!((rise.date(), set.date()), (date, date), "{l:?}");
            assert!(rise.hour() < 12 && set.hour() >= 12, "{l:?}");
        };
        noon_ish(toronto());
        noon_ish(place(35.69, 139.69, Tz::Asia__Tokyo));
        noon_ish(place(-36.85, 174.76, Tz::Pacific__Auckland));
        noon_ish(place(1.87, -157.43, Tz::Pacific__Kiritimati));
        noon_ish(place(-21.14, -175.2, Tz::Pacific__Tongatapu));
        noon_ish(place(21.31, -157.86, Tz::Pacific__Honolulu));
    }

    #[test]
    fn no_sunset_during_polar_day_or_without_a_location() {
        let tromso = place(69.65, 18.96, Tz::Europe__Oslo);
        let sunset = When::parse("sunset").unwrap();
        assert_eq!(sunset.on(day("2026-06-21"), Some(&tromso)), None);
        assert_eq!(sunset.on(day("2026-06-21"), None), None);
    }

    #[test]
    fn bad_locations_are_rejected() {
        assert!(toronto().validated().is_ok());
        assert!(place(91.0, 0.0, Tz::UTC).validated().is_err());
        assert!(place(0.0, 181.0, Tz::UTC).validated().is_err());
        let unnamed = Location {
            name: " ".into(),
            ..toronto()
        };
        assert!(unnamed.validated().is_err());
    }
}
