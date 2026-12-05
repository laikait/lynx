//! Five-field cron expressions, with the meaning cron gives them.

use jiff::civil::DateTime;

// How far ahead `next_after` looks: far enough for "29 February".
const HORIZON_DAYS: u32 = 1830;

const MONTHS: [&str; 12] = [
    "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
];
const DAYS: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];

/// `minute hour day-of-month month day-of-week`, parsed. Each field is the set
/// of values it allows, one bit each.
///
/// A field is `*`, a number, `a-b`, a list, or any of those with `/step`.
/// Months and weekdays also go by their three letters, and 7 is Sunday as 0 is.
/// As in cron, when both day fields are restricted either one is enough.
#[derive(Debug, Clone)]
pub(crate) struct Cron {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    // Whether the field was anything but `*`.
    day_given: bool,
    weekday_given: bool,
}

struct Field {
    min: u32,
    max: u32,
    // The name of `min`, of `min + 1`, and so on.
    names: &'static [&'static str],
}

const MINUTE: Field = Field {
    min: 0,
    max: 59,
    names: &[],
};
const HOUR: Field = Field {
    min: 0,
    max: 23,
    names: &[],
};
const DAY: Field = Field {
    min: 1,
    max: 31,
    names: &[],
};
const MONTH: Field = Field {
    min: 1,
    max: 12,
    names: &MONTHS,
};
const WEEKDAY: Field = Field {
    min: 0,
    max: 7,
    names: &DAYS,
};

impl Field {
    fn value(&self, text: &str) -> Result<u32, String> {
        let named = self.names.iter().position(|name| name.eq_ignore_ascii_case(text));
        let value = match named {
            Some(index) => self.min + index as u32,
            None if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) => {
                text.parse().map_err(|_| format!("\"{text}\" is too large"))?
            }
            None => return Err(format!("\"{text}\" is not a value")),
        };
        if value < self.min || value > self.max {
            return Err(format!("{value} is outside {}-{}", self.min, self.max));
        }
        Ok(value)
    }

    fn parse(&self, field: &str) -> Result<u64, String> {
        let mut allowed = 0u64;
        for part in field.split(',') {
            let (range, step) = match part.split_once('/') {
                Some((range, step)) => {
                    let parsed = step.parse::<u32>().ok().filter(|n| *n > 0);
                    (range, Some(parsed.ok_or_else(|| format!("\"{step}\" is not a step"))?))
                }
                None => (part, None),
            };
            let (from, to) = if range == "*" {
                (self.min, self.max)
            } else if let Some((from, to)) = range.split_once('-') {
                (self.value(from)?, self.value(to)?)
            } else {
                let from = self.value(range)?;
                // "5/10" is "from 5 on, every 10th".
                (from, if step.is_some() { self.max } else { from })
            };
            if from > to {
                return Err(format!("the range \"{range}\" runs backwards"));
            }
            for value in (from..=to).step_by(step.unwrap_or(1) as usize) {
                allowed |= 1 << value;
            }
        }
        Ok(allowed)
    }
}

fn has(set: u64, value: i8) -> bool {
    set & (1 << value) != 0
}

impl Cron {
    pub(crate) fn parse(expression: &str) -> Result<Self, String> {
        let written = expression.trim();
        let written = match written.to_ascii_lowercase().as_str() {
            "@yearly" | "@annually" => "0 0 1 1 *",
            "@monthly" => "0 0 1 * *",
            "@weekly" => "0 0 * * 0",
            "@daily" | "@midnight" => "0 0 * * *",
            "@hourly" => "0 * * * *",
            _ => written,
        };
        let fields: Vec<&str> = written.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = fields[..] else {
            return Err(format!("it has {} field(s) rather than 5", fields.len()));
        };
        let mut weekdays = WEEKDAY.parse(weekday)?;
        // 7 is Sunday too.
        if weekdays & (1 << 7) != 0 {
            weekdays = (weekdays & !(1 << 7)) | 1;
        }
        Ok(Self {
            minutes: MINUTE.parse(minute)?,
            hours: HOUR.parse(hour)?,
            days: DAY.parse(day)?,
            months: MONTH.parse(month)?,
            weekdays,
            day_given: day != "*",
            weekday_given: weekday != "*",
        })
    }

    fn on_date(&self, at: DateTime) -> bool {
        let day = has(self.days, at.day());
        let weekday = has(self.weekdays, at.weekday().to_sunday_zero_offset());
        let either = self.day_given && self.weekday_given;
        has(self.months, at.month()) && if either { day || weekday } else { day && weekday }
    }

    /// Whether this is the minute, on a wall clock.
    pub(crate) fn matches(&self, at: DateTime) -> bool {
        has(self.minutes, at.minute()) && has(self.hours, at.hour()) && self.on_date(at)
    }

    /// The first matching minute after that of `at`. `None` if there is none in
    /// five years, as with 30 February.
    pub(crate) fn next_after(&self, at: DateTime) -> Option<DateTime> {
        let mut date = at.date();
        for day in 0..=HORIZON_DAYS {
            if self.on_date(date.at(0, 0, 0, 0)) {
                for hour in (0..24i8).filter(|h| has(self.hours, *h)) {
                    for minute in (0..60i8).filter(|m| has(self.minutes, *m)) {
                        if day > 0 || (hour, minute) > (at.hour(), at.minute()) {
                            return Some(date.at(hour, minute, 0, 0));
                        }
                    }
                }
            }
            date = date.tomorrow().ok()?;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;

    fn cron(expression: &str) -> Cron {
        Cron::parse(expression).unwrap()
    }

    fn next(expression: &str, from: DateTime) -> String {
        let next = cron(expression).next_after(from);
        next.map_or_else(|| "never".to_owned(), |at| at.to_string())
    }

    #[test]
    fn lists_ranges_steps_and_names() {
        // 2026-12-07 is a Monday.
        let monday = date(2026, 12, 7).at(9, 15, 0, 0);

        assert!(cron("15,45 9-17 * * 1-5").matches(monday));
        assert!(cron("*/15 * * DEC MON").matches(monday));
        assert!(cron("5/10 * * * *").matches(monday));
        assert!(!cron("*/10 * * * *").matches(monday));
        assert!(!cron("15 9 * * SAT,SUN").matches(monday));
        let sunday = date(2026, 12, 6).at(0, 0, 0, 0);
        assert!(cron("0 0 * * 7").matches(sunday) && cron("@weekly").matches(sunday));
    }

    // "The 13th, and also every Friday", not "Friday the 13th".
    #[test]
    fn two_restricted_day_fields_mean_either() {
        let thirteenth = date(2026, 12, 13).at(0, 0, 0, 0);
        let friday = date(2026, 12, 11).at(0, 0, 0, 0);

        assert!(cron("0 0 13 * FRI").matches(thirteenth));
        assert!(cron("0 0 13 * FRI").matches(friday));
        assert!(!cron("0 0 13 * *").matches(friday));
    }

    #[test]
    fn the_next_time_is_after_this_minute() {
        let from = date(2026, 12, 6).at(10, 30, 45, 0);

        assert_eq!(next("* * * * *", from), "2026-12-06T10:31:00");
        assert_eq!(next("30 10 * * *", from), "2026-12-07T10:30:00");
        assert_eq!(next("0 3 1 * *", from), "2027-01-01T03:00:00");
        assert_eq!(next("0 0 29 2 *", from), "2028-02-29T00:00:00");
        assert_eq!(next("0 0 30 2 *", from), "never");
    }

    #[test]
    fn mistakes_are_refused() {
        for wrong in [
            "",
            "* * * *",
            "* * * * * *",
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * * 13 *",
            "* * * * 8",
            "5-1 * * * *",
            "*/0 * * * *",
            "1, * * * *",
            "-1 * * * *",
            "+5 * * * *",
            "* * * monday *",
            "@reboot",
        ] {
            assert!(Cron::parse(wrong).is_err(), "{wrong}");
        }
    }
}
