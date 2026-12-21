//! Width-aware formatting for system-monitor readings.
//!
//! This is separate from [`crate::viz::UnitFmt`], which formats graph gutters.
//! The latter stays intentionally terse; this module pads every reading to an
//! exact terminal-cell width.

use crate::{termcaps, viz};
use std::fmt::Write as _;
use unicode_width::UnicodeWidthStr;

/// A monitor reading's presentation unit. This is distinct from
/// [`viz::Unit`], which describes graph-series storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    Percent,
    CpuCoreSum,
    Bytes,
    BitsPerSec,
    Count,
    Ratio,
    Hertz,
    Watts,
    WattHours,
    Volts,
    Amps,
    Rpm,
    Temp,
    Duration,
    Age,
    TimePlus,
}

impl Unit {
    pub const ALL: [Unit; 16] = [
        Unit::Percent,
        Unit::CpuCoreSum,
        Unit::Bytes,
        Unit::BitsPerSec,
        Unit::Count,
        Unit::Ratio,
        Unit::Hertz,
        Unit::Watts,
        Unit::WattHours,
        Unit::Volts,
        Unit::Amps,
        Unit::Rpm,
        Unit::Temp,
        Unit::Duration,
        Unit::Age,
        Unit::TimePlus,
    ];

    pub const fn default_width(self) -> usize {
        match self {
            Unit::Percent | Unit::Ratio | Unit::Age => 4,
            Unit::CpuCoreSum
            | Unit::Bytes
            | Unit::BitsPerSec
            | Unit::Count
            | Unit::Hertz
            | Unit::Watts
            | Unit::Amps
            | Unit::Temp
            | Unit::Duration => 5,
            Unit::WattHours | Unit::Volts => 6,
            Unit::Rpm => 7,
            Unit::TimePlus => 8,
        }
    }
}

/// The semantic state of a reading, keeping absent values distinct from zero.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Reading {
    Value(f64),
    Unknown,
    Warming,
    Denied,
    NotApplicable,
}

/// Terminal marks used for non-numeric readings and the dot zero style.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Marks {
    pub unknown: &'static str,
    pub warming: &'static str,
    pub zero: &'static str,
    pub denied: &'static str,
}

impl Marks {
    pub const fn from_glyphs(set: &'static termcaps::GlyphSet, denied: &'static str) -> Marks {
        Marks {
            unknown: set.emdash,
            warming: set.ellipsis,
            zero: set.middot,
            denied,
        }
    }

    /// The denied fallback is `?` until the host's `Glyph::Lock` is available.
    pub const UNICODE: Marks = Marks::from_glyphs(&termcaps::UNICODE, "?");
    /// ASCII marks are `-`, `...`, and `-`; denied remains `?`.
    pub const ASCII: Marks = Marks::from_glyphs(&termcaps::ASCII, "?");
}

/// How numeric zero values are represented.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ZeroStyle {
    #[default]
    Digit,
    Dot,
    Blank,
}

/// Formatting preferences and marks for one monitor surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NumFmt {
    pub units: viz::UnitFmt,
    pub zero: ZeroStyle,
    pub marks: Marks,
}

impl Default for NumFmt {
    fn default() -> Self {
        Self {
            units: viz::UnitFmt::RAW,
            zero: ZeroStyle::Digit,
            marks: Marks::UNICODE,
        }
    }
}

impl NumFmt {
    pub fn fmt(&self, value: f64, unit: Unit, width: usize) -> String {
        self.reading(Reading::Value(value), unit, width)
    }

    pub fn reading(&self, reading: Reading, unit: Unit, width: usize) -> String {
        let mut out = String::new();
        self.reading_into(&mut out, reading, unit, width);
        out
    }

    /// [`NumFmt::fmt`] appending to a caller-provided scratch string.
    pub fn fmt_into(&self, out: &mut String, value: f64, unit: Unit, width: usize) {
        self.reading_into(out, Reading::Value(value), unit, width);
    }

    /// [`NumFmt::reading`] appending to a caller-provided scratch string, so
    /// paint paths reuse one buffer instead of allocating the padded result.
    /// Output is byte-identical to `reading`.
    pub fn reading_into(&self, out: &mut String, reading: Reading, unit: Unit, width: usize) {
        if width == 0 {
            return;
        }
        match reading {
            Reading::Value(value) if !value.is_finite() => {
                push_fit_mark(out, self.marks.unknown, width);
            }
            Reading::Value(value) if value.abs() < f64::MIN_POSITIVE => match self.zero {
                ZeroStyle::Digit => push_fit(out, self.zero_value(unit), width),
                ZeroStyle::Dot => push_fit_mark(out, self.marks.zero, width),
                ZeroStyle::Blank => push_spaces(out, width),
            },
            Reading::Value(value)
                if matches!(unit, Unit::Duration | Unit::Age | Unit::TimePlus) && value < 0.0 =>
            {
                push_fit_mark(out, self.marks.unknown, width);
            }
            Reading::Value(value) => push_fit(
                out,
                &nonzero_or_overflow(self.format_value(value, unit, width), unit, width),
                width,
            ),
            Reading::Unknown => push_fit_mark(out, self.marks.unknown, width),
            Reading::Warming => push_fit_mark(out, self.marks.warming, width),
            Reading::Denied => push_fit_mark(out, self.marks.denied, width),
            Reading::NotApplicable => push_spaces(out, width),
        }
    }

    fn zero_value(&self, unit: Unit) -> &'static str {
        match unit {
            Unit::Percent => "0%",
            Unit::CpuCoreSum => "0.0",
            Unit::Bytes => "0B",
            Unit::BitsPerSec => "0.0b",
            Unit::Count => "0",
            Unit::Ratio => "0.00",
            Unit::Hertz => "0.0Hz",
            Unit::Watts => "0.0W",
            Unit::WattHours => "0.0Wh",
            Unit::Volts => "0.000V",
            Unit::Amps => "0.00A",
            Unit::Rpm => "0rpm",
            Unit::Temp => "0°", // ° has no GlyphSet field yet.
            Unit::Duration => "0s",
            Unit::Age => "0s",
            Unit::TimePlus => "0:00.00",
        }
    }

    fn format_value(&self, value: f64, unit: Unit, width: usize) -> String {
        match unit {
            Unit::Duration => duration(value, width),
            Unit::Age => age(value, width),
            Unit::TimePlus => timeplus(value, width),
            Unit::Percent => percent(value, width),
            Unit::CpuCoreSum => cpu_sum(value, width),
            Unit::Bytes => bytes(value, self.units.bytes.step() as f64, width),
            Unit::BitsPerSec => scaled(
                value * 8.0,
                1000.0,
                &["b", "K", "M", "G", "T"],
                &[1, 0],
                width,
            ),
            Unit::Count => count(value, width),
            Unit::Ratio => scaled(value, 1000.0, &["", "k", "M", "G", "T"], &[2, 1, 0], width),
            // Hertz is in raw Hz; FreqMode is intentionally ignored here.
            Unit::Hertz => scaled(
                value,
                1000.0,
                &["Hz", "k", "M", "G", "T"],
                &[2, 1, 0],
                width,
            ),
            Unit::Watts => scaled(value, 1000.0, &["W", "kW", "MW"], &[2, 1, 0], width),
            Unit::WattHours => scaled(value, 1000.0, &["Wh", "kWh", "MWh"], &[2, 1, 0], width),
            Unit::Volts => scaled(value, 1000.0, &["V", "kV"], &[3, 2, 1, 0], width),
            Unit::Amps => scaled(value, 1000.0, &["A", "kA"], &[2, 1, 0], width),
            Unit::Rpm => rpm(value, width),
            Unit::Temp => temperature(value, self.units.temp, width),
        }
    }
}

/// Format with raw preferences, digit zero, and Unicode marks.
pub fn fmt(value: f64, unit: Unit, width: usize) -> String {
    NumFmt::default().fmt(value, unit, width)
}

fn push_spaces(out: &mut String, n: usize) {
    out.extend(std::iter::repeat_n(' ', n));
}

/// Allocation-free twin of `fit` (test-only).
fn push_fit(out: &mut String, candidate: &str, width: usize) {
    let used = cells(candidate);
    if used > width {
        out.extend(std::iter::repeat_n('#', width));
        return;
    }
    push_spaces(out, width - used);
    out.push_str(candidate);
}

/// Allocation-free twin of `fit_mark` (test-only).
fn push_fit_mark(out: &mut String, mark: &str, width: usize) {
    let mut end = 0;
    for (index, c) in mark.char_indices() {
        let next_end = index + c.len_utf8();
        if cells(&mark[..next_end]) > width {
            break;
        }
        end = next_end;
    }
    let clipped = &mark[..end];
    push_spaces(out, width - cells(clipped));
    out.push_str(clipped);
}

fn cells(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

#[cfg(test)]
fn fit(candidate: &str, width: usize) -> String {
    let used = cells(candidate);
    if used > width {
        return "#".repeat(width);
    }
    pad_left(candidate, width - used)
}

/// `pad` spaces followed by `text`, in one allocation.
#[cfg(test)]
fn pad_left(text: &str, pad: usize) -> String {
    let mut out = String::with_capacity(pad + text.len());
    for _ in 0..pad {
        out.push(' ');
    }
    out.push_str(text);
    out
}

#[cfg(test)]
fn fit_mark(mark: &str, width: usize) -> String {
    let mut end = 0;
    for (index, c) in mark.char_indices() {
        let next_end = index + c.len_utf8();
        if cells(&mark[..next_end]) > width {
            break;
        }
        end = next_end;
    }
    let clipped = &mark[..end];
    pad_left(clipped, width - cells(clipped))
}

/// A nonzero value must never read as zero. When a unit formatter could only
/// produce a zero mantissa at this width (e.g. 0.4 at width 1), show the
/// overflow marks instead. Time units carry their own zero forms and are exempt,
/// as is temperature: its zero is a point on the scale, not an absence.
fn nonzero_or_overflow(rendered: String, unit: Unit, width: usize) -> String {
    if matches!(
        unit,
        Unit::Duration | Unit::Age | Unit::TimePlus | Unit::Temp
    ) {
        return rendered;
    }
    let trimmed = rendered.trim();
    let mantissa = trimmed.trim_end_matches(|ch: char| !(ch.is_ascii_digit() || ch == '.'));
    if mantissa.parse::<f64>().is_ok_and(|number| number == 0.0) {
        "#".repeat(width)
    } else {
        rendered
    }
}

fn candidate_preserves_nonzero(candidate: &str, value: f64, suffix: &str) -> bool {
    if value == 0.0 {
        return true;
    }
    candidate
        .strip_suffix(suffix)
        .unwrap_or(candidate)
        .parse::<f64>()
        .is_ok_and(|rendered| rendered != 0.0)
}

fn scaled(value: f64, divisor: f64, suffixes: &[&str], decimals: &[usize], width: usize) -> String {
    if !value.is_finite() {
        return "#".repeat(width);
    }
    let sign = if value.is_sign_negative() { "-" } else { "" };
    let mut magnitude = value.abs();
    let mut scale = 0;
    while magnitude >= 1000.0 && scale + 1 < suffixes.len() {
        magnitude /= divisor;
        scale += 1;
    }
    let mut mantissa = String::with_capacity(24);
    let mut candidate = String::with_capacity(24);
    let mut current = scale;
    let mut did_promote = false;
    loop {
        let scaled = value.abs() / divisor.powi(current as i32);
        let mut promote = false;
        for places in decimals {
            mantissa.clear();
            write!(mantissa, "{scaled:.precision$}", precision = *places)
                .expect("writing to String cannot fail");
            let rounded = mantissa.parse::<f64>().unwrap_or(f64::INFINITY);
            if rounded >= 1000.0 {
                promote = !did_promote && current + 1 < suffixes.len();
                break;
            }
            candidate.clear();
            write!(candidate, "{sign}{mantissa}{}", suffixes[current])
                .expect("writing to String cannot fail");
            if (value == 0.0 || rounded != 0.0) && cells(&candidate) <= width {
                return candidate;
            }
        }
        if !promote {
            break;
        }
        current += 1;
        did_promote = true;
    }
    "#".repeat(width)
}

fn bytes(value: f64, divisor: f64, width: usize) -> String {
    let suffixes = ["B", "K", "M", "G", "T", "P", "E"];
    let mut magnitude = value.abs();
    let mut scale = 0;
    while magnitude >= 1000.0 && scale + 1 < suffixes.len() {
        magnitude /= divisor;
        scale += 1;
    }
    let sign = if value.is_sign_negative() { "-" } else { "" };
    let mut mantissa = String::with_capacity(24);
    let mut candidate = String::with_capacity(24);
    let mut current = scale;
    let mut did_promote = false;
    loop {
        let mantissa_value = value.abs() / divisor.powi(current as i32);
        let decimals: &[usize] = if mantissa_value >= 100.0 {
            &[0]
        } else if mantissa_value >= 10.0 || mantissa_value.fract() == 0.0 {
            &[1, 0]
        } else {
            &[2, 1, 0]
        };
        let mut promote = false;
        for places in decimals {
            mantissa.clear();
            write!(
                mantissa,
                "{mantissa_value:.precision$}",
                precision = *places
            )
            .expect("writing to String cannot fail");
            let rounded = mantissa.parse::<f64>().unwrap_or(f64::INFINITY);
            if rounded >= 1000.0 {
                promote = !did_promote && current + 1 < suffixes.len();
                break;
            }
            candidate.clear();
            write!(candidate, "{sign}{mantissa}{}", suffixes[current])
                .expect("writing to String cannot fail");
            if (value == 0.0 || rounded != 0.0) && cells(&candidate) <= width {
                return candidate;
            }
        }
        if !promote {
            break;
        }
        current += 1;
        did_promote = true;
    }
    "#".repeat(width)
}

fn percent(v: f64, width: usize) -> String {
    let mut candidate = format!("{v:.0}%");
    if cells(&candidate) <= width && candidate_preserves_nonzero(&candidate, v, "%") {
        return candidate;
    }
    candidate = format!("{v:.0}");
    if cells(&candidate) <= width && candidate_preserves_nonzero(&candidate, v, "") {
        return candidate;
    }
    if v != 0.0 && v.abs() < 0.5 {
        // Rounds to zero: say "under one" rather than claim nothing happened.
        if v > 0.0 {
            for under in ["<1%", "<1"] {
                if cells(under) <= width {
                    return under.into();
                }
            }
        }
        return "#".repeat(width);
    }
    scaled(v, 1000.0, &["%", "k"], &[0], width)
}

fn cpu_sum(v: f64, width: usize) -> String {
    let decimal = format!("{v:.1}");
    if cells(&decimal) <= width && candidate_preserves_nonzero(&decimal, v, "") {
        return decimal;
    }
    if v.abs() < 10_000.0 {
        let integer = format!("{v:.0}");
        if cells(&integer) <= width && candidate_preserves_nonzero(&integer, v, "") {
            return integer;
        }
    }
    scaled(v, 1000.0, &["", "k", "M", "G"], &[0], width)
}

fn count(v: f64, width: usize) -> String {
    if v.abs() < 10.0 && v.fract() != 0.0 {
        let candidate = format!("{v:.1}");
        if cells(&candidate) <= width {
            return candidate;
        }
    }
    if v.abs() < 10_000.0 {
        let candidate = format!("{v:.0}");
        if cells(&candidate) <= width {
            return candidate;
        }
    }
    scaled(v, 1000.0, &["", "k", "M", "G", "T"], &[0], width)
}

fn temperature(v: f64, scale: viz::TempScale, width: usize) -> String {
    let shown = match scale {
        viz::TempScale::Celsius => v,
        viz::TempScale::Fahrenheit => v * 9.0 / 5.0 + 32.0,
    };
    if !shown.is_finite() {
        return "#".repeat(width);
    }
    // Other candidates keep Rust's ties-to-even formatting; integer temperatures
    // use half-away-from-zero rounding for intuitive readings. A reading that
    // rounds to zero is a real temperature (0°F, 0.03°C), so zero is accepted,
    // without a misleading minus sign.
    for candidate in [format!("{shown:.1}°"), format!("{:.0}°", shown.round())] {
        let candidate = match candidate.strip_prefix('-') {
            Some(rest)
                if rest
                    .strip_suffix('°')
                    .and_then(|mantissa| mantissa.parse::<f64>().ok())
                    == Some(0.0) =>
            {
                rest.to_owned()
            }
            _ => candidate,
        };
        if cells(&candidate) <= width {
            return candidate;
        }
    }
    "#".repeat(width)
}

fn rpm(v: f64, width: usize) -> String {
    let full = format!("{v:.0}rpm");
    if cells(&full) <= width && candidate_preserves_nonzero(&full, v, "rpm") {
        return full;
    }
    scaled(v, 1000.0, &["", "k", "M", "G"], &[1, 0], width)
}

fn duration(v: f64, width: usize) -> String {
    let n = v.floor() as u64;
    let days = n / 86_400;
    let hours = n / 3_600 % 24;
    let minutes = n / 60 % 60;
    let seconds = n % 60;
    let full = if days >= 100 {
        format!("{days}d")
    } else if days > 0 {
        format!("{days}d{hours:02}h")
    } else if n >= 3_600 {
        format!("{}h{:02}m", n / 3_600, minutes)
    } else if n >= 60 {
        format!("{}m{:02}", n / 60, seconds)
    } else {
        format!("{n}s")
    };
    if cells(&full) <= width {
        return full;
    }
    let compact = if days > 0 {
        format!("{days}d{hours:02}")
    } else if n >= 3_600 {
        format!("{}h{:02}", n / 3_600, minutes)
    } else if n >= 60 {
        format!("{}m{:02}", n / 60, seconds)
    } else {
        format!("{n}s")
    };
    if cells(&compact) <= width {
        return compact;
    }
    if (60..3_600).contains(&n) {
        let short_minutes = format!("{}m", n / 60);
        if cells(&short_minutes) <= width {
            return short_minutes;
        }
    }
    // Hours and days degrade to their leading unit the same way minutes do,
    // rather than overflowing while a truthful reading would fit.
    if days == 0 && n >= 3_600 {
        let short_hours = format!("{}h", n / 3_600);
        if cells(&short_hours) <= width {
            return short_hours;
        }
    }
    if (1..7).contains(&days) {
        let short_days = format!("{days}d");
        if cells(&short_days) <= width {
            return short_days;
        }
    }
    if days >= 7 {
        let weeks = format!("{}w", days / 7);
        if cells(&weeks) <= width {
            return weeks;
        }
    }
    compact
}

fn age(v: f64, width: usize) -> String {
    let n = v.floor() as u64;
    let (amount, suffix) = if n >= 604_800 {
        (n / 604_800, "w")
    } else if n >= 86_400 {
        (n / 86_400, "d")
    } else if n >= 3_600 {
        (n / 3_600, "h")
    } else if n >= 60 {
        (n / 60, "m")
    } else {
        (n, "s")
    };
    let rendered = format!("{amount}{suffix}");
    if cells(&rendered) <= width {
        rendered
    } else {
        "#".repeat(width)
    }
}

fn timeplus(v: f64, width: usize) -> String {
    let n = v.floor() as u64;
    let candidate = if n < 3_600 {
        let cs = (v * 100.0).floor() as u64 % 100;
        format!("{}:{:02}.{:02}", n / 60, n % 60, cs)
    } else if n < 360_000 {
        format!("{}h{:02}:{:02}", n / 3_600, n / 60 % 60, n % 60)
    } else {
        format!("{}d{:02}h", n / 86_400, n / 3_600 % 24)
    };
    if cells(&candidate) <= width {
        candidate
    } else {
        "#".repeat(width)
    }
}

#[cfg(test)]
mod tests {
    use super::{Marks, NumFmt, Reading, Unit, ZeroStyle, fmt};
    use crate::{termcaps, viz};
    use unicode_width::UnicodeWidthStr;

    fn formatter(marks: Marks, zero: ZeroStyle) -> NumFmt {
        NumFmt {
            units: viz::UnitFmt::RAW,
            zero,
            marks,
        }
    }

    #[test]
    fn every_unit_and_width_is_exactly_that_wide() {
        let mut values = vec![
            0.0,
            -0.0,
            0.4,
            0.04,
            f64::from_bits(1),
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MAX,
        ];
        for exponent in -3..=15 {
            let decade = 10_f64.powi(exponent);
            for factor in [1.0, 0.9995, 0.95, 9.995, 99.95, 999.5, 1023.5] {
                values.push(decade * factor);
            }
        }
        let negatives: Vec<f64> = values
            .iter()
            .copied()
            .filter(|value| value.is_finite())
            .map(|value| -value)
            .collect();
        values.extend(negatives);
        for unit in Unit::ALL {
            for width in 0..=8 {
                for &value in &values {
                    let out = fmt(value, unit, width);
                    assert_eq!(
                        UnicodeWidthStr::width(out.as_str()),
                        width,
                        "{unit:?} {value:?} w{width}: {out:?}"
                    );
                    // Subnormals are formatted as zero by design (see the `Reading::Value` arm).
                    if value.is_finite() && value.abs() >= f64::MIN_POSITIVE {
                        let rendered = out.trim();
                        // A negative zero ("-0", "-0%") is wrong; "-0.4" is a real value.
                        assert!(
                            !rendered.starts_with("-0") || rendered.starts_with("-0."),
                            "{unit:?} {value:?} w{width}: {out:?}"
                        );
                        // Temperature zero is a real reading (THE-3406).
                        if !matches!(
                            unit,
                            Unit::Duration | Unit::Age | Unit::TimePlus | Unit::Temp
                        ) {
                            let suffixes = [
                                "kWh", "MWh", "kW", "MW", "kV", "kA", "rpm", "Hz", "Wh", "W", "V",
                                "A", "°", "%", "B", "K", "M", "G", "T", "P", "E", "k", "b",
                            ];
                            let numeric = suffixes
                                .iter()
                                .find_map(|suffix| {
                                    rendered
                                        .strip_suffix(suffix)
                                        .and_then(|mantissa| mantissa.parse::<f64>().ok())
                                })
                                .or_else(|| rendered.parse::<f64>().ok());
                            if let Some(mantissa) = numeric {
                                assert_ne!(mantissa, 0.0, "{unit:?} {value:?} w{width}: {out:?}");
                            }
                            let scaled_suffixes = [
                                "kWh", "MWh", "kW", "MW", "kV", "kA", "K", "M", "G", "T", "P", "E",
                                "k",
                            ];
                            if let Some(mantissa) = scaled_suffixes.iter().find_map(|suffix| {
                                rendered
                                    .strip_suffix(suffix)
                                    .and_then(|mantissa| mantissa.parse::<f64>().ok())
                            }) {
                                assert!(
                                    mantissa.abs() < 1000.0,
                                    "{unit:?} {value:?} w{width}: {out:?}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn readings_and_marks_preserve_exact_width() {
        let readings = [
            Reading::Unknown,
            Reading::Warming,
            Reading::Denied,
            Reading::NotApplicable,
            Reading::Value(1.0),
            Reading::Value(0.0),
            Reading::Value(f64::NAN),
        ];
        for marks in [Marks::UNICODE, Marks::ASCII] {
            for width in 0..=8 {
                for unit in Unit::ALL {
                    for reading in readings {
                        assert_eq!(
                            UnicodeWidthStr::width(
                                formatter(marks, ZeroStyle::Digit)
                                    .reading(reading, unit, width)
                                    .as_str()
                            ),
                            width,
                            "{unit:?} {reading:?} w{width}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn rounding_promotes_on_rendered_mantissa() {
        let decimal = NumFmt {
            units: viz::UnitFmt {
                bytes: viz::ByteBase::Decimal,
                ..viz::UnitFmt::RAW
            },
            ..NumFmt::default()
        };
        assert_eq!(decimal.fmt(999_500.0, Unit::Bytes, 4), "1.0M");
        assert_eq!(decimal.fmt(999_500.0, Unit::Bytes, 5), "1.00M");
        let binary = NumFmt {
            units: viz::UnitFmt {
                bytes: viz::ByteBase::Binary,
                ..viz::UnitFmt::RAW
            },
            ..NumFmt::default()
        };
        assert_eq!(binary.fmt(999.5 * 1024.0, Unit::Bytes, 4), "1.0M");
        assert_eq!(fmt(9.9951, Unit::Watts, 5), "10.0W");
        assert_eq!(fmt(99.96, Unit::Watts, 5), " 100W");
        assert_eq!(fmt(99.96, Unit::Temp, 5), " 100°");
    }

    #[test]
    fn default_widths_and_byte_base_are_stable() {
        let expected = [4, 5, 5, 5, 5, 4, 5, 5, 6, 6, 5, 7, 5, 5, 4, 8];
        for (unit, width) in Unit::ALL.into_iter().zip(expected) {
            assert_eq!(unit.default_width(), width, "{unit:?}");
        }
        let decimal = NumFmt {
            units: viz::UnitFmt {
                bytes: viz::ByteBase::Decimal,
                ..viz::UnitFmt::RAW
            },
            ..NumFmt::default()
        };
        assert_eq!(decimal.fmt(1_000_000.0, Unit::Bytes, 5), " 1.0M");
        assert_eq!(fmt(1_000_000.0, Unit::Bytes, 5), " 977K");
    }

    #[test]
    fn golden_units_and_preferences() {
        assert_eq!(fmt(7.0, Unit::Percent, 4), "  7%");
        assert_eq!(fmt(912.0, Unit::CpuCoreSum, 5), "912.0");
        assert_eq!(fmt(912.0, Unit::CpuCoreSum, 4), " 912");
        assert_eq!(fmt(1_610_612_736.0, Unit::Bytes, 5), "1.50G");
        assert_eq!(fmt(125.0, Unit::BitsPerSec, 5), " 1.0K");
        assert_eq!(fmt(48_000.0, Unit::Count, 5), "  48k");
        assert_eq!(fmt(1.42, Unit::Ratio, 4), "1.42");
        assert_eq!(fmt(772_000_000.0, Unit::Hertz, 5), " 772M");
        assert_eq!(fmt(5_160_000_000.0, Unit::Hertz, 5), "5.16G");
        assert_eq!(fmt(4.82, Unit::Watts, 5), "4.82W");
        assert_eq!(fmt(53.6, Unit::WattHours, 6), "53.6Wh");
        assert_eq!(fmt(17.47, Unit::Volts, 6), "17.47V");
        assert_eq!(fmt(4.90, Unit::Amps, 5), "4.90A");
        assert_eq!(fmt(6182.0, Unit::Rpm, 7), "6182rpm");
        assert_eq!(fmt(6182.0, Unit::Rpm, 4), "6.2k");
        assert_eq!(fmt(90.5, Unit::Temp, 5), "90.5°");
        assert_eq!(fmt(90.5, Unit::Temp, 4), " 91°");
        assert_eq!(fmt(45.0, Unit::Duration, 5), "  45s");
        assert_eq!(fmt(243.0, Unit::Duration, 4), "4m03");
        assert_eq!(fmt(720.0, Unit::Duration, 4), " 12m");
        assert_eq!(fmt(86_400.0 * 3.0 + 14_400.0, Unit::Duration, 5), "3d04h");
        assert_eq!(fmt(86_400.0 * 123.0, Unit::Duration, 5), " 123d");
        assert_eq!(fmt(86_400.0 * 10.0, Unit::Duration, 5), "10d00");
        assert_eq!(fmt(86_400.0 * 13.0, Unit::Duration, 5), "13d00");
        assert_eq!(fmt(86_400.0 * 98.0, Unit::Duration, 3), "14w");
        assert_eq!(fmt(12.0, Unit::Age, 4), " 12s");
        let fahrenheit = NumFmt {
            units: viz::UnitFmt {
                temp: viz::TempScale::Fahrenheit,
                ..viz::UnitFmt::RAW
            },
            ..NumFmt::default()
        };
        assert_eq!(fahrenheit.fmt(100.0, Unit::Temp, 5), " 212°");
        // THE-3406: 0°F (and readings that round to zero) are real temperatures,
        // not overflow, and never carry a minus sign.
        assert_eq!(fahrenheit.fmt(-160.0 / 9.0, Unit::Temp, 5), " 0.0°");
        assert_eq!(fahrenheit.fmt(-160.0 / 9.0, Unit::Temp, 3), " 0°");
        assert_eq!(fmt(0.03, Unit::Temp, 4), "0.0°");
        assert_eq!(fmt(-0.03, Unit::Temp, 4), "0.0°");
        assert_eq!(fmt(-0.3, Unit::Temp, 3), " 0°");
        assert_eq!(fmt(4096.0, Unit::Bytes, 5), " 4.0K");

        assert_eq!(fmt(4096.0, Unit::Bytes, 4), "4.0K");
        assert_eq!(fmt(125.0, Unit::BitsPerSec, 4), "1.0K");
        assert_eq!(fmt(48_000.0, Unit::Count, 4), " 48k");
        assert_eq!(fmt(12_000.0, Unit::Hertz, 4), " 12k");
        assert_eq!(fmt(4.8, Unit::Watts, 4), "4.8W");
        assert_eq!(fmt(12.0, Unit::Volts, 4), " 12V");
        assert_eq!(fmt(4.9, Unit::Amps, 4), "4.9A");
        assert_eq!(fmt(360_000.0, Unit::TimePlus, 4), "####");
    }

    #[test]
    fn states_zero_styles_and_marks() {
        assert_eq!(fmt(f64::NAN, Unit::Bytes, 5), "    —");
        assert_eq!(
            formatter(Marks::ASCII, ZeroStyle::Digit).fmt(f64::INFINITY, Unit::Bytes, 5),
            "    -"
        );
        assert_eq!(fmt(100.0, Unit::Percent, 2), "##");
        assert_eq!(fmt(400.0, Unit::Count, 2), "##");
        assert_eq!(fmt(500.0, Unit::Bytes, 3), "###");
        assert_eq!(fmt(50.0, Unit::Bytes, 2), "##");
        assert_eq!(fmt(400.0, Unit::Hertz, 2), "##");
        assert_eq!(
            formatter(Marks::UNICODE, ZeroStyle::Dot).fmt(0.0, Unit::Count, 3),
            "  ·"
        );
        assert_eq!(
            formatter(Marks::UNICODE, ZeroStyle::Blank).fmt(-0.0, Unit::Count, 3),
            "   "
        );
        assert_eq!(fmt(0.0, Unit::Bytes, 3), " 0B");
        assert_eq!(
            formatter(Marks::ASCII, ZeroStyle::Digit).reading(Reading::Unknown, Unit::Bytes, 3),
            "  -"
        );
        assert_eq!(
            formatter(Marks::ASCII, ZeroStyle::Digit).reading(Reading::Warming, Unit::Bytes, 2),
            ".."
        );
        assert_eq!(Marks::from_glyphs(&termcaps::ASCII, "LOCK").denied, "LOCK");
    }

    /// Narrow columns degrade hours and days to their leading unit, as minutes
    /// already do, instead of overflowing to `###`.
    #[test]
    fn narrow_durations_degrade_hours_and_days_like_minutes() {
        assert_eq!(fmt(43_500.0, Unit::Duration, 4), " 12h");
        assert_eq!(fmt(43_500.0, Unit::Duration, 3), "12h");
        assert_eq!(fmt(7_200.0, Unit::Duration, 2), "2h");
        assert_eq!(fmt(86_400.0 * 3.0 + 14_400.0, Unit::Duration, 3), " 3d");
        assert_eq!(fmt(86_400.0 * 3.0 + 14_400.0, Unit::Duration, 2), "3d");
        // Existing forms are unchanged where they fit.
        assert_eq!(fmt(43_500.0, Unit::Duration, 5), "12h05");
        assert_eq!(fmt(86_400.0 * 98.0, Unit::Duration, 3), "14w");
    }

    #[test]
    fn durations_floor_and_timeplus_forms() {
        assert_eq!(fmt(59.9, Unit::Duration, 5), "  59s");
        assert_eq!(fmt(3599.0, Unit::Duration, 5), "59m59");
        assert_eq!(fmt(43_533.0, Unit::TimePlus, 8), "12h05:33");
        assert_eq!(fmt(5.12, Unit::TimePlus, 8), " 0:05.12");
        assert_eq!(fmt(360_000.0, Unit::TimePlus, 8), "   4d04h");
    }

    mod equivalence {
        use super::super::{bytes, cells, fit, fit_mark, scaled};
        use super::formatter;
        use crate::numfmt::Marks;
        use crate::numfmt::{Reading, Unit, ZeroStyle};

        fn reference_fit(candidate: String, width: usize) -> String {
            let used = cells(&candidate);
            if used > width {
                return "#".repeat(width);
            }
            format!("{}{}", " ".repeat(width - used), candidate)
        }

        fn reference_fit_mark(mark: &str, width: usize) -> String {
            let mut clipped = String::new();
            for c in mark.chars() {
                let mut next = clipped.clone();
                next.push(c);
                if cells(&next) > width {
                    break;
                }
                clipped.push(c);
            }
            format!("{}{}", " ".repeat(width - cells(&clipped)), clipped)
        }

        fn reference_scaled(
            value: f64,
            divisor: f64,
            suffixes: &[&str],
            decimals: &[usize],
            width: usize,
        ) -> String {
            if !value.is_finite() {
                return "#".repeat(width);
            }
            let sign = if value.is_sign_negative() { "-" } else { "" };
            let mut magnitude = value.abs();
            let mut scale = 0;
            while magnitude >= 1000.0 && scale + 1 < suffixes.len() {
                magnitude /= divisor;
                scale += 1;
            }
            let mut current = scale;
            let mut did_promote = false;
            loop {
                let scaled = value.abs() / divisor.powi(current as i32);
                let mut promote = false;
                for places in decimals {
                    let mantissa = format!("{scaled:.precision$}", precision = *places);
                    let rounded = mantissa.parse::<f64>().unwrap_or(f64::INFINITY);
                    if rounded >= 1000.0 {
                        promote = !did_promote && current + 1 < suffixes.len();
                        break;
                    }
                    let candidate = format!("{sign}{mantissa}{}", suffixes[current]);
                    if (value == 0.0 || rounded != 0.0) && cells(&candidate) <= width {
                        return candidate;
                    }
                }
                if !promote {
                    break;
                }
                current += 1;
                did_promote = true;
            }
            "#".repeat(width)
        }

        fn reference_bytes(value: f64, divisor: f64, width: usize) -> String {
            let suffixes = ["B", "K", "M", "G", "T", "P", "E"];
            let mut magnitude = value.abs();
            let mut scale = 0;
            while magnitude >= 1000.0 && scale + 1 < suffixes.len() {
                magnitude /= divisor;
                scale += 1;
            }
            let sign = if value.is_sign_negative() { "-" } else { "" };
            let mut current = scale;
            let mut did_promote = false;
            loop {
                let mantissa_value = value.abs() / divisor.powi(current as i32);
                let decimals: &[usize] = if mantissa_value >= 100.0 {
                    &[0]
                } else if mantissa_value >= 10.0 || mantissa_value.fract() == 0.0 {
                    &[1, 0]
                } else {
                    &[2, 1, 0]
                };
                let mut promote = false;
                for places in decimals {
                    let mantissa = format!("{mantissa_value:.precision$}", precision = *places);
                    let rounded = mantissa.parse::<f64>().unwrap_or(f64::INFINITY);
                    if rounded >= 1000.0 {
                        promote = !did_promote && current + 1 < suffixes.len();
                        break;
                    }
                    let candidate = format!("{sign}{mantissa}{}", suffixes[current]);
                    if (value == 0.0 || rounded != 0.0) && cells(&candidate) <= width {
                        return candidate;
                    }
                }
                if !promote {
                    break;
                }
                current += 1;
                did_promote = true;
            }
            "#".repeat(width)
        }

        fn values() -> Vec<f64> {
            let mut values = vec![
                0.0,
                -0.0,
                f64::NAN,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::MAX,
                0.4,
                0.04,
                f64::from_bits(1),
            ];
            for exponent in -3..=15 {
                for factor in [1.0, 0.9995, 0.95, 9.995, 99.95, 999.5, 1023.5] {
                    values.push(10_f64.powi(exponent) * factor);
                }
            }
            let negatives: Vec<f64> = values
                .iter()
                .copied()
                .filter(|value| value.is_finite())
                .map(|value| -value)
                .collect();
            values.extend(negatives);
            values
        }

        #[test]
        fn reading_into_matches_reading_and_appends() {
            let readings = [
                Reading::Value(0.0),
                Reading::Value(0.4),
                Reading::Value(1234.5),
                Reading::Value(-7.0),
                Reading::Value(f64::NAN),
                Reading::Value(9.9e12),
                Reading::Unknown,
                Reading::Warming,
                Reading::Denied,
                Reading::NotApplicable,
            ];
            let units = [
                Unit::Percent,
                Unit::Bytes,
                Unit::Count,
                Unit::Temp,
                Unit::Duration,
            ];
            for zero in [ZeroStyle::Digit, ZeroStyle::Dot, ZeroStyle::Blank] {
                let f = formatter(Marks::UNICODE, zero);
                for reading in readings {
                    for unit in units {
                        for width in 0..=9 {
                            let mut out = String::from("pre");
                            f.reading_into(&mut out, reading, unit, width);
                            assert_eq!(
                                out,
                                format!("pre{}", f.reading(reading, unit, width)),
                                "{reading:?} {unit:?} {width}"
                            );
                        }
                    }
                }
            }
        }

        #[test]
        fn fit_matches_the_allocating_reference() {
            for candidate in ["", "0", "12%", "1.5K", "日", "é", "ab日"] {
                for width in 0..=8 {
                    assert_eq!(
                        fit(candidate, width),
                        reference_fit(candidate.to_string(), width),
                        "candidate {candidate:?} width {width}"
                    );
                }
            }
        }

        #[test]
        fn fit_mark_matches_the_allocating_reference() {
            let marks = [Marks::UNICODE, Marks::ASCII];
            let mut candidates = Vec::new();
            for mark_set in marks {
                candidates.extend([
                    mark_set.unknown,
                    mark_set.warming,
                    mark_set.zero,
                    mark_set.denied,
                ]);
            }
            candidates.extend(["日本", "e\u{301}x", "\u{200d}", "", "abcdef"]);
            for mark in candidates {
                for width in 0..=7 {
                    assert_eq!(
                        fit_mark(mark, width),
                        reference_fit_mark(mark, width),
                        "mark {mark:?} width {width}"
                    );
                }
            }
        }

        #[test]
        fn scaled_matches_the_allocating_reference() {
            let tables: &[(&[&str], &[usize])] = &[
                (&["b", "K", "M", "G", "T"], &[1, 0]),
                (&["", "k", "M", "G", "T"], &[2, 1, 0]),
                (&["Hz", "k", "M", "G", "T"], &[2, 1, 0]),
                (&["W", "kW", "MW"], &[2, 1, 0]),
                (&["V", "kV"], &[3, 2, 1, 0]),
                (&["%", "k"], &[0]),
            ];
            for value in values() {
                for width in 1..=9 {
                    for (suffixes, decimals) in tables {
                        assert_eq!(
                            scaled(value, 1000.0, suffixes, decimals, width),
                            reference_scaled(value, 1000.0, suffixes, decimals, width),
                            "value bits {:#018x}, width {width}, table {suffixes:?}/{decimals:?}",
                            value.to_bits()
                        );
                    }
                }
            }
        }

        #[test]
        fn bytes_matches_the_allocating_reference() {
            for value in values() {
                for width in 1..=9 {
                    for divisor in [1000.0, 1024.0] {
                        assert_eq!(
                            bytes(value, divisor, width),
                            reference_bytes(value, divisor, width),
                            "value bits {:#018x}, width {width}, divisor {divisor}",
                            value.to_bits()
                        );
                    }
                }
            }
        }
    }
}
