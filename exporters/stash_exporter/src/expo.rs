//! Prometheus text exposition format 0.0.4.
//!
//! Written by hand rather than with a metrics crate, so every series keeps exactly the
//! name, labels and label values the earlier Python exporter produced (`le="1"`, not
//! `le="1.0"`), and history carries on across the rewrite.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

pub type Labels = Vec<(String, String)>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Gauge,
    Counter,
    Histogram,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Gauge => "gauge",
            Kind::Counter => "counter",
            Kind::Histogram => "histogram",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    /// "", "_bucket", "_sum" or "_count".
    pub suffix: &'static str,
    pub labels: Labels,
    pub value: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Metric {
    pub name: String,
    pub kind: Kind,
    pub help: String,
    pub samples: Vec<Sample>,
}

#[cfg(test)]
impl Metric {
    /// The value of the plain sample whose labels include all of `want`.
    pub fn value(&self, want: &[(&str, &str)]) -> Option<f64> {
        self.samples
            .iter()
            .find(|s| {
                s.suffix.is_empty()
                    && want
                        .iter()
                        .all(|(k, v)| s.labels.iter().any(|(lk, lv)| lk == k && lv == v))
            })
            .map(|s| s.value)
    }
}

pub fn escape_label(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

pub fn escape_help(text: &str) -> String {
    text.replace('\\', "\\\\").replace('\n', "\\n")
}

/// Formats a value the way Python's exporter did: whole numbers without a decimal
/// point, otherwise the shortest form that reads back the same.
pub fn fmt_value(v: f64) -> String {
    if v.is_nan() {
        return "NaN".into();
    }
    if v.is_infinite() {
        return if v > 0.0 { "+Inf" } else { "-Inf" }.into();
    }
    if v.fract() == 0.0 && v.abs() < 1e15 {
        return format!("{}", v as i64);
    }
    let a = v.abs();
    if a >= 1e16 || a < 1e-4 {
        // Python's repr: 1e+20, 1.5e-05.
        let s = format!("{v:e}");
        if let Some((mantissa, exp)) = s.split_once('e') {
            let (sign, digits) = match exp.strip_prefix('-') {
                Some(d) => ('-', d),
                None => ('+', exp),
            };
            return format!("{mantissa}e{sign}{digits:0>2}");
        }
        return s;
    }
    format!("{v}")
}

/// The exposition text: metrics sorted by name, samples in the order given.
pub fn render<'a>(metrics: impl IntoIterator<Item = &'a Metric>) -> String {
    let mut sorted: Vec<&Metric> = metrics.into_iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    let mut out = String::new();
    for m in sorted {
        out.push_str(&format!("# HELP {} {}\n", m.name, escape_help(&m.help)));
        out.push_str(&format!("# TYPE {} {}\n", m.name, m.kind.as_str()));
        for s in &m.samples {
            out.push_str(&m.name);
            out.push_str(s.suffix);
            if !s.labels.is_empty() {
                let labels: Vec<String> = s
                    .labels
                    .iter()
                    .map(|(k, v)| format!("{k}=\"{}\"", escape_label(v)))
                    .collect();
                out.push('{');
                out.push_str(&labels.join(","));
                out.push('}');
            }
            out.push(' ');
            out.push_str(&fmt_value(s.value));
            out.push('\n');
        }
    }
    out
}

fn labels(pairs: &[(&str, &str)]) -> Labels {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

/// Samples gathered for one collection, per metric name, in insertion order.
#[derive(Default)]
pub struct MetricSet {
    metrics: Vec<Metric>,
    index: HashMap<String, usize>,
}

impl MetricSet {
    pub fn add(&mut self, name: &str, kind: Kind, help: &str, value: f64, pairs: &[(&str, &str)]) {
        let i = self.slot(name, kind, help);
        self.metrics[i].samples.push(Sample {
            suffix: "",
            labels: labels(pairs),
            value,
        });
    }

    pub fn gauge(&mut self, name: &str, help: &str, value: f64, pairs: &[(&str, &str)]) {
        self.add(name, Kind::Gauge, help, value, pairs);
    }

    /// Lists a metric even when it has no samples.
    pub fn declare(&mut self, name: &str, kind: Kind, help: &str) {
        self.slot(name, kind, help);
    }

    /// Adds whole metrics, replacing any of the same name.
    pub fn extend(&mut self, metrics: impl IntoIterator<Item = Metric>) {
        for m in metrics {
            match self.index.get(&m.name) {
                Some(&i) => self.metrics[i] = m,
                None => {
                    self.index.insert(m.name.clone(), self.metrics.len());
                    self.metrics.push(m);
                }
            }
        }
    }

    #[cfg(test)]
    pub fn get(&self, name: &str) -> Option<&Metric> {
        self.index.get(name).map(|&i| &self.metrics[i])
    }

    pub fn all(&self) -> &[Metric] {
        &self.metrics
    }

    fn slot(&mut self, name: &str, kind: Kind, help: &str) -> usize {
        if let Some(&i) = self.index.get(name) {
            return i;
        }
        self.index.insert(name.to_string(), self.metrics.len());
        self.metrics.push(Metric {
            name: name.to_string(),
            kind,
            help: help.to_string(),
            samples: Vec::new(),
        });
        self.metrics.len() - 1
    }
}

fn key(names: &[&str], pairs: &[(&str, &str)]) -> Labels {
    names
        .iter()
        .map(|n| {
            let v = pairs.iter().find(|(k, _)| k == n).map_or("", |(_, v)| *v);
            (n.to_string(), v.to_string())
        })
        .collect()
}

/// A counter that lives for the whole run, safe to share between tasks.
pub struct Counter {
    name: String,
    help: String,
    label_names: Vec<&'static str>,
    values: Mutex<BTreeMap<Labels, f64>>,
}

impl Counter {
    pub fn new(name: &str, help: &str, label_names: &[&'static str]) -> Self {
        Self {
            name: name.into(),
            help: help.into(),
            label_names: label_names.to_vec(),
            values: Mutex::default(),
        }
    }

    pub fn inc(&self, pairs: &[(&str, &str)], amount: f64) {
        let k = key(&self.label_names, pairs);
        *self.values.lock().unwrap().entry(k).or_insert(0.0) += amount;
    }

    #[cfg(test)]
    pub fn get(&self, pairs: &[(&str, &str)]) -> f64 {
        let k = key(&self.label_names, pairs);
        self.values.lock().unwrap().get(&k).copied().unwrap_or(0.0)
    }

    pub fn metric(&self) -> Metric {
        let samples = self
            .values
            .lock()
            .unwrap()
            .iter()
            .map(|(k, v)| Sample {
                suffix: "",
                labels: k.clone(),
                value: *v,
            })
            .collect();
        Metric {
            name: self.name.clone(),
            kind: Kind::Counter,
            help: self.help.clone(),
            samples,
        }
    }
}

struct Series {
    counts: Vec<u64>,
    sum: f64,
    count: u64,
}

/// A cumulative histogram that lives for the whole run.
pub struct Histogram {
    name: String,
    help: String,
    label_names: Vec<&'static str>,
    buckets: Vec<f64>,
    series: Mutex<BTreeMap<Labels, Series>>,
}

impl Histogram {
    pub fn new(name: &str, help: &str, buckets: &[f64], label_names: &[&'static str]) -> Self {
        let mut buckets = buckets.to_vec();
        buckets.sort_by(f64::total_cmp);
        Self {
            name: name.into(),
            help: help.into(),
            label_names: label_names.to_vec(),
            buckets,
            series: Mutex::default(),
        }
    }

    pub fn observe(&self, pairs: &[(&str, &str)], value: f64) {
        let k = key(&self.label_names, pairs);
        let mut series = self.series.lock().unwrap();
        let s = series.entry(k).or_insert_with(|| Series {
            counts: vec![0; self.buckets.len()],
            sum: 0.0,
            count: 0,
        });
        for (i, b) in self.buckets.iter().enumerate() {
            if value <= *b {
                s.counts[i] += 1;
            }
        }
        s.sum += value;
        s.count += 1;
    }

    #[cfg(test)]
    pub fn count(&self, pairs: &[(&str, &str)]) -> u64 {
        let k = key(&self.label_names, pairs);
        self.series.lock().unwrap().get(&k).map_or(0, |s| s.count)
    }

    pub fn metric(&self) -> Metric {
        let mut samples = Vec::new();
        for (k, s) in self.series.lock().unwrap().iter() {
            let with_le = |le: String| {
                let mut l = k.clone();
                l.push(("le".into(), le));
                l
            };
            for (b, c) in self.buckets.iter().zip(&s.counts) {
                samples.push(Sample {
                    suffix: "_bucket",
                    labels: with_le(fmt_value(*b)),
                    value: *c as f64,
                });
            }
            samples.push(Sample {
                suffix: "_bucket",
                labels: with_le("+Inf".into()),
                value: s.count as f64,
            });
            samples.push(Sample {
                suffix: "_sum",
                labels: k.clone(),
                value: s.sum,
            });
            samples.push(Sample {
                suffix: "_count",
                labels: k.clone(),
                value: s.count as f64,
            });
        }
        Metric {
            name: self.name.clone(),
            kind: Kind::Histogram,
            help: self.help.clone(),
            samples,
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Every line is a HELP or TYPE comment or a valid sample line.
    pub fn assert_valid_exposition(text: &str) {
        assert!(text.ends_with('\n'), "ends with a newline");
        for line in text.trim_end_matches('\n').split('\n') {
            assert!(!line.is_empty(), "blank line in output");
            if line.starts_with("# HELP ") || line.starts_with("# TYPE ") {
                continue;
            }
            let (series, value) = line.rsplit_once(' ').expect("name and value");
            assert!(
                value.parse::<f64>().is_ok() || ["NaN", "+Inf", "-Inf"].contains(&value),
                "value in {line:?}"
            );
            let name = series.split('{').next().unwrap();
            assert!(
                !name.is_empty()
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
                    && !name.starts_with(|c: char| c.is_ascii_digit()),
                "metric name in {line:?}"
            );
            if let Some(rest) = series.strip_prefix(name)
                && !rest.is_empty()
            {
                assert!(
                    rest.starts_with('{') && rest.ends_with('}'),
                    "labels in {line:?}"
                );
            }
        }
    }

    #[test]
    fn gauge_escaping_and_order() {
        let mut ms = MetricSet::default();
        ms.gauge("zeta", "last", 1.0, &[]);
        ms.gauge(
            "alpha",
            "help with \\ and\nnewline",
            2.5,
            &[("tag", "a \"quoted\"\\name\nx")],
        );
        let text = render(ms.all());
        assert_eq!(
            text,
            "# HELP alpha help with \\\\ and\\nnewline\n\
             # TYPE alpha gauge\n\
             alpha{tag=\"a \\\"quoted\\\"\\\\name\\nx\"} 2.5\n\
             # HELP zeta last\n\
             # TYPE zeta gauge\n\
             zeta 1\n"
        );
        assert_valid_exposition(&text);
    }

    #[test]
    fn values_format_like_before() {
        assert_eq!(fmt_value(3.0), "3");
        assert_eq!(fmt_value(0.1), "0.1");
        assert_eq!(fmt_value(0.005), "0.005");
        assert_eq!(fmt_value(3.5e12), "3500000000000");
        assert_eq!(fmt_value(1e20), "1e+20");
        assert_eq!(fmt_value(1.5e-5), "1.5e-05");
        assert_eq!(fmt_value(f64::INFINITY), "+Inf");
        assert_eq!(fmt_value(f64::NAN), "NaN");
    }

    #[test]
    fn declared_metric_without_samples() {
        let mut ms = MetricSet::default();
        ms.declare("empty_one", Kind::Gauge, "nothing yet");
        assert_eq!(
            render(ms.all()),
            "# HELP empty_one nothing yet\n# TYPE empty_one gauge\n"
        );
    }

    #[test]
    fn histogram_keeps_the_old_bucket_labels() {
        let h = Histogram::new("lat_seconds", "latency", &[0.1, 1.0], &["request"]);
        for v in [0.05, 0.5, 3.0] {
            h.observe(&[("request", "stats")], v);
        }
        let text = render([&h.metric()]);
        assert_eq!(
            text,
            "# HELP lat_seconds latency\n\
             # TYPE lat_seconds histogram\n\
             lat_seconds_bucket{request=\"stats\",le=\"0.1\"} 1\n\
             lat_seconds_bucket{request=\"stats\",le=\"1\"} 2\n\
             lat_seconds_bucket{request=\"stats\",le=\"+Inf\"} 3\n\
             lat_seconds_sum{request=\"stats\"} 3.55\n\
             lat_seconds_count{request=\"stats\"} 3\n"
        );
        assert_valid_exposition(&text);
    }

    #[test]
    fn counter_sorted_by_labels() {
        let c = Counter::new("errs_total", "errors", &["request"]);
        c.inc(&[("request", "b")], 1.0);
        c.inc(&[("request", "a")], 2.0);
        let text = render([&c.metric()]);
        let lines: Vec<&str> = text.lines().skip(2).collect();
        assert_eq!(
            lines,
            ["errs_total{request=\"a\"} 2", "errs_total{request=\"b\"} 1"]
        );
    }
}
