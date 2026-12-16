use std::fmt;
use std::str::FromStr;

use crate::error::CodecError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TzOffset {
    seconds: i32,
}

impl TzOffset {
    pub const UTC: Self = Self { seconds: 0 };
    pub const JST: Self = Self { seconds: 9 * 3600 };

    pub const fn from_seconds(seconds: i32) -> Result<Self, CodecError> {
        if seconds < -18 * 3600 || seconds > 18 * 3600 {
            return Err(CodecError::InvalidTimezone(String::new()));
        }
        Ok(Self { seconds })
    }

    pub const fn as_seconds(self) -> i32 {
        self.seconds
    }
}

impl Default for TzOffset {
    fn default() -> Self {
        Self::UTC
    }
}

impl FromStr for TzOffset {
    type Err = CodecError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let s = raw.trim();
        if s.eq_ignore_ascii_case("UTC") || s.eq_ignore_ascii_case("Z") {
            return Ok(Self::UTC);
        }
        if s.eq_ignore_ascii_case("JST") {
            return Ok(Self::JST);
        }
        let (sign, rest) = if let Some(r) = s.strip_prefix('+') {
            (1i32, r)
        } else if let Some(r) = s.strip_prefix('-') {
            (-1i32, r)
        } else {
            return Err(CodecError::InvalidTimezone(raw.to_string()));
        };

        let (hours_str, mins_str) = if let Some((h, m)) = rest.split_once(':') {
            (h, m)
        } else if rest.len() == 4 {
            (&rest[..2], &rest[2..])
        } else if rest.len() == 2 {
            (rest, "00")
        } else {
            return Err(CodecError::InvalidTimezone(raw.to_string()));
        };

        if hours_str.len() != 2 || mins_str.len() != 2 {
            return Err(CodecError::InvalidTimezone(raw.to_string()));
        }
        let hours: i32 = hours_str
            .parse()
            .map_err(|_| CodecError::InvalidTimezone(raw.to_string()))?;
        let mins: i32 = mins_str
            .parse()
            .map_err(|_| CodecError::InvalidTimezone(raw.to_string()))?;
        if !(0..=18).contains(&hours) || !(0..=59).contains(&mins) || (hours == 18 && mins != 0) {
            return Err(CodecError::InvalidTimezone(raw.to_string()));
        }
        Ok(Self {
            seconds: sign * (hours * 3600 + mins * 60),
        })
    }
}

impl fmt::Display for TzOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.seconds == 0 {
            return f.write_str("UTC");
        }
        let sign = if self.seconds < 0 { '-' } else { '+' };
        let abs = self.seconds.abs();
        let hours = abs / 3600;
        let mins = (abs % 3600) / 60;
        write!(f, "{sign}{hours:02}:{mins:02}")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CenturyPivot(u8);

impl CenturyPivot {
    pub const DEFAULT: Self = Self(70);

    pub const fn new(pivot: u8) -> Result<Self, CodecError> {
        if pivot >= 100 {
            return Err(CodecError::InvalidCenturyPivot(pivot));
        }
        Ok(Self(pivot))
    }

    pub const fn value(self) -> u8 {
        self.0
    }

    pub const fn expand_year(self, two_digit: u8) -> Result<i32, CodecError> {
        if two_digit >= 100 {
            return Err(CodecError::InvalidBcd {
                offset: 0,
                byte: two_digit,
            });
        }
        let base = if two_digit >= self.0 { 1900 } else { 2000 };
        Ok(base + two_digit as i32)
    }
}

impl Default for CenturyPivot {
    fn default() -> Self {
        Self::DEFAULT
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct WinCalendarTime {
    pub year: i32,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub subsec_ns: u32,
}

impl WinCalendarTime {
    pub fn validate(&self) -> Result<(), CodecError> {
        if !(1..=9999).contains(&self.year) {
            return Err(CodecError::InvalidTimestamp(format!(
                "year {} out of range",
                self.year
            )));
        }
        if !(1..=12).contains(&self.month) {
            return Err(CodecError::InvalidTimestamp(format!(
                "month {} out of range",
                self.month
            )));
        }
        let max_day = days_in_month(self.year, self.month);
        if self.day < 1 || self.day > max_day {
            return Err(CodecError::InvalidTimestamp(format!(
                "day {} out of range for {}-{:02}",
                self.day, self.year, self.month
            )));
        }
        if self.hour > 23 || self.minute > 59 || self.second > 60 {
            return Err(CodecError::InvalidTimestamp(format!(
                "time {:02}:{:02}:{:02} out of range",
                self.hour, self.minute, self.second
            )));
        }
        if self.subsec_ns >= 1_000_000_000 {
            return Err(CodecError::InvalidTimestamp(format!(
                "subsec_ns {} out of range",
                self.subsec_ns
            )));
        }
        Ok(())
    }

    pub fn decode_bcd6(bytes: &[u8; 6], pivot: CenturyPivot) -> Result<Self, CodecError> {
        let yy = decode_bcd_byte(bytes[0], 0)?;
        let year = pivot.expand_year(yy)?;
        let month = decode_bcd_byte(bytes[1], 1)?;
        let day = decode_bcd_byte(bytes[2], 2)?;
        let hour = decode_bcd_byte(bytes[3], 3)?;
        let minute = decode_bcd_byte(bytes[4], 4)?;
        let second = decode_bcd_byte(bytes[5], 5)?;
        let cal = Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
            subsec_ns: 0,
        };
        cal.validate()?;
        Ok(cal)
    }

    pub fn encode_bcd6(&self) -> Result<[u8; 6], CodecError> {
        self.validate()?;
        let yy = u8::try_from(self.year.rem_euclid(100))
            .map_err(|_| CodecError::InvalidTimestamp("year out of BCD range".to_string()))?;
        Ok([
            encode_bcd_byte(yy)?,
            encode_bcd_byte(self.month)?,
            encode_bcd_byte(self.day)?,
            encode_bcd_byte(self.hour)?,
            encode_bcd_byte(self.minute)?,
            encode_bcd_byte(self.second)?,
        ])
    }

    pub fn decode_bcd7(bytes: &[u8; 7], subsec_ns: u32) -> Result<Self, CodecError> {
        let cc = decode_bcd_byte(bytes[0], 0)? as i32;
        let yy = decode_bcd_byte(bytes[1], 1)? as i32;
        let month = decode_bcd_byte(bytes[2], 2)?;
        let day = decode_bcd_byte(bytes[3], 3)?;
        let hour = decode_bcd_byte(bytes[4], 4)?;
        let minute = decode_bcd_byte(bytes[5], 5)?;
        let second = decode_bcd_byte(bytes[6], 6)?;
        let cal = Self {
            year: cc * 100 + yy,
            month,
            day,
            hour,
            minute,
            second,
            subsec_ns,
        };
        cal.validate()?;
        Ok(cal)
    }

    pub fn encode_bcd7(&self) -> Result<[u8; 7], CodecError> {
        self.validate()?;
        let cc = u8::try_from(self.year / 100)
            .map_err(|_| CodecError::InvalidTimestamp("century out of BCD range".to_string()))?;
        let yy = u8::try_from(self.year % 100)
            .map_err(|_| CodecError::InvalidTimestamp("year out of BCD range".to_string()))?;
        Ok([
            encode_bcd_byte(cc)?,
            encode_bcd_byte(yy)?,
            encode_bcd_byte(self.month)?,
            encode_bcd_byte(self.day)?,
            encode_bcd_byte(self.hour)?,
            encode_bcd_byte(self.minute)?,
            encode_bcd_byte(self.second)?,
        ])
    }

    pub fn to_utc_calendar(&self, tz: TzOffset) -> Result<Self, CodecError> {
        self.validate()?;
        if tz.seconds == 0 {
            return Ok(*self);
        }
        // Shift minute base at second=59 so leap seconds (second == 60) stay intact across zones.
        let is_leap_sec = self.second == 60;
        let sec_for_shift = if is_leap_sec { 59 } else { self.second };
        let base_secs = civil_to_unix_secs(
            self.year,
            self.month,
            self.day,
            self.hour,
            self.minute,
            sec_for_shift,
        ) - i64::from(tz.seconds);
        let (year, month, day, hour, minute, sec) = unix_secs_to_civil(base_secs);
        Ok(Self {
            year,
            month,
            day,
            hour,
            minute,
            second: if is_leap_sec { 60 } else { sec },
            subsec_ns: self.subsec_ns,
        })
    }

    pub fn to_unix_secs(&self, tz: TzOffset) -> Result<i64, CodecError> {
        self.validate()?;
        let secs = civil_to_unix_secs(
            self.year,
            self.month,
            self.day,
            self.hour,
            self.minute,
            self.second,
        );
        Ok(secs - i64::from(tz.seconds))
    }

    pub fn to_unix_nanos(&self, tz: TzOffset) -> Result<i64, CodecError> {
        let secs = self.to_unix_secs(tz)?;
        secs.checked_mul(1_000_000_000)
            .and_then(|ns| ns.checked_add(i64::from(self.subsec_ns)))
            .ok_or_else(|| {
                CodecError::InvalidTimestamp("nanosecond timestamp overflow".to_string())
            })
    }

    pub fn from_unix_nanos(unix_nanos: i64, tz: TzOffset) -> Result<Self, CodecError> {
        let secs = unix_nanos.div_euclid(1_000_000_000);
        let subsec_ns = unix_nanos.rem_euclid(1_000_000_000) as u32;
        let local_secs = secs
            .checked_add(i64::from(tz.seconds))
            .ok_or_else(|| CodecError::InvalidTimestamp("timezone shift overflow".to_string()))?;
        let (year, month, day, hour, minute, second) = unix_secs_to_civil(local_secs);
        let cal = Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
            subsec_ns,
        };
        cal.validate()?;
        Ok(cal)
    }

    pub fn day_of_year(&self) -> u16 {
        let mut doy = u16::from(self.day);
        for m in 1..self.month {
            doy += u16::from(days_in_month(self.year, m));
        }
        doy
    }

    #[cfg(feature = "mseed")]
    pub fn to_ns_time(&self, tz: TzOffset) -> Result<crust_mseed::NsTime, CodecError> {
        let utc = self.to_utc_calendar(tz)?;
        Ok(crust_mseed::NsTime::from_ymd_hms_ns(
            utc.year,
            utc.month,
            utc.day,
            utc.hour,
            utc.minute,
            utc.second,
            utc.subsec_ns,
        )?)
    }
}

impl fmt::Display for WinCalendarTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.subsec_ns == 0 {
            write!(
                f,
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
                self.year, self.month, self.day, self.hour, self.minute, self.second
            )
        } else {
            write!(
                f,
                "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:09}",
                self.year,
                self.month,
                self.day,
                self.hour,
                self.minute,
                self.second,
                self.subsec_ns
            )
        }
    }
}

pub(crate) fn decode_bcd_byte(byte: u8, offset: usize) -> Result<u8, CodecError> {
    let hi = byte >> 4;
    let lo = byte & 0x0f;
    if hi > 9 || lo > 9 {
        return Err(CodecError::InvalidBcd { offset, byte });
    }
    Ok(hi * 10 + lo)
}

pub(crate) fn decode_optional_bcd_byte(byte: u8) -> Option<u8> {
    let hi = byte >> 4;
    let lo = byte & 0x0f;
    if hi > 9 || lo > 9 {
        None
    } else {
        Some(hi * 10 + lo)
    }
}

pub(crate) fn encode_bcd_byte(val: u8) -> Result<u8, CodecError> {
    if val > 99 {
        return Err(CodecError::InvalidTimestamp(format!(
            "BCD component {val} exceeds 99"
        )));
    }
    Ok(((val / 10) << 4) | (val % 10))
}

const fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

const fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn civil_to_unix_secs(year: i32, month: u8, day: u8, hour: u8, minute: u8, second: u8) -> i64 {
    let y = i64::from(year) - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    days * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second)
}

fn unix_secs_to_civil(unix_secs: i64) -> (i32, u8, u8, u8, u8, u8) {
    let days = unix_secs.div_euclid(86_400);
    let rem = unix_secs.rem_euclid(86_400);
    let hour = (rem / 3600) as u8;
    let minute = ((rem % 3600) / 60) as u8;
    let second = (rem % 60) as u8;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = (y + i64::from(m <= 2)) as i32;
    (year, m as u8, d as u8, hour, minute, second)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_default_and_jst_offset() {
        assert_eq!(TzOffset::default(), TzOffset::UTC);
        assert_eq!("JST".parse::<TzOffset>(), Ok(TzOffset::JST));
        assert_eq!("+09:00".parse::<TzOffset>(), Ok(TzOffset::JST));
        assert_eq!(
            "-05:30".parse::<TzOffset>().map(|t| t.as_seconds()),
            Ok(-19_800)
        );
        assert!("+19:00".parse::<TzOffset>().is_err());
    }

    #[test]
    fn century_pivot_defaults_to_1970_2069() {
        let p = CenturyPivot::default();
        assert_eq!(p.expand_year(70), Ok(1970));
        assert_eq!(p.expand_year(99), Ok(1999));
        assert_eq!(p.expand_year(0), Ok(2000));
        assert_eq!(p.expand_year(69), Ok(2069));
    }

    #[test]
    fn leap_second_preserved_across_timezone_shift() {
        let jst_leap = WinCalendarTime {
            year: 2017,
            month: 1,
            day: 1,
            hour: 8,
            minute: 59,
            second: 60,
            subsec_ns: 0,
        };
        let utc = jst_leap
            .to_utc_calendar(TzOffset::JST)
            .expect("valid leap second");
        assert_eq!(
            utc,
            WinCalendarTime {
                year: 2016,
                month: 12,
                day: 31,
                hour: 23,
                minute: 59,
                second: 60,
                subsec_ns: 0,
            }
        );
    }

    #[test]
    fn bcd_roundtrip_and_corruption() {
        let bcd = [0x99, 0x11, 0x09, 0x06, 0x45, 0x60];
        let cal = WinCalendarTime::decode_bcd6(&bcd, CenturyPivot::DEFAULT).expect("valid");
        assert_eq!(cal.year, 1999);
        assert_eq!(cal.second, 60);
        assert_eq!(cal.encode_bcd6(), Ok(bcd));
        assert!(
            WinCalendarTime::decode_bcd6(&[0xAB, 1, 1, 0, 0, 0], CenturyPivot::DEFAULT).is_err()
        );
    }

    #[cfg(feature = "mseed")]
    #[test]
    fn ns_time_conversion_accepts_leap_second() {
        let utc_leap = WinCalendarTime {
            year: 2016,
            month: 12,
            day: 31,
            hour: 23,
            minute: 59,
            second: 60,
            subsec_ns: 0,
        };
        assert!(utc_leap.to_ns_time(TzOffset::UTC).is_ok());
    }
}
