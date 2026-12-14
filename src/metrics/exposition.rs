//! The Prometheus text exposition format, version 0.0.4, written by hand
//! (no metrics crate: the metric set is fixed and small). See
//! <https://prometheus.io/docs/instrumenting/exposition_formats/>.
//!
//! Each family is written once, `# HELP` and `# TYPE` first, then its
//! samples. Label values are escaped (`\`, `"`, line feed); any other
//! control character is replaced, so a value can never end a line early.

use std::fmt::Write as _;

/// The `Content-Type` of a scrape response.
pub const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// A family's type, as written on its `# TYPE` line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Counter,
    Gauge,
    Histogram,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Counter => "counter",
            Self::Gauge => "gauge",
            Self::Histogram => "histogram",
        }
    }
}

/// A sample's value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Value {
    Int(u64),
    Float(f64),
}

/// Label names and values for one sample, in the order written.
pub type Labels<'a> = &'a [(&'static str, &'a str)];

/// A histogram's state: cumulative counts at each upper bound (seconds),
/// the sum of observations, and their count.
#[derive(Debug, Clone, PartialEq)]
pub struct HistogramSample {
    pub buckets: Vec<(f64, u64)>,
    pub sum: f64,
    pub count: u64,
}

/// A scrape response being written.
#[derive(Debug, Default)]
pub struct Exposition {
    out: String,
}

impl Exposition {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// One family of counters or gauges: its `# HELP` and `# TYPE` lines and
    /// every sample, sorted by labels so scrapes are stable.
    pub fn family<'a>(
        &mut self,
        name: &'static str,
        kind: Kind,
        help: &'static str,
        samples: impl IntoIterator<Item = (Vec<(&'static str, &'a str)>, Value)>,
    ) {
        debug_assert!(kind != Kind::Histogram, "use `histogram`");
        self.header(name, kind, help);
        let mut samples: Vec<_> = samples.into_iter().collect();
        samples.sort_by(|(a, _), (b, _)| a.cmp(b));
        for (labels, value) in samples {
            self.sample(name, &labels, value);
        }
    }

    /// One histogram with no labels: `_bucket` lines (cumulative, ending
    /// with `+Inf`), `_sum` and `_count`.
    pub fn histogram(&mut self, name: &'static str, help: &'static str, sample: &HistogramSample) {
        self.header(name, Kind::Histogram, help);
        let bucket = format!("{name}_bucket");
        for &(bound, count) in &sample.buckets {
            let le = float(bound);
            self.sample(&bucket, &[("le", &le)], Value::Int(count));
        }
        self.sample(&bucket, &[("le", "+Inf")], Value::Int(sample.count));
        self.sample(&format!("{name}_sum"), &[], Value::Float(sample.sum));
        self.sample(&format!("{name}_count"), &[], Value::Int(sample.count));
    }

    /// One histogram family with a series per label set, in the order
    /// given: each series's buckets, sum and count carry its labels.
    pub fn labelled_histograms<'a>(
        &mut self,
        name: &'static str,
        help: &'static str,
        series: impl IntoIterator<Item = (Vec<(&'static str, &'a str)>, HistogramSample)>,
    ) {
        self.header(name, Kind::Histogram, help);
        let bucket = format!("{name}_bucket");
        let sum = format!("{name}_sum");
        let count = format!("{name}_count");
        for (labels, sample) in series {
            for &(bound, total) in &sample.buckets {
                let le = float(bound);
                let mut with_le = labels.clone();
                with_le.push(("le", le.as_str()));
                self.sample(&bucket, &with_le, Value::Int(total));
            }
            let mut with_le = labels.clone();
            with_le.push(("le", "+Inf"));
            self.sample(&bucket, &with_le, Value::Int(sample.count));
            self.sample(&sum, &labels, Value::Float(sample.sum));
            self.sample(&count, &labels, Value::Int(sample.count));
        }
    }

    /// The finished text: every line ends with a line feed.
    #[must_use]
    pub fn finish(self) -> String {
        self.out
    }

    fn header(&mut self, name: &'static str, kind: Kind, help: &'static str) {
        debug_assert!(valid_name(name), "bad metric name {name}");
        // Writing to a String can't fail.
        let _ = writeln!(self.out, "# HELP {name} {}", escape_help(help));
        let _ = writeln!(self.out, "# TYPE {name} {}", kind.as_str());
    }

    fn sample(&mut self, name: &str, labels: Labels<'_>, value: Value) {
        self.out.push_str(name);
        if !labels.is_empty() {
            self.out.push('{');
            for (index, (label, text)) in labels.iter().enumerate() {
                if index > 0 {
                    self.out.push(',');
                }
                debug_assert!(valid_name(label), "bad label name {label}");
                let _ = write!(self.out, "{label}=\"{}\"", escape_label(text));
            }
            self.out.push('}');
        }
        let value = match value {
            Value::Int(int) => int.to_string(),
            Value::Float(float_value) => float(float_value),
        };
        let _ = writeln!(self.out, " {value}");
    }
}

/// A float as the format spells it: `NaN`, `+Inf`, `-Inf`, or decimal.
fn float(value: f64) -> String {
    if value.is_nan() {
        "NaN".into()
    } else if value == f64::INFINITY {
        "+Inf".into()
    } else if value == f64::NEG_INFINITY {
        "-Inf".into()
    } else {
        value.to_string()
    }
}

/// `[a-zA-Z_:][a-zA-Z0-9_:]*`, and label names don't start with `__`.
fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_' || first == ':')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
        && !name.starts_with("__")
}

/// `\` → `\\`, `"` → `\"`, line feed → `\n`; other control characters
/// become `?`.
fn escape_label(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            c if c.is_control() => escaped.push('?'),
            c => escaped.push(c),
        }
    }
    escaped
}

/// HELP text escapes only `\` and line feed.
fn escape_help(help: &str) -> String {
    help.replace('\\', "\\\\").replace('\n', "\\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_family_is_written_once_with_sorted_samples() {
        // Arrange
        let mut exposition = Exposition::new();

        // Act
        exposition.family(
            "garmr_requests_total",
            Kind::Counter,
            "Finished requests.",
            [
                (vec![("team", "search")], Value::Int(2)),
                (vec![("team", "payments")], Value::Int(5)),
            ],
        );
        exposition.family(
            "garmr_snapshot_age_seconds",
            Kind::Gauge,
            "Seconds since the snapshot loaded.",
            [(vec![], Value::Float(1.5))],
        );

        // Assert
        assert_eq!(
            exposition.finish(),
            "# HELP garmr_requests_total Finished requests.\n\
             # TYPE garmr_requests_total counter\n\
             garmr_requests_total{team=\"payments\"} 5\n\
             garmr_requests_total{team=\"search\"} 2\n\
             # HELP garmr_snapshot_age_seconds Seconds since the snapshot loaded.\n\
             # TYPE garmr_snapshot_age_seconds gauge\n\
             garmr_snapshot_age_seconds 1.5\n"
        );
    }

    #[test]
    fn a_histogram_has_cumulative_buckets_ending_in_inf_then_sum_and_count() {
        // Arrange
        let mut exposition = Exposition::new();
        let sample = HistogramSample {
            buckets: vec![(0.005, 1), (0.01, 3)],
            sum: 0.025,
            count: 4,
        };

        // Act
        exposition.histogram(
            "garmr_admission_duration_seconds",
            "Admission time.",
            &sample,
        );

        // Assert
        assert_eq!(
            exposition.finish(),
            "# HELP garmr_admission_duration_seconds Admission time.\n\
             # TYPE garmr_admission_duration_seconds histogram\n\
             garmr_admission_duration_seconds_bucket{le=\"0.005\"} 1\n\
             garmr_admission_duration_seconds_bucket{le=\"0.01\"} 3\n\
             garmr_admission_duration_seconds_bucket{le=\"+Inf\"} 4\n\
             garmr_admission_duration_seconds_sum 0.025\n\
             garmr_admission_duration_seconds_count 4\n"
        );
    }

    #[test]
    fn label_values_are_escaped_and_cannot_break_a_line() {
        // Act + Assert
        assert_eq!(escape_label(r#"a\b"c"#), r#"a\\b\"c"#);
        assert_eq!(escape_label("line\nbreak"), "line\\nbreak");
        assert_eq!(escape_label("carriage\rreturn\u{7}"), "carriage?return?");
        assert_eq!(escape_label("ünïcode"), "ünïcode");
    }

    #[test]
    fn help_text_escapes_backslash_and_line_feed_only() {
        assert_eq!(escape_help("a \\ \"b\"\nc"), "a \\\\ \"b\"\\nc");
    }

    #[test]
    fn special_floats_use_the_format_s_spelling() {
        assert_eq!(float(f64::NAN), "NaN");
        assert_eq!(float(f64::INFINITY), "+Inf");
        assert_eq!(float(f64::NEG_INFINITY), "-Inf");
        assert_eq!(float(0.25), "0.25");
        assert_eq!(float(3.0), "3");
    }

    #[test]
    fn names_follow_the_format_s_rules() {
        assert!(valid_name("garmr_requests_total"));
        assert!(valid_name("le"));
        assert!(!valid_name("2xx"));
        assert!(!valid_name("bad-name"));
        assert!(!valid_name("__reserved"));
        assert!(!valid_name(""));
    }
}
