//! The metrics store: dch's own counters, sums, gauges and histograms.
//!
//! One store lives on the recorder thread and counts the records the sinks
//! take, each once, where it is made; a snapshot is the catalog's series in
//! catalog order, and every `metrics.snapshot` record and the session's
//! close carry one.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{Value, json};

use crate::record::{Kind, Record};

/// The histogram boundaries, in milliseconds: loopctl's defaults.
///
/// The thirteen figures
/// [`default_buckets`](loopctl::metrics::session::default_buckets)
/// answers, as a constant so a sample costs no allocation; the percentile
/// pin holds the two to each other. A sample lands in every bucket whose
/// boundary it does not exceed, so the counts are cumulative.
const BUCKETS: [u64; 13] = [
    5, 10, 25, 50, 100, 250, 500, 1_000, 2_500, 5_000, 10_000, 30_000, 60_000,
];

/// The label value for a source a record does not carry.
///
/// A figure without its label is a series a reader cannot tell apart, so
/// an absent or non-string source names `unknown` rather than splitting
/// or dropping the series.
const UNKNOWN: &str = "unknown";

/// The outcome label for a flag that reads true.
///
/// The label a boolean field's `true` takes on the wire, so a series split
/// by outcome reads `ok` against `error`, whatever the field was named.
const OK: &str = "ok";

/// The outcome label for a flag that reads false.
///
/// The label a boolean field's `false` takes on the wire; a record that
/// carries no flag at all is `unknown` instead, never this.
const ERROR: &str = "error";

/// What a series holds, and how it grows.
///
/// A counter only grows, a sum accumulates a record's own figure, a gauge
/// is the last figure set, and a histogram keeps samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MetricKind {
    /// A figure that only grows: so many of these happened.
    ///
    /// Each record of the kind adds one, and a snapshot reads the total
    /// since the process began.
    Counter,

    /// The running total of a figure the records carry.
    ///
    /// Each record adds its own figure — a token count, a byte count — in
    /// the record's integer unit, and the snapshot renders the unit the
    /// metric names.
    Sum,

    /// The last figure set, whatever came before.
    ///
    /// A record replaces the value rather than adding to it, so a snapshot
    /// reads the most recent figure as it stood.
    Gauge,

    /// Samples over fixed boundaries, counted cumulatively.
    ///
    /// Each record offers one sample in milliseconds; a snapshot carries
    /// the count, the sum and how many samples lie at or under each
    /// boundary of the histogram's buckets.
    Histogram,
}

/// One row of the catalog: a metric's name, kind and closed label set.
///
/// [`METRICS`] lists one per series name; the catalog pin holds the
/// table, and [`MetricsStore::snapshot`] emits series in its order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetricDescriptor {
    /// The wire name, `dch.`-prefixed.
    ///
    /// The name a snapshot's series answers to, spelled once here so the
    /// counting sites and the catalog pin share it.
    pub name: &'static str,

    /// What the series holds.
    ///
    /// The kind a reader parses the value by: a whole number, a decimal or
    /// a histogram object.
    pub kind: MetricKind,

    /// The labels every series of the metric carries, in this order.
    ///
    /// A closed set: a record's figures file under exactly these names,
    /// and the catalog pin holds the set.
    pub labels: &'static [&'static str],
}

/// A catalog row for a counter.
///
/// The kind is fixed and the label set is the caller's, so a row reads as
/// the name and the labels it carries.
const fn counter(name: &'static str, labels: &'static [&'static str]) -> MetricDescriptor {
    MetricDescriptor {
        name,
        kind: MetricKind::Counter,
        labels,
    }
}

/// A catalog row for a sum.
///
/// A sum is one series per process — no label splits it — so only the name
/// is the caller's.
const fn sum(name: &'static str) -> MetricDescriptor {
    MetricDescriptor {
        name,
        kind: MetricKind::Sum,
        labels: &[],
    }
}

/// A catalog row for a gauge.
///
/// A gauge is one series per process — nothing splits it — so only the
/// name is the caller's, and the row reads as that name with the gauge
/// kind and an empty label set.
const fn gauge(name: &'static str) -> MetricDescriptor {
    MetricDescriptor {
        name,
        kind: MetricKind::Gauge,
        labels: &[],
    }
}

/// A catalog row for a histogram.
///
/// The boundaries are [`BUCKETS`] for every histogram; the label set is
/// the caller's.
const fn histogram(name: &'static str, labels: &'static [&'static str]) -> MetricDescriptor {
    MetricDescriptor {
        name,
        kind: MetricKind::Histogram,
        labels,
    }
}

/// The catalog: every series dch counts, in the order a snapshot lists
/// them.
///
/// Twenty-seven rows, each read from one record kind's wire fields — the
/// table [`MetricsStore::count`] implements, from `dch.session.opens`
/// through the recorder's own figures. loopctl's catalog is closed to
/// these names; they are dch's own.
pub const METRICS: &[MetricDescriptor] = &[
    counter("dch.session.opens", &["mode"]),
    counter("dch.runs", &["outcome"]),
    counter("dch.turns", &["outcome", "stop_reason"]),
    histogram("dch.turn.duration_ms", &[]),
    counter("dch.tokens", &["direction"]),
    sum("dch.cost.usd"),
    counter("dch.model.requests", &["model", "outcome"]),
    histogram("dch.model.time_to_first_delta_ms", &["model"]),
    counter("dch.model.retries", &[]),
    counter("dch.model.fallbacks", &["kind"]),
    counter("dch.model.aux_requests", &["purpose", "outcome"]),
    counter("dch.tool.calls", &["tool", "outcome"]),
    histogram("dch.tool.duration_ms", &["tool"]),
    counter("dch.permission.decisions", &["verdict", "source"]),
    histogram("dch.permission.ask_latency_ms", &[]),
    counter("dch.compactions", &["reason", "outcome"]),
    counter("dch.queue.enqueues", &["kind"]),
    counter("dch.tui.draws", &[]),
    histogram("dch.tui.draw_ms", &[]),
    gauge("dch.tui.cycle_p95_ms"),
    gauge("dch.tui.input_p95_ms"),
    gauge("dch.tui.rows"),
    histogram("dch.tui.bake_ms", &["cause"]),
    counter("dch.telemetry.records", &["kind"]),
    counter("dch.telemetry.bytes", &["sink"]),
    counter("dch.telemetry.dropped", &["reason"]),
    counter("dch.telemetry.sink_errors", &["sink"]),
];

/// A series' labels, sorted by name on the wire.
///
/// A map rather than the record's own order: a reader finds a label by
/// name, and two series with the same labels compare equal whatever order
/// the record spelled them in.
type Labels = BTreeMap<String, String>;

/// What one series is keyed by: the metric and its labels.
///
/// Ordered by the metric's name, then the labels, so a snapshot groups a
/// metric's series with their labels in a fixed order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SeriesKey {
    /// The metric's wire name.
    ///
    /// One of [`METRICS`], borrowed from the catalog rather than copied, so
    /// a key orders by the catalog's own names and a snapshot groups a
    /// metric's series without a second sort.
    metric: &'static str,

    /// The series' labels.
    ///
    /// The sorted map, so keys with equal labels compare equal and order
    /// by label name.
    labels: Labels,
}

/// The samples one histogram series keeps.
///
/// Cumulative for the process: the count, the sum and the buckets only
/// grow, and a snapshot reads them as they stand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Histogram {
    /// The samples recorded.
    ///
    /// Every sample counts, the ones above the last boundary included; a
    /// reader takes the mean against the sum, and the count alone says how
    /// busy the series was.
    count: u64,

    /// The samples' sum, in milliseconds.
    ///
    /// Kept in the unit the samples arrived in, so a reader takes a mean
    /// against the count.
    sum: u64,

    /// How many samples lie at or under each boundary of [`BUCKETS`].
    ///
    /// Cumulative and aligned with the boundaries by index: a sample is
    /// counted in every bucket whose boundary it does not exceed.
    buckets: [u64; BUCKETS.len()],
}

impl Histogram {
    /// An empty histogram.
    ///
    /// No sample, no sum and no bucket count: the store starts a series
    /// here on the first sample, and nothing reads an empty one.
    const fn new() -> Self {
        Self {
            count: 0,
            sum: 0,
            buckets: [0; BUCKETS.len()],
        }
    }

    /// Record one sample, in milliseconds.
    ///
    /// A sample above the last boundary is counted and summed but lands
    /// in no bucket: the boundaries say where a sample lies, up to the
    /// last one.
    fn record(&mut self, ms: u64) {
        self.count = self.count.saturating_add(1);
        self.sum = self.sum.saturating_add(ms);
        for (slot, boundary) in self.buckets.iter_mut().zip(BUCKETS) {
            if ms <= boundary {
                *slot = slot.saturating_add(1);
            }
        }
    }

    /// The histogram as the wire carries it.
    ///
    /// A JSON object of the count, the sum and the boundaries paired with
    /// their counts in boundary order — the shape a `metrics.snapshot`
    /// reader parses.
    fn value(&self) -> Value {
        let buckets: Vec<(u64, u64)> = BUCKETS
            .iter()
            .zip(self.buckets)
            .map(|(boundary, count)| (*boundary, count))
            .collect();
        json!({ "count": self.count, "sum": self.sum, "buckets": buckets })
    }
}

/// One series in a snapshot.
///
/// The catalog row it answers to, its labels, and its value: a whole
/// number for a counter or a gauge, a decimal for the dollar sum, an
/// object for a histogram.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Series {
    /// The metric's wire name.
    ///
    /// The catalog row's own name, so a reader looks the kind and the
    /// labels up from the catalog.
    pub name: &'static str,

    /// What the series holds.
    ///
    /// Repeated on the wire, so a reader tells a whole number from a
    /// histogram object without carrying the catalog.
    pub kind: MetricKind,

    /// The series' labels, by name.
    ///
    /// The split of the metric this series is one arm of — a mode, a tool,
    /// an outcome — sorted by name.
    pub labels: Labels,

    /// The series' value, in the shape its kind takes on the wire.
    ///
    /// A whole number for a counter or a gauge, a decimal for the dollar
    /// sum, an object for a histogram.
    pub value: Value,
}

/// Every series the store holds, in catalog order.
///
/// What a `metrics.snapshot` record and a session's close carry under
/// `metrics`; a series nobody touched is absent. Written, never read back
/// as this type: a reader works on the record's JSON.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct MetricsSnapshot {
    /// The series, each answering to one catalog row, in that order.
    ///
    /// Only the series a record touched: a metric nobody counted is absent
    /// rather than zero.
    pub series: Vec<Series>,
}

/// The counters, sums, gauges and histograms of one process.
///
/// Kept on the recorder thread, so no producer and no frame of the UI
/// pays for a figure; the counters are cumulative for the process, and a
/// snapshot is a reading, never a reset.
#[derive(Debug, Default)]
pub struct MetricsStore {
    /// The counters, the sums and the gauges, by series.
    ///
    /// A sum is kept in its record's own integer unit — micro-dollars for
    /// the cost — and rendered in dollars at the snapshot.
    scalars: BTreeMap<SeriesKey, u64>,

    /// The histograms, by series.
    ///
    /// A series appears on its first sample; the scalars hold no entry for
    /// a histogram metric.
    histograms: BTreeMap<SeriesKey, Histogram>,

    /// The bytes each sink has written, by sink name.
    ///
    /// Set by the recorder at each snapshot to the sink's own lifetime
    /// figure, never grown record by record: the store never sees a
    /// record's serialized length, so the sink is the one that knows.
    bytes: BTreeMap<String, u64>,
}

impl MetricsStore {
    /// Count one record into the series its kind feeds.
    ///
    /// The table the catalog describes: each kind feeds the rows named
    /// for it, its labels read from its wire fields, and every record
    /// counts once into `dch.telemetry.records` by kind. A record of a
    /// kind no row reads still counts there.
    pub fn count(&mut self, record: &Record) {
        match record.kind {
            Kind::SessionOpen => self.count_session(record),
            Kind::RunEnd | Kind::TurnEnd => self.count_run(record),
            Kind::ModelStream
            | Kind::ModelFailure
            | Kind::ModelAttemptReset
            | Kind::Fallback
            | Kind::TransportFallback
            | Kind::ModelSwitch
            | Kind::ModelAux => self.count_model(record),
            Kind::ToolResult => self.count_tool(record),
            Kind::PermissionDecision | Kind::PermissionAnswer => self.count_permission(record),
            Kind::CompactionDone | Kind::CompactionFailed => self.count_compaction(record),
            Kind::QueueEnqueue => self.count_queue(record),
            Kind::TuiFrame => self.count_frame(record),
            Kind::TuiBake => self.count_bake(record),
            Kind::TelemetryDropped | Kind::TelemetrySink => self.count_telemetry(record),
            _ => {}
        }
        let kind = record.kind.name().to_string();
        self.add("dch.telemetry.records", &[("kind", kind)], 1);
    }

    /// Set the bytes a sink has written, for the next snapshot.
    ///
    /// The sink's own lifetime figure, as the recorder reads it before
    /// each snapshot: a counter set rather than grown, since the recorder
    /// never sees a record's serialized length.
    pub fn set_bytes(&mut self, sink: &str, bytes: u64) {
        self.bytes.insert(sink.to_string(), bytes);
    }

    /// The store's series, in catalog order.
    ///
    /// A series nobody touched is absent — no zero-filled catalog. The
    /// dollar sum is rendered as a decimal number of dollars; a histogram
    /// as its count, sum and cumulative buckets.
    #[must_use]
    pub fn snapshot(&self) -> MetricsSnapshot {
        let mut scalars: BTreeMap<&'static str, Vec<(Labels, u64)>> = BTreeMap::new();
        for (key, value) in &self.scalars {
            push_series(&mut scalars, key, *value);
        }
        for (sink, bytes) in &self.bytes {
            let entry = scalars.entry("dch.telemetry.bytes").or_default();
            entry.push((labels(&[("sink", sink.clone())]), *bytes));
        }
        let mut histograms: BTreeMap<&'static str, Vec<(Labels, Histogram)>> = BTreeMap::new();
        for (key, histogram) in &self.histograms {
            let entry = histograms.entry(key.metric).or_default();
            entry.push((key.labels.clone(), *histogram));
        }
        let mut series = Vec::new();
        for descriptor in METRICS {
            match descriptor.kind {
                MetricKind::Counter | MetricKind::Gauge => {
                    for (labels, value) in scalars.remove(descriptor.name).unwrap_or_default() {
                        series.push(Series {
                            name: descriptor.name,
                            kind: descriptor.kind,
                            labels,
                            value: json!(value),
                        });
                    }
                }
                MetricKind::Sum => {
                    for (labels, micros) in scalars.remove(descriptor.name).unwrap_or_default() {
                        series.push(Series {
                            name: descriptor.name,
                            kind: descriptor.kind,
                            labels,
                            value: dollars(micros),
                        });
                    }
                }
                MetricKind::Histogram => {
                    for (labels, histogram) in
                        histograms.remove(descriptor.name).unwrap_or_default()
                    {
                        series.push(Series {
                            name: descriptor.name,
                            kind: descriptor.kind,
                            labels,
                            value: histogram.value(),
                        });
                    }
                }
            }
        }
        MetricsSnapshot { series }
    }

    /// Forget every series.
    ///
    /// The tests' seam, and only theirs: a process never resets its
    /// counters, since a snapshot is a reading and a reader takes rates
    /// between two of them. The scalars, the histograms and the byte
    /// figures all go.
    pub fn reset(&mut self) {
        self.scalars.clear();
        self.histograms.clear();
        self.bytes.clear();
    }

    /// `session.open`: one session opened, by mode.
    ///
    /// The mode is the record's own spelling — headless or tui — so one
    /// metric tells the two apart.
    fn count_session(&mut self, record: &Record) {
        let mode = text(&record.data, "mode");
        self.add("dch.session.opens", &[("mode", mode)], 1);
    }

    /// `run.end`: one run, by outcome; `turn.end`: the turn's figures.
    ///
    /// Both kinds arrive here, and the record's kind tells them apart: a
    /// run's end counts once and returns; a turn's end goes on to
    /// [`Self::count_turn`].
    fn count_run(&mut self, record: &Record) {
        if record.kind == Kind::RunEnd {
            let outcome = outcome(&record.data, "success");
            self.add("dch.runs", &[("outcome", outcome)], 1);
            return;
        }
        self.count_turn(record);
    }

    /// `turn.end`: the turn, its duration, its tokens by direction and its
    /// cost.
    ///
    /// The turn counts once under its outcome and stop reason, the duration
    /// is sampled when the record carries one, every token direction
    /// present adds its figure to a series of its own, and the cost joins
    /// the dollar sum in micro-dollars.
    fn count_turn(&mut self, record: &Record) {
        let data = &record.data;
        let series = [
            ("outcome", outcome(data, "success")),
            ("stop_reason", text(data, "stop_reason")),
        ];
        self.add("dch.turns", &series, 1);
        if let Some(ms) = whole(data, "duration_ms") {
            self.sample("dch.turn.duration_ms", &[], ms);
        }
        if let Some(tokens) = data.get("tokens").and_then(Value::as_object) {
            for direction in [
                "input",
                "output",
                "cached_input",
                "cache_write",
                "reasoning",
            ] {
                if let Some(count) = tokens.get(direction).and_then(Value::as_u64) {
                    self.add("dch.tokens", &[("direction", direction.to_string())], count);
                }
            }
        }
        if let Some(micros) = whole(data, "cost_usd_micro") {
            self.add("dch.cost.usd", &[], micros);
        }
    }

    /// The model records: requests by model and outcome, the first-delta
    /// time, retries, fallbacks and the out-of-loop requests.
    ///
    /// A stream is a request that succeeded and a failure one that did not,
    /// each under the model's name; the time to the first delta is sampled
    /// when the record carries any of its three spellings. An attempt
    /// reset is a retry, the three fallback kinds count under their own
    /// names, and an auxiliary request counts by its purpose and outcome.
    fn count_model(&mut self, record: &Record) {
        let data = &record.data;
        match record.kind {
            Kind::ModelStream => {
                let model = text(data, "model");
                self.add(
                    "dch.model.requests",
                    &[("model", model.clone()), ("outcome", OK.to_string())],
                    1,
                );
                let first_delta = whole(data, "time_to_first_delta_ms")
                    .or_else(|| whole(data, "ttft_ms"))
                    .or_else(|| whole(data, "ttfd_ms"));
                if let Some(ms) = first_delta {
                    self.sample("dch.model.time_to_first_delta_ms", &[("model", model)], ms);
                }
            }
            Kind::ModelFailure => {
                self.add(
                    "dch.model.requests",
                    &[
                        ("model", text(data, "model")),
                        ("outcome", ERROR.to_string()),
                    ],
                    1,
                );
            }
            Kind::ModelAttemptReset => self.add("dch.model.retries", &[], 1),
            Kind::Fallback | Kind::TransportFallback | Kind::ModelSwitch => {
                self.add(
                    "dch.model.fallbacks",
                    &[("kind", record.kind.name().to_string())],
                    1,
                );
            }
            Kind::ModelAux => {
                let series = [
                    ("purpose", text(data, "purpose")),
                    ("outcome", text(data, "outcome")),
                ];
                self.add("dch.model.aux_requests", &series, 1);
            }
            _ => {}
        }
    }

    /// `tool.result`: one call by tool and outcome, and its duration.
    ///
    /// The outcome is the record's `is_error` flag spelled `ok` or
    /// `error`, `unknown` without one; the duration is sampled only when
    /// the record carries it.
    fn count_tool(&mut self, record: &Record) {
        let tool = text(&record.data, "tool");
        let is_error = record.data.get("is_error").and_then(Value::as_bool);
        let outcome = match is_error {
            Some(true) => ERROR,
            Some(false) => OK,
            None => UNKNOWN,
        };
        self.add(
            "dch.tool.calls",
            &[("tool", tool.clone()), ("outcome", outcome.to_string())],
            1,
        );
        if let Some(ms) = whole(&record.data, "duration_ms") {
            self.sample("dch.tool.duration_ms", &[("tool", tool)], ms);
        }
    }

    /// `permission.decision` by verdict and source; `permission.answer`'s
    /// latency.
    ///
    /// A decision counts once under the verdict given and the rule source
    /// that gave it; an answer's latency is sampled when the record
    /// carries it, so a question nobody answered leaves no sample.
    fn count_permission(&mut self, record: &Record) {
        let data = &record.data;
        if record.kind == Kind::PermissionDecision {
            let series = [
                ("verdict", text(data, "verdict")),
                ("source", text(data, "rule_source")),
            ];
            self.add("dch.permission.decisions", &series, 1);
        } else if let Some(ms) = whole(data, "latency_ms") {
            self.sample("dch.permission.ask_latency_ms", &[], ms);
        }
    }

    /// `compaction.done` and `compaction.failed`: one compaction by
    /// reason and outcome.
    ///
    /// Both kinds reach here, and the kind is the outcome: a completion
    /// counts as `ok` and a failure as `failed`, each under the reason the
    /// record names.
    fn count_compaction(&mut self, record: &Record) {
        let ended = if record.kind == Kind::CompactionDone {
            OK
        } else {
            "failed"
        };
        let series = [
            ("reason", text(&record.data, "reason")),
            ("outcome", ended.to_string()),
        ];
        self.add("dch.compactions", &series, 1);
    }

    /// `queue.enqueue`: one enqueue, by the kind of input its `input`
    /// field names.
    ///
    /// The label is read from the record's `input` field, as the
    /// `queue.enqueue` row of the record table names it, and spelled as the
    /// record spells it, so the series splits by the queue's own kinds of
    /// entry.
    fn count_queue(&mut self, record: &Record) {
        self.add(
            "dch.queue.enqueues",
            &[("kind", text(&record.data, "input"))],
            1,
        );
    }

    /// `tui.frame`: the second's draws, its worst draw as one sample, and
    /// the gauges the second's percentiles and row count set.
    ///
    /// The draws join the counter; the worst draw is the histogram's one
    /// sample for the second, since a second's percentile is a summary and
    /// not a sample; and the cycle p95, the input p95 when the second took
    /// input, and the row count are set, not added, so each gauge reads
    /// the latest second.
    fn count_frame(&mut self, record: &Record) {
        let data = &record.data;
        self.add("dch.tui.draws", &[], whole(data, "draws").unwrap_or(0));
        if let Some(ms) = whole(data, "worst_draw_ms") {
            self.sample("dch.tui.draw_ms", &[], ms);
        }
        if let Some(cycle) = whole(data, "cycle_p95_ms") {
            self.set("dch.tui.cycle_p95_ms", &[], cycle);
        }
        if let Some(input) = whole(data, "input_p95_ms") {
            self.set("dch.tui.input_p95_ms", &[], input);
        }
        if let Some(rows) = whole(data, "rows") {
            self.set("dch.tui.rows", &[], rows);
        }
    }

    /// `tui.bake`: one bake's duration, by cause.
    ///
    /// The cause is the record's own spelling of why the caches were
    /// invalidated; a record without a duration is not sampled.
    fn count_bake(&mut self, record: &Record) {
        if let Some(ms) = whole(&record.data, "duration_ms") {
            let cause = text(&record.data, "cause");
            self.sample("dch.tui.bake_ms", &[("cause", cause)], ms);
        }
    }

    /// The recorder's own notices: what was dropped, by reason, and the
    /// sinks that failed or were taken out, by sink — a capped session is
    /// not a failure and is not counted here, nor is a sink skipped at
    /// configure.
    ///
    /// A drop report's two named figures count under their own names, and
    /// each entry of its `drops` list under the reason the sink gave, so a
    /// sink's outbox and its exhausted retries are series of their own. A
    /// `telemetry.sink` notice counts into nothing here: the failure it
    /// reports was counted by [`Self::count_sink_failure`] when the
    /// recorder counted it, once per failure however many notices the
    /// wording deduplicated into one.
    fn count_telemetry(&mut self, record: &Record) {
        let data = &record.data;
        if record.kind == Kind::TelemetryDropped {
            for reason in ["queue_full", "session_cap"] {
                if let Some(count) = whole(data, reason).filter(|count| *count > 0) {
                    self.add(
                        "dch.telemetry.dropped",
                        &[("reason", reason.to_string())],
                        count,
                    );
                }
            }
            if let Some(drops) = data.get("drops").and_then(Value::as_array) {
                for drop in drops {
                    let reason = text(drop, "reason");
                    if let Some(count) = whole(drop, "count").filter(|count| *count > 0) {
                        self.add("dch.telemetry.dropped", &[("reason", reason)], count);
                    }
                }
            }
        }
    }

    /// Count one failure of the sink named `sink`.
    ///
    /// Called where the recorder counts a failure on the handle, so the
    /// series and the shutdown report agree; cap refusals and retries the
    /// recorder does not count as failures are not counted here either.
    pub(crate) fn count_sink_failure(&mut self, sink: &str) {
        self.add(
            "dch.telemetry.sink_errors",
            &[("sink", sink.to_string())],
            1,
        );
    }

    /// Grow a counter, a sum or a gauge by `by`.
    ///
    /// The series is found or created under its labels, and the addition
    /// saturates rather than wrapping.
    fn add(&mut self, metric: &'static str, pairs: &[(&'static str, String)], by: u64) {
        let slot = self
            .scalars
            .entry(SeriesKey {
                metric,
                labels: labels(pairs),
            })
            .or_insert(0);
        *slot = slot.saturating_add(by);
    }

    /// Set a gauge to `to`.
    ///
    /// A replacement, not an addition: the gauge reads the last figure a
    /// record set, whatever stood before.
    fn set(&mut self, metric: &'static str, pairs: &[(&'static str, String)], to: u64) {
        self.scalars.insert(
            SeriesKey {
                metric,
                labels: labels(pairs),
            },
            to,
        );
    }

    /// Record one sample of `ms` milliseconds.
    ///
    /// The series' histogram is created on the first sample, under the
    /// metric's name and the labels as given; every boundary the sample
    /// does not exceed counts it, and its value joins the sum whatever its
    /// size.
    fn sample(&mut self, metric: &'static str, pairs: &[(&'static str, String)], ms: u64) {
        let key = SeriesKey {
            metric,
            labels: labels(pairs),
        };
        self.histograms
            .entry(key)
            .or_insert_with(Histogram::new)
            .record(ms);
    }
}

/// Sort label pairs into the map a series carries.
///
/// The pairs come in catalog order; the map keeps them by name, so a
/// series key does not depend on the order the counting site spelled.
fn labels(pairs: &[(&'static str, String)]) -> Labels {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_string(), value.clone()))
        .collect()
}

/// File one scalar under its metric, in label order.
///
/// The map is keyed by metric name, and a series lands in the order the
/// store's sorted keys yield them, so a snapshot lists a metric's series
/// in a fixed order without sorting again.
fn push_series(
    scalars: &mut BTreeMap<&'static str, Vec<(Labels, u64)>>,
    key: &SeriesKey,
    value: u64,
) {
    let entry = scalars.entry(key.metric).or_default();
    entry.push((key.labels.clone(), value));
}

/// The string a record's field carries, or `unknown`.
///
/// A field that is absent or not a string still files under a label, so a
/// figure is never dropped for want of its label.
fn text(data: &Value, field: &str) -> String {
    data.get(field)
        .and_then(Value::as_str)
        .map_or_else(|| UNKNOWN.to_string(), ToOwned::to_owned)
}

/// The whole number a record's field carries, when it carries one.
///
/// `None` for an absent field or one that is not a non-negative integer,
/// so the caller skips the figure rather than guessing it.
fn whole(data: &Value, field: &str) -> Option<u64> {
    data.get(field).and_then(Value::as_u64)
}

/// The outcome a boolean field spells: `ok`, `error`, or `unknown` when
/// the record carries no flag.
///
/// The one reading of a success flag across the catalog, so a run, a turn
/// and a tool call spell their outcomes alike and a reader groups them
/// under one vocabulary; an absent flag is a series of its own rather than
/// a guess.
fn outcome(data: &Value, field: &str) -> String {
    match data.get(field).and_then(Value::as_bool) {
        Some(true) => OK,
        Some(false) => ERROR,
        None => UNKNOWN,
    }
    .to_string()
}

/// Micro-dollars as a decimal number of dollars.
///
/// Spelled from the two integer halves and read back as a JSON number, so
/// the figure is exact to the micro-dollar as far as the number's double
/// precision carries six decimals — which it does for every sum a session
/// reaches.
fn dollars(micros: u64) -> Value {
    let spelled = format!("{}.{:06}", micros / 1_000_000, micros % 1_000_000);
    serde_json::from_str(&spelled).unwrap_or_else(|_| json!(micros))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::test_support::record;

    fn counted(kind: Kind, data: Value) -> MetricsStore {
        let mut store = MetricsStore::default();
        let record = Record {
            data,
            ..record(1, kind)
        };
        store.count(&record);
        store
    }

    fn scalar(snapshot: &MetricsSnapshot, name: &str, labels: &[(&str, &str)]) -> u64 {
        let wanted: Labels = labels
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        snapshot
            .series
            .iter()
            .find(|series| series.name == name && series.labels == wanted)
            .and_then(|series| series.value.as_u64())
            .unwrap_or_else(|| panic!("no series {name} {labels:?}: {:?}", snapshot.series))
    }

    fn histogram_of<'a>(
        snapshot: &'a MetricsSnapshot,
        name: &str,
        labels: &[(&str, &str)],
    ) -> &'a Value {
        let wanted: Labels = labels
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect();
        snapshot
            .series
            .iter()
            .find(|series| series.name == name && series.labels == wanted)
            .map_or_else(
                || panic!("no series {name} {labels:?}"),
                |series| &series.value,
            )
    }

    #[test]
    fn metrics_catalog_names_are_unique_and_pinned() {
        let table: Vec<(&str, MetricKind, &[&str])> = vec![
            ("dch.session.opens", MetricKind::Counter, &["mode"]),
            ("dch.runs", MetricKind::Counter, &["outcome"]),
            (
                "dch.turns",
                MetricKind::Counter,
                &["outcome", "stop_reason"],
            ),
            ("dch.turn.duration_ms", MetricKind::Histogram, &[]),
            ("dch.tokens", MetricKind::Counter, &["direction"]),
            ("dch.cost.usd", MetricKind::Sum, &[]),
            (
                "dch.model.requests",
                MetricKind::Counter,
                &["model", "outcome"],
            ),
            (
                "dch.model.time_to_first_delta_ms",
                MetricKind::Histogram,
                &["model"],
            ),
            ("dch.model.retries", MetricKind::Counter, &[]),
            ("dch.model.fallbacks", MetricKind::Counter, &["kind"]),
            (
                "dch.model.aux_requests",
                MetricKind::Counter,
                &["purpose", "outcome"],
            ),
            ("dch.tool.calls", MetricKind::Counter, &["tool", "outcome"]),
            ("dch.tool.duration_ms", MetricKind::Histogram, &["tool"]),
            (
                "dch.permission.decisions",
                MetricKind::Counter,
                &["verdict", "source"],
            ),
            ("dch.permission.ask_latency_ms", MetricKind::Histogram, &[]),
            (
                "dch.compactions",
                MetricKind::Counter,
                &["reason", "outcome"],
            ),
            ("dch.queue.enqueues", MetricKind::Counter, &["kind"]),
            ("dch.tui.draws", MetricKind::Counter, &[]),
            ("dch.tui.draw_ms", MetricKind::Histogram, &[]),
            ("dch.tui.cycle_p95_ms", MetricKind::Gauge, &[]),
            ("dch.tui.input_p95_ms", MetricKind::Gauge, &[]),
            ("dch.tui.rows", MetricKind::Gauge, &[]),
            ("dch.tui.bake_ms", MetricKind::Histogram, &["cause"]),
            ("dch.telemetry.records", MetricKind::Counter, &["kind"]),
            ("dch.telemetry.bytes", MetricKind::Counter, &["sink"]),
            ("dch.telemetry.dropped", MetricKind::Counter, &["reason"]),
            ("dch.telemetry.sink_errors", MetricKind::Counter, &["sink"]),
        ];
        assert_eq!(METRICS.len(), 27, "the catalog");
        let names: Vec<&str> = METRICS.iter().map(|row| row.name).collect();
        let unique: BTreeSet<&str> = names.iter().copied().collect();
        assert_eq!(unique.len(), names.len(), "every name is unique");
        for row in METRICS {
            assert!(row.name.starts_with("dch."), "{} is a dch metric", row.name);
        }
        let as_built: Vec<(&str, MetricKind, &[&str])> = METRICS
            .iter()
            .map(|row| (row.name, row.kind, row.labels))
            .collect();
        assert_eq!(as_built, table, "the catalog, in order");
    }

    #[test]
    fn a_turn_end_counts_turns_tokens_and_cost() {
        // The label carries the engine's own spelling, as every enum the
        // observer spells does: loopctl's `StopReason` serializes as its
        // variant names, and a hand-written mirror would drift. A dashboard
        // matches `EndTurn`, `ToolCall`, `MaxTokens`, `StopSequence`.
        let store = counted(
            Kind::TurnEnd,
            json!({
                "turn": 1,
                "success": true,
                "duration_ms": 860,
                "stop_reason": "EndTurn",
                "tokens": {
                    "input": 9_773,
                    "output": 64,
                    "cached_input": 100,
                    "cache_write": 0,
                    "reasoning": 40
                },
                "cost_usd_micro": 1_234_567,
            }),
        );
        let snapshot = store.snapshot();
        assert_eq!(
            scalar(
                &snapshot,
                "dch.turns",
                &[("outcome", "ok"), ("stop_reason", "EndTurn")]
            ),
            1
        );
        assert_eq!(
            scalar(&snapshot, "dch.tokens", &[("direction", "input")]),
            9_773
        );
        assert_eq!(
            scalar(&snapshot, "dch.tokens", &[("direction", "output")]),
            64
        );
        assert_eq!(
            scalar(&snapshot, "dch.tokens", &[("direction", "cached_input")]),
            100
        );
        assert_eq!(
            scalar(&snapshot, "dch.tokens", &[("direction", "cache_write")]),
            0
        );
        assert_eq!(
            scalar(&snapshot, "dch.tokens", &[("direction", "reasoning")]),
            40
        );
        let turns = histogram_of(&snapshot, "dch.turn.duration_ms", &[]);
        assert_eq!(turns["count"], json!(1), "one duration sample");
        assert_eq!(turns["sum"], json!(860));
        let cost = snapshot
            .series
            .iter()
            .find(|series| series.name == "dch.cost.usd")
            .expect("the cost series");
        assert_eq!(
            cost.value.to_string(),
            "1.234567",
            "the sum in dollars, not micro-dollars"
        );
    }

    #[test]
    fn a_second_of_frames_updates_the_gauges_and_the_worst_draw() {
        let mut store = MetricsStore::default();
        let mut first = Record {
            data: json!({
                "draws": 60,
                "worst_draw_ms": 41,
                "cycle_p95_ms": 18,
                "input_p95_ms": 12,
                "rows": 300
            }),
            ..record(1, Kind::TuiFrame)
        };
        first.seq = 1;
        let mut second = Record {
            data: json!({ "draws": 30, "worst_draw_ms": 9, "cycle_p95_ms": 9, "rows": 300 }),
            ..record(2, Kind::TuiFrame)
        };
        second.seq = 2;
        store.count(&first);
        let first_snapshot = store.snapshot();
        assert_eq!(
            scalar(&first_snapshot, "dch.tui.input_p95_ms", &[]),
            12,
            "a second with input sets the gauge"
        );
        store.count(&second);
        let snapshot = store.snapshot();
        assert_eq!(scalar(&snapshot, "dch.tui.draws", &[]), 90, "the draws add");
        assert_eq!(
            scalar(&snapshot, "dch.tui.cycle_p95_ms", &[]),
            9,
            "the gauge is the latest second's figure"
        );
        assert_eq!(
            scalar(&snapshot, "dch.tui.input_p95_ms", &[]),
            12,
            "a second without input leaves the gauge at the last figure set"
        );
        let draws = histogram_of(&snapshot, "dch.tui.draw_ms", &[]);
        assert_eq!(draws["count"], json!(2), "one sample per second");
        assert_eq!(draws["sum"], json!(50));
    }

    #[test]
    fn a_model_stream_counts_the_request_and_its_first_delta() {
        // A `model.stream` record as the observer writes it: the request is
        // counted under its model and `ok`, and the first delta's time —
        // the record's `time_to_first_delta_ms` — lands in the histogram
        // under the model, as a count and a sum.
        let store = counted(
            Kind::ModelStream,
            json!({
                "turn": 1,
                "model": "test-model",
                "delta_count": 12,
                "time_to_first_delta_ms": 410,
                "usage": { "input_tokens": 40, "output_tokens": 60 }
            }),
        );
        let snapshot = store.snapshot();
        assert_eq!(
            scalar(
                &snapshot,
                "dch.model.requests",
                &[("model", "test-model"), ("outcome", "ok")]
            ),
            1,
            "the stream's request, under its model"
        );
        let histogram = histogram_of(
            &snapshot,
            "dch.model.time_to_first_delta_ms",
            &[("model", "test-model")],
        );
        assert_eq!(histogram["count"], json!(1), "one sample: {histogram}");
        assert_eq!(
            histogram["sum"],
            json!(410),
            "the record's own field: {histogram}"
        );
    }

    /// One record per catalog row, in its producer's own shape.
    fn catalog_cases() -> Vec<(&'static str, Kind, Value)> {
        vec![
            (
                "dch.session.opens",
                Kind::SessionOpen,
                json!({ "mode": "tui" }),
            ),
            ("dch.runs", Kind::RunEnd, json!({ "success": true })),
            (
                "dch.turns",
                Kind::TurnEnd,
                json!({ "stop_reason": "EndTurn", "duration_ms": 9 }),
            ),
            (
                "dch.turn.duration_ms",
                Kind::TurnEnd,
                json!({ "stop_reason": "EndTurn", "duration_ms": 9 }),
            ),
            (
                "dch.tokens",
                Kind::TurnEnd,
                json!({ "stop_reason": "EndTurn", "tokens": { "input": 3 } }),
            ),
            (
                "dch.cost.usd",
                Kind::TurnEnd,
                json!({ "stop_reason": "EndTurn", "cost_usd_micro": 1250 }),
            ),
            (
                "dch.model.requests",
                Kind::ModelStream,
                json!({ "model": "m", "delta_count": 1 }),
            ),
            (
                "dch.model.time_to_first_delta_ms",
                Kind::ModelStream,
                json!({ "model": "m", "time_to_first_delta_ms": 5 }),
            ),
            ("dch.model.retries", Kind::ModelAttemptReset, json!({})),
            (
                "dch.model.fallbacks",
                Kind::Fallback,
                json!({ "from": "a", "to": "b" }),
            ),
            (
                "dch.model.aux_requests",
                Kind::ModelAux,
                json!({ "purpose": "title", "outcome": "ok" }),
            ),
            (
                "dch.tool.calls",
                Kind::ToolResult,
                json!({ "tool": "Bash", "is_error": false, "duration_ms": 4 }),
            ),
            (
                "dch.tool.duration_ms",
                Kind::ToolResult,
                json!({ "tool": "Bash", "is_error": false, "duration_ms": 4 }),
            ),
            (
                "dch.permission.decisions",
                Kind::PermissionDecision,
                json!({ "verdict": "allow", "rule_source": "mode" }),
            ),
            (
                "dch.permission.ask_latency_ms",
                Kind::PermissionAnswer,
                json!({ "latency_ms": 120 }),
            ),
            (
                "dch.compactions",
                Kind::CompactionDone,
                json!({ "reason": "auto", "outcome": "ok" }),
            ),
            (
                "dch.queue.enqueues",
                Kind::QueueEnqueue,
                json!({ "input": "prompt" }),
            ),
            ("dch.tui.draws", Kind::TuiFrame, json!({ "draws": 2 })),
            (
                "dch.tui.draw_ms",
                Kind::TuiFrame,
                json!({ "worst_draw_ms": 7 }),
            ),
            (
                "dch.tui.cycle_p95_ms",
                Kind::TuiFrame,
                json!({ "cycle_p95_ms": 7 }),
            ),
            (
                "dch.tui.input_p95_ms",
                Kind::TuiFrame,
                json!({ "input_p95_ms": 7 }),
            ),
            ("dch.tui.rows", Kind::TuiFrame, json!({ "rows": 240 })),
            (
                "dch.tui.bake_ms",
                Kind::TuiBake,
                json!({ "duration_ms": 7, "cause": "stream" }),
            ),
            (
                "dch.telemetry.records",
                Kind::RunEnd,
                json!({ "success": true }),
            ),
            (
                "dch.telemetry.dropped",
                Kind::TelemetryDropped,
                json!({ "queue_full": 2, "session_cap": 0 }),
            ),
        ]
    }

    /// The catalog rows no record fills, and the call that fills each.
    ///
    /// `sink_errors` is counted where the recorder counts a failure, not
    /// from the notice that displays it; the row's promise is kept by that
    /// call under the descriptor's labels.
    fn counted_by_call(name: &str, store: &mut MetricsStore) {
        match name {
            "dch.telemetry.sink_errors" => store.count_sink_failure("file"),
            _ => panic!("{name} is filled by a record, or by nothing"),
        }
    }

    #[test]
    fn every_catalog_row_is_reachable_by_a_record_with_its_labels() {
        // The catalog is a promise: each row names a series some record
        // fills, under exactly the labels the descriptor lists. One
        // representative record per row in its producer's own shape, counted
        // into a fresh store, and the snapshot must hold that series with
        // those label keys — so a counting site that drifts from its
        // descriptor, or a descriptor no site fills, fails here by name.
        // The tool rows go further and assert the label's value, since
        // their fixture once spelled a field the counter never read and
        // filed every call under `unknown` while the keys still matched.
        let cases = catalog_cases();
        let by_call = ["dch.telemetry.sink_errors"];
        for (name, kind, data) in cases
            .iter()
            .map(|(name, kind, data)| (*name, *kind, data.clone()))
            .chain(
                by_call
                    .into_iter()
                    .map(|name| (name, Kind::RunStart, Value::Null)),
            )
        {
            let descriptor = METRICS
                .iter()
                .find(|descriptor| descriptor.name == name)
                .unwrap_or_else(|| panic!("{name} is not a catalog row"));
            let snapshot = if by_call.contains(&name) {
                let mut store = MetricsStore::default();
                counted_by_call(name, &mut store);
                store.snapshot()
            } else {
                counted(kind, data).snapshot()
            };
            let series = snapshot
                .series
                .iter()
                .find(|series| series.name == name)
                .unwrap_or_else(|| {
                    panic!(
                        "no {name} series after one {kind:?} record: {:?}",
                        snapshot.series
                    )
                });
            let mut keys: Vec<&str> = series.labels.keys().map(String::as_str).collect();
            keys.sort_unstable();
            let mut wanted: Vec<&str> = descriptor.labels.to_vec();
            wanted.sort_unstable();
            assert_eq!(keys, wanted, "{name}: the labels are the descriptor's");
        }
        assert_eq!(
            scalar(
                &counted(
                    Kind::ToolResult,
                    json!({ "tool": "Bash", "is_error": false, "duration_ms": 4 }),
                )
                .snapshot(),
                "dch.tool.calls",
                &[("tool", "Bash"), ("outcome", "ok")],
            ),
            1,
            "the fixture exercises the ok arm, by the field the observer writes"
        );
        let errored = counted(
            Kind::ToolResult,
            json!({ "tool": "Bash", "is_error": true, "duration_ms": 4 }),
        );
        assert_eq!(
            scalar(
                &errored.snapshot(),
                "dch.tool.calls",
                &[("tool", "Bash"), ("outcome", "error")]
            ),
            1,
            "a failed call files under error"
        );
        let mut store = MetricsStore::default();
        store.set_bytes("file", 4096);
        let snapshot = store.snapshot();
        assert_eq!(
            scalar(&snapshot, "dch.telemetry.bytes", &[("sink", "file")]),
            4096,
            "the bytes row, set by the recorder's reading of its sinks"
        );
    }

    #[test]
    fn a_capped_sink_is_a_drop_not_an_error() {
        // The recorder's contract: a batch the session cap refuses is
        // reported as `capped` and counted under the cap's drop reason, not
        // as a sink error — the store follows the recorder, so the
        // `sink_errors` series holds failures alone. The series is filled
        // where the recorder counts a failure, once per failure; a notice
        // is the display's, deduplicated on its wording, and counts nothing.
        let capped = counted(
            Kind::TelemetrySink,
            json!({ "sink": "file", "event": "capped", "bytes": 10 }),
        );
        assert!(
            capped
                .snapshot()
                .series
                .iter()
                .all(|series| series.name != "dch.telemetry.sink_errors"),
            "a capped batch is no sink error: {:?}",
            capped.snapshot().series
        );
        let noticed = counted(
            Kind::TelemetrySink,
            json!({ "sink": "file", "event": "failed" }),
        );
        assert!(
            noticed
                .snapshot()
                .series
                .iter()
                .all(|series| series.name != "dch.telemetry.sink_errors"),
            "and a notice alone is no count either: {:?}",
            noticed.snapshot().series
        );
        let mut failed = MetricsStore::default();
        failed.count_sink_failure("file");
        failed.count_sink_failure("file");
        assert_eq!(
            scalar(
                &failed.snapshot(),
                "dch.telemetry.sink_errors",
                &[("sink", "file")]
            ),
            2,
            "two failures of one wording are two in the series, as on the handle"
        );
        let mut disabled = MetricsStore::default();
        disabled.count_sink_failure("http");
        assert_eq!(
            scalar(
                &disabled.snapshot(),
                "dch.telemetry.sink_errors",
                &[("sink", "http")]
            ),
            1,
            "a sink taken out of the run is a failure too, counted where the recorder counts it: {:?}",
            disabled.snapshot().series
        );
        let skipped = counted(
            Kind::TelemetrySink,
            json!({ "sink": "otlp", "event": "skipped" }),
        );
        assert!(
            skipped
                .snapshot()
                .series
                .iter()
                .all(|series| series.name != "dch.telemetry.sink_errors"),
            "a sink skipped at configure is no failure"
        );
    }

    #[test]
    fn an_absent_label_source_yields_unknown_not_a_new_series() {
        let snapshot = counted(Kind::TurnEnd, json!({ "success": true })).snapshot();
        let turns: Vec<&Series> = snapshot
            .series
            .iter()
            .filter(|series| series.name == "dch.turns")
            .collect();
        assert_eq!(turns.len(), 1, "one series, not a skipped record");
        assert_eq!(
            turns[0].labels.get("stop_reason").map(String::as_str),
            Some(UNKNOWN)
        );
    }

    #[test]
    fn percentiles_read_from_fixed_buckets() {
        assert_eq!(
            BUCKETS.to_vec(),
            loopctl::metrics::session::default_buckets(),
            "the boundaries are loopctl's defaults"
        );
        let mut store = MetricsStore::default();
        for (seq, ms) in [(1, 300_u64), (2, 4_000_u64)] {
            store.count(&Record {
                data: json!({ "tool": "Read", "is_error": false, "duration_ms": ms }),
                ..record(seq, Kind::ToolResult)
            });
        }
        let snapshot = store.snapshot();
        let durations = histogram_of(&snapshot, "dch.tool.duration_ms", &[("tool", "Read")]);
        assert_eq!(durations["count"], json!(2));
        assert_eq!(durations["sum"], json!(4_300));
        let buckets: Vec<(u64, u64)> =
            serde_json::from_value(durations["buckets"].clone()).expect("the buckets are pairs");
        assert_eq!(buckets.len(), BUCKETS.len(), "the thirteen boundaries");
        let at = |boundary: u64| {
            buckets
                .iter()
                .find(|(le, _)| *le == boundary)
                .map_or(0, |(_, count)| *count)
        };
        assert_eq!(at(250), 0, "300 ms is above 250");
        assert_eq!(at(500), 1, "and at or under 500");
        assert_eq!(at(2_500), 1, "4,000 ms is above 2,500");
        assert_eq!(at(5_000), 2, "and at or under 5,000: cumulative");
        assert_eq!(at(60_000), 2, "the last boundary holds every sample here");
    }
}
