//! A time setting written as seconds (`600`) or as a span of units from the largest to the
//! smallest (`1 day 15 hours 6 minutes 42 seconds`, `90 s`, `2h30m`), read into whole seconds.
//!
//! Units are weeks, days, hours, minutes and seconds (the full words in singular or plural, or
//! `w d h m s`). A unit that is not smaller than the one before it ends the reading: what stands
//! before it is the value. A text with no unit at all is refused, and so is one that starts with a
//! word that is not a unit.
use serde::de::{self, Deserializer, Visitor};

const UNITS: [(&[&str], u64); 5] = [
    (&["w", "week", "weeks"], 604_800),
    (&["d", "day", "days"], 86_400),
    (&["h", "hour", "hours"], 3_600),
    (&["m", "minute", "minutes"], 60),
    (&["s", "second", "seconds"], 1),
];

/// The seconds a span of units names; see the module text for what is taken and what refused.
pub fn parse(text: &str) -> Result<u64, String> {
    let mut rest = text.trim();
    let (mut total, mut last_unit, mut seen) = (0u64, usize::MAX, false);
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        if digits == 0 {
            break;
        }
        let n: u64 = rest[..digits].parse().map_err(|_| format!("`{}` is too large a number", &rest[..digits]))?;
        let after = rest[digits..].trim_start();
        let word_len = after.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(after.len());
        let word = after[..word_len].to_ascii_lowercase();
        let Some(unit) = UNITS.iter().position(|(names, _)| names.contains(&word.as_str())) else { break };
        if unit <= last_unit && last_unit != usize::MAX {
            break;
        }
        total = n.checked_mul(UNITS[unit].1).and_then(|s| s.checked_add(total)).ok_or_else(|| format!("`{text}` is too long a time"))?;
        (last_unit, seen) = (unit, true);
        rest = after[word_len..].trim_start();
    }
    if !seen {
        return Err(format!("`{text}` has no unit: write seconds as a number, or a number and a unit (weeks, days, hours, minutes, seconds) from the largest to the smallest, like `1 hour 30 minutes`"));
    }
    Ok(total)
}

struct Secs;

impl<'de> Visitor<'de> for Secs {
    type Value = u64;
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("seconds as a whole number, or a span like `1 hour 30 minutes`")
    }
    fn visit_u64<E: de::Error>(self, v: u64) -> Result<u64, E> {
        Ok(v)
    }
    fn visit_i64<E: de::Error>(self, v: i64) -> Result<u64, E> {
        u64::try_from(v).map_err(|_| E::custom("a time cannot be negative"))
    }
    fn visit_str<E: de::Error>(self, v: &str) -> Result<u64, E> {
        parse(v).map_err(E::custom)
    }
}

/// `deserialize_with` for a `u64` of seconds.
pub fn secs<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    d.deserialize_any(Secs)
}

#[cfg(feature = "schema")]
pub fn secs_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({"type": ["integer", "string"], "description": "Seconds, or a span of units from the largest to the smallest: `1 day 15 hours 6 minutes 42 seconds`."})
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn units_from_the_largest_to_the_smallest_add_up() {
        assert_eq!(parse("1 day 15 hours 6 minutes 42 seconds"), Ok(86_400 + 15 * 3_600 + 360 + 42));
        assert_eq!(parse("2h30m"), Ok(9_000));
        assert_eq!(parse("1 week"), Ok(604_800));
    }

    #[test]
    fn a_unit_out_of_order_ends_the_reading_before_it() {
        assert_eq!(parse("5 minutes 2 hours"), Ok(300));
        assert_eq!(parse("1 hour 1 hour 5 minutes"), Ok(3_600));
        assert_eq!(parse("2 hours 7 fortnights"), Ok(7_200));
    }

    #[test]
    fn a_text_with_no_unit_is_refused_and_says_how_to_write_it() {
        for bad in ["", "soon", "90", "hours"] {
            let e = parse(bad).unwrap_err();
            assert!(e.contains("no unit") && e.contains("1 hour 30 minutes"), "{bad}: {e}");
        }
        assert!(parse("99999999999999999999 seconds").is_err());
    }
}
