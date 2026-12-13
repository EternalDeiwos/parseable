// SPDX-License-Identifier: AGPL-3.0-or-later

//! The reader of metric rows, and the adapter to `promql-rs`.
//!
//! [`scan`] is the only function that reads rows of the metrics stream. Its
//! filter is the grants AND the request matchers AND the time window. All
//! other modules see only the types of this module, so that a change of the
//! `promql-rs` revision touches this file only.

use std::collections::{BTreeSet, HashMap};
use std::error::Error as _;
use std::sync::{Arc, LazyLock};

use actix_web::Either;
use async_trait::async_trait;
use chrono::DateTime;
use datafusion::arrow::array::{Array, ArrayRef, AsArray, RecordBatch};
use datafusion::arrow::compute::cast as cast_array;
use datafusion::arrow::datatypes::{DataType, Float64Type, Int64Type, Schema, TimeUnit};
use datafusion::catalog::Session;
use datafusion::common::{DataFusionError, ScalarValue, TableReference};
use datafusion::functions::expr_fn::{coalesce, regexp_like};
use datafusion::logical_expr::utils::{conjunction, disjunction};
use datafusion::logical_expr::{Expr, cast, ident, lit};
use datafusion::physical_plan::ExecutionPlan;
use promql_engine::{
    Engine, EngineError, InstantResult, MemorySeriesSource, RangeQuery, SelectHints, Series,
    SeriesSource, series,
};
use promql_parser::ast::{LabelMatcher, MatchOp as ParserMatchOp};
use regex::Regex;
use tokio::sync::Semaphore;

use super::limits;
use crate::otel::metrics::OTEL_METRICS_KNOWN_FIELD_LIST;
use crate::parseable::PARSEABLE;
use crate::query::{QUERY_SESSION, Query, execute};
use crate::utils::time::TimeRange;

const METRIC_NAME_LABEL: &str = "__name__";
const METRIC_NAME: &str = "metric_name";
const TIME: &str = "time_unix_nano";
const VALUE: &str = "data_point_value";
/// Output names of the sample columns. A label column never starts with
/// `p_`, so these names cannot hide a label.
const OUT_TIME: &str = "p_prom_time";
const OUT_VALUE: &str = "p_prom_value";

/// The parsed engine is shared by all requests. It holds no data.
static ENGINE: LazyLock<Engine> = LazyLock::new(Engine::new);
static QUERY_PERMITS: Semaphore = Semaphore::const_new(limits::MAX_CONCURRENT_QUERIES);

#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    /// The request is not valid. The text is safe to show.
    #[error("{0}")]
    BadQuery(String),
    /// The query is valid but cannot run, for example at a limit. The text
    /// is safe to show.
    #[error("{0}")]
    Execution(String),
    #[error("query timed out")]
    Timeout,
    /// The cause is in the log, never in the answer.
    #[error("internal error")]
    Internal,
}

/// Logs the cause, and returns an error that holds no detail.
fn internal(context: &str, error: impl std::fmt::Display) -> SourceError {
    tracing::error!("prom: {context}: {error}");
    SourceError::Internal
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchOp {
    Equal,
    NotEqual,
    RegexEqual,
    RegexNotEqual,
}

/// One label matcher, as in a PromQL selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Matcher {
    pub name: String,
    pub op: MatchOp,
    pub value: String,
}

impl Matcher {
    pub fn new(name: impl Into<String>, op: MatchOp, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            op,
            value: value.into(),
        }
    }

    /// The pattern of a regex matcher, anchored as Prometheus anchors it.
    fn pattern(&self) -> String {
        format!("^(?s:{})$", self.value)
    }

    /// Makes sure that the regex of a regex matcher compiles.
    pub fn validate(&self) -> Result<(), SourceError> {
        self.matches("").map(|_| ())
    }

    /// The result of the matcher on one label value.
    fn matches(&self, value: &str) -> Result<bool, SourceError> {
        let regex = || {
            Regex::new(&self.pattern()).map_err(|_| {
                SourceError::BadQuery(format!(
                    "invalid regular expression for label {:?}",
                    self.name
                ))
            })
        };
        Ok(match self.op {
            MatchOp::Equal => value == self.value,
            MatchOp::NotEqual => value != self.value,
            MatchOp::RegexEqual => regex()?.is_match(value),
            MatchOp::RegexNotEqual => !regex()?.is_match(value),
        })
    }
}

impl From<&LabelMatcher> for Matcher {
    fn from(m: &LabelMatcher) -> Self {
        let op = match m.op {
            ParserMatchOp::Equal => MatchOp::Equal,
            ParserMatchOp::NotEqual => MatchOp::NotEqual,
            ParserMatchOp::RegexEqual => MatchOp::RegexEqual,
            ParserMatchOp::RegexNotEqual => MatchOp::RegexNotEqual,
        };
        Matcher::new(&m.name, op, &m.value)
    }
}

/// Parses a series selector such as `up{job="a"}` into its matchers. The
/// regex of a matcher is not checked here: [`scan`] checks it before use.
pub fn parse_selector(text: &str) -> Result<Vec<Matcher>, SourceError> {
    let matchers = promql_parser::parse_metric_selector(text)
        .map_err(|e| SourceError::BadQuery(e.to_string()))?;
    Ok(matchers.iter().map(Matcher::from).collect())
}

/// Parses a Prometheus duration such as `15s` or `1m30s` into milliseconds.
pub fn parse_duration_ms(text: &str) -> Option<i64> {
    promql_parser::parse_duration_seconds(text)
        .ok()
        .map(|seconds| (seconds * 1000.0) as i64)
}

/// The series that a user can read: each entry is one set of matchers, and
/// a row is granted when it matches all matchers of at least one set.
/// No entry grants nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Grants(Vec<Vec<Matcher>>);

impl Grants {
    pub fn new(sets: Vec<Vec<Matcher>>) -> Self {
        Self(sets)
    }
}

/// Time window of a scan, in milliseconds since the epoch, both ends
/// included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub start_ms: i64,
    pub end_ms: i64,
}

impl Window {
    fn check(self) -> Result<Self, SourceError> {
        if self.end_ms < self.start_ms {
            return Err(SourceError::BadQuery("end is before start".into()));
        }
        if self.end_ms - self.start_ms > limits::millis(limits::MAX_SELECT_WINDOW) {
            return Err(SourceError::Execution(
                "the time window of a selector is longer than the limit".into(),
            ));
        }
        Ok(self)
    }
}

/// The scope reads one stream for all requests. The caller supplies the
/// grants that the token gave.
#[derive(Debug, Clone)]
pub struct Scope {
    pub stream: String,
    pub grants: Grants,
}

pub type LabelSet = Vec<(String, String)>;

/// One series of a query result.
#[derive(Debug, Clone, PartialEq)]
pub struct Sampled {
    pub labels: LabelSet,
    pub points: Vec<(i64, f64)>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum QueryValue {
    Vector(Vec<Sampled>),
    Matrix(Vec<Sampled>),
    Scalar(f64),
    String(String),
}

/// Name, type, unit, and description of one metric.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct MetricInfo {
    pub name: String,
    pub kind: String,
    pub unit: String,
    pub help: String,
}

// ---------------------------------------------------------------------------
// Filter

/// The label columns of the stream: the schema without the known OTel
/// fields, without `p_*` columns, and without columns that are not scalar.
fn label_columns(schema: &Schema) -> Vec<String> {
    schema
        .fields()
        .iter()
        .filter(|f| {
            let name = f.name().as_str();
            let scalar = f.data_type().is_primitive()
                || matches!(
                    f.data_type(),
                    DataType::Utf8 | DataType::Utf8View | DataType::LargeUtf8 | DataType::Boolean
                );
            scalar
                && !name.starts_with("p_")
                && name != METRIC_NAME_LABEL
                && !OTEL_METRICS_KNOWN_FIELD_LIST.contains(&name)
        })
        .map(|f| f.name().clone())
        .collect()
}

/// A column as text, with `""` for null. `ident` keeps a dot in a column
/// name, where `col` reads it as a qualifier.
fn text(column: &str) -> Expr {
    coalesce(vec![cast(ident(column), DataType::Utf8View), lit("")])
}

/// The value of a label in each row, or `None` when the label is not a
/// column.
fn label_value(name: &str, columns: &[String]) -> Option<Expr> {
    if name == METRIC_NAME_LABEL {
        return Some(text(METRIC_NAME));
    }
    columns.iter().any(|c| c == name).then(|| text(name))
}

fn matcher_expr(m: &Matcher, columns: &[String]) -> Result<Expr, SourceError> {
    // A label that is not a column has the value "" in each row.
    let Some(value) = label_value(&m.name, columns) else {
        return Ok(lit(m.matches("")?));
    };
    m.validate()?;
    Ok(match m.op {
        MatchOp::Equal => value.eq(lit(m.value.clone())),
        MatchOp::NotEqual => value.not_eq(lit(m.value.clone())),
        MatchOp::RegexEqual => regexp_like(value, lit(m.pattern()), None),
        MatchOp::RegexNotEqual => !regexp_like(value, lit(m.pattern()), None),
    })
}

fn all_of(matchers: &[Matcher], columns: &[String]) -> Result<Expr, SourceError> {
    let exprs = matchers
        .iter()
        .map(|m| matcher_expr(m, columns))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(conjunction(exprs).unwrap_or(lit(true)))
}

fn time_column() -> Expr {
    cast(
        ident(TIME),
        DataType::Timestamp(TimeUnit::Millisecond, None),
    )
}

fn time_literal(ms: i64) -> Expr {
    lit(ScalarValue::TimestampMillisecond(Some(ms), None))
}

/// The row filter of each scan: grants AND request matchers AND window.
/// No grants give `false`.
fn filter(
    columns: &[String],
    grants: &Grants,
    matchers: &[Matcher],
    window: Window,
) -> Result<Expr, SourceError> {
    let granted = grants
        .0
        .iter()
        .map(|set| all_of(set, columns))
        .collect::<Result<Vec<_>, _>>()?;
    let granted = disjunction(granted).unwrap_or(lit(false));
    Ok(granted
        .and(all_of(matchers, columns)?)
        .and(time_column().gt_eq(time_literal(window.start_ms)))
        .and(time_column().lt_eq(time_literal(window.end_ms)))
        .and(ident(VALUE).is_not_null()))
}

// ---------------------------------------------------------------------------
// Scan

/// What a scan returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Output {
    /// The label columns, the time in milliseconds, and the value of each row.
    Samples,
    /// The distinct label sets.
    LabelSets,
    /// The distinct metric descriptions.
    Metadata,
}

/// The rows of a scan, and the names of its label columns.
struct Rows {
    labels: Vec<String>,
    batches: Vec<RecordBatch>,
}

/// Reads rows of the metrics stream. This is the only function that reads
/// metric rows, and it always applies [`filter`].
async fn scan(
    scope: &Scope,
    matchers: &[Matcher],
    window: Window,
    output: Output,
) -> Result<Rows, SourceError> {
    let window = window.check()?;
    let empty = || Rows {
        labels: Vec::new(),
        batches: Vec::new(),
    };
    // A stream without data has no table. Its answer is empty, as for a
    // metric that is not granted.
    if PARSEABLE.get_stream(&scope.stream, &None).is_err() {
        return Ok(empty());
    }
    let df = QUERY_SESSION
        .get_ctx()
        .table(TableReference::bare(scope.stream.as_str()))
        .await
        .map_err(|e| internal("open the stream", e))?;
    let columns = label_columns(df.schema().as_arrow());
    if df.schema().as_arrow().column_with_name(TIME).is_none() {
        return Ok(empty());
    }
    let df = df
        .filter(filter(&columns, &scope.grants, matchers, window)?)
        .map_err(|e| internal("build the filter", e))?;

    let mut labels = Vec::with_capacity(columns.len() + 1);
    labels.push(METRIC_NAME_LABEL.to_owned());
    labels.extend(columns.iter().cloned());
    let label_exprs = || {
        labels
            .iter()
            .map(|name| label_value(name, &columns).unwrap_or(lit("")).alias(name))
            .collect::<Vec<_>>()
    };
    let df = match output {
        Output::Samples => {
            let mut exprs = label_exprs();
            exprs.push(cast(time_column(), DataType::Int64).alias(OUT_TIME));
            exprs.push(cast(ident(VALUE), DataType::Float64).alias(OUT_VALUE));
            df.select(exprs)
        }
        Output::LabelSets => df.select(label_exprs()).and_then(|df| df.distinct()),
        Output::Metadata => {
            let schema = df.schema().as_arrow().clone();
            let column = |name: &str| match schema.column_with_name(name) {
                Some(_) => text(name).alias(name),
                None => lit("").alias(name),
            };
            let exprs = [
                "metric_name",
                "metric_type",
                "metric_unit",
                "metric_description",
            ]
            .map(column)
            .to_vec();
            df.select(exprs).and_then(|df| df.distinct())
        }
    }
    .map_err(|e| internal("build the projection", e))?;

    let query = Query {
        raw_logical_plan: df.into_unoptimized_plan(),
        time_range: ingest_range(window),
        filter_tag: None,
    };
    let (result, ..) = execute(query, false, &None).await.map_err(|e| match e {
        crate::query::error::ExecuteError::Timeout(..) => SourceError::Timeout,
        e => internal("run the scan", e),
    })?;
    let Either::Left(batches) = result else {
        return Err(internal("run the scan", "a stream instead of batches"));
    };
    Ok(Rows { labels, batches })
}

/// The range of `p_timestamp` (the time of ingestion) for a window of
/// sample times. `execute` adds this range as a filter that prunes files.
/// A sample that arrives more than `MAX_INGEST_DELAY` after its own time
/// is not found.
fn ingest_range(window: Window) -> TimeRange {
    let to_time = |ms: i64| DateTime::from_timestamp_millis(ms).unwrap_or_default();
    TimeRange::new(
        to_time(
            window
                .start_ms
                .saturating_sub(limits::millis(limits::CLOCK_SKEW)),
        ),
        to_time(
            window
                .end_ms
                .saturating_add(limits::millis(limits::MAX_INGEST_DELAY)),
        ),
    )
}

fn strings(column: &ArrayRef) -> Result<Vec<String>, SourceError> {
    let column = cast_array(column, &DataType::Utf8).map_err(|e| internal("read labels", e))?;
    let column = column.as_string::<i32>();
    Ok((0..column.len())
        .map(|i| {
            if column.is_null(i) {
                String::new()
            } else {
                column.value(i).to_owned()
            }
        })
        .collect())
}

/// The label set of a row, without labels that have the value `""`.
fn label_set(names: &[String], values: impl Iterator<Item = String>) -> LabelSet {
    names
        .iter()
        .cloned()
        .zip(values)
        .filter(|(_, v)| !v.is_empty())
        .collect()
}

/// Groups the rows of a [`Output::Samples`] scan into series. Two rows
/// with the same labels belong to one series. For two samples at one time,
/// the last one stays.
fn series_of(rows: &Rows) -> Result<Vec<Series>, SourceError> {
    let total: usize = rows.batches.iter().map(RecordBatch::num_rows).sum();
    if total > limits::MAX_SAMPLES {
        return Err(SourceError::Execution(
            "the query reads more samples than the limit".into(),
        ));
    }
    let n = rows.labels.len();
    let mut grouped: HashMap<Vec<String>, Vec<(i64, f64)>> = HashMap::new();
    for batch in &rows.batches {
        let labels = (0..n)
            .map(|i| strings(batch.column(i)))
            .collect::<Result<Vec<_>, _>>()?;
        let times = batch
            .column(n)
            .as_primitive_opt::<Int64Type>()
            .ok_or_else(|| internal("read samples", "time column is not Int64"))?;
        let values = batch
            .column(n + 1)
            .as_primitive_opt::<Float64Type>()
            .ok_or_else(|| internal("read samples", "value column is not Float64"))?;
        for row in 0..batch.num_rows() {
            let key = labels.iter().map(|column| column[row].clone()).collect();
            grouped
                .entry(key)
                .or_default()
                .push((times.value(row), values.value(row)));
        }
    }
    if grouped.len() > limits::MAX_SERIES {
        return Err(SourceError::Execution(
            "the query reads more series than the limit".into(),
        ));
    }
    grouped
        .into_iter()
        .map(|(key, mut points)| {
            points.sort_by_key(|(t, _)| *t);
            let mut deduped: Vec<(i64, f64)> = Vec::with_capacity(points.len());
            for point in points {
                match deduped.last_mut() {
                    Some(last) if last.0 == point.0 => *last = point,
                    _ => deduped.push(point),
                }
            }
            let labels = label_set(&rows.labels, key.into_iter());
            let pairs: Vec<(&str, &str)> = labels
                .iter()
                .map(|(n, v)| (n.as_str(), v.as_str()))
                .collect();
            let (times, values) = deduped.into_iter().unzip();
            Series::new(&pairs, times, values).map_err(|e| internal("build a series", e))
        })
        .collect()
}

fn label_sets_of(rows: &Rows) -> Result<Vec<LabelSet>, SourceError> {
    let mut sets = Vec::new();
    for batch in &rows.batches {
        let columns = (0..rows.labels.len())
            .map(|i| strings(batch.column(i)))
            .collect::<Result<Vec<_>, _>>()?;
        for row in 0..batch.num_rows() {
            sets.push(label_set(
                &rows.labels,
                columns.iter().map(|c| c[row].clone()),
            ));
        }
    }
    Ok(sets)
}

// ---------------------------------------------------------------------------
// Engine adapter

/// The `SeriesSource` of the engine. Each `select` is one [`scan`].
#[derive(Debug)]
struct ParseableSource<'a> {
    scope: &'a Scope,
}

impl From<SourceError> for DataFusionError {
    fn from(e: SourceError) -> Self {
        DataFusionError::External(Box::new(e))
    }
}

#[async_trait]
impl SeriesSource for ParseableSource<'_> {
    async fn select(
        &self,
        state: &dyn Session,
        matchers: &[LabelMatcher],
        hints: SelectHints,
    ) -> datafusion::error::Result<Arc<dyn ExecutionPlan>> {
        let window = Window {
            start_ms: hints.start_ms,
            end_ms: hints.end_ms,
        };
        let own: Vec<Matcher> = matchers.iter().map(Matcher::from).collect();
        let rows = scan(self.scope, &own, window, Output::Samples).await?;
        // The memory source of the engine cuts the samples into the shape
        // that the engine reads. It applies the matchers a second time,
        // which can only remove rows.
        let memory = MemorySeriesSource::try_new(series_of(&rows)?)
            .map_err(|e| internal("build the series source", e))?;
        memory.select(state, matchers, hints).await
    }
}

/// Converts an engine error into an error that holds no DataFusion text.
fn engine_error(e: EngineError) -> SourceError {
    if let EngineError::Parse(_) = e {
        return SourceError::BadQuery(e.to_string());
    }
    if e.is_user_error() || matches!(e, EngineError::Unsupported(_)) {
        return SourceError::Execution(e.to_string());
    }
    // An error of `select` travels through DataFusion as an external error.
    let mut cause: Option<&(dyn std::error::Error + 'static)> = e.source();
    while let Some(error) = cause {
        if let Some(own) = error.downcast_ref::<SourceError>() {
            return match own {
                SourceError::BadQuery(m) => SourceError::BadQuery(m.clone()),
                SourceError::Execution(m) => SourceError::Execution(m.clone()),
                SourceError::Timeout => SourceError::Timeout,
                SourceError::Internal => SourceError::Internal,
            };
        }
        cause = error.source();
    }
    internal("run the engine", e)
}

/// Runs `work` under the limits of concurrency and time.
async fn limited<T>(work: impl Future<Output = Result<T, SourceError>>) -> Result<T, SourceError> {
    let _permit = QUERY_PERMITS
        .acquire()
        .await
        .map_err(|e| internal("wait for a query slot", e))?;
    tokio::time::timeout(limits::QUERY_TIMEOUT, work)
        .await
        .map_err(|_| SourceError::Timeout)?
}

fn check_query(query: &str) -> Result<(), SourceError> {
    if query.len() > limits::MAX_QUERY_BYTES {
        return Err(SourceError::BadQuery(
            "the query text is longer than the limit".into(),
        ));
    }
    Ok(())
}

fn sampled(batches: &[RecordBatch]) -> Result<Vec<Sampled>, SourceError> {
    let decoded = series::decode(batches)
        .and_then(series::coalesce)
        .map_err(|e| internal("decode the result", e))?;
    Ok(decoded
        .iter()
        .map(|s| Sampled {
            labels: s
                .labels()
                .map(|(n, v)| (n.to_owned(), v.to_owned()))
                .collect(),
            points: s
                .timestamps()
                .iter()
                .copied()
                .zip(s.values().iter().copied())
                .collect(),
        })
        .collect())
}

/// Evaluates a PromQL query at one time.
pub async fn instant_query(
    scope: &Scope,
    query: &str,
    at_ms: i64,
) -> Result<QueryValue, SourceError> {
    check_query(query)?;
    let source = ParseableSource { scope };
    limited(async {
        let result = ENGINE
            .instant_query_async(&source, query, at_ms)
            .await
            .map_err(engine_error)?;
        Ok(match result {
            InstantResult::Vector(b) => QueryValue::Vector(sampled(&b)?),
            InstantResult::Matrix(b) => QueryValue::Matrix(sampled(&b)?),
            InstantResult::Scalar(v) => QueryValue::Scalar(v),
            InstantResult::String(s) => QueryValue::String(s),
        })
    })
    .await
}

/// Evaluates a PromQL query at each step of a range.
pub async fn range_query(
    scope: &Scope,
    query: &str,
    window: Window,
    step_ms: i64,
) -> Result<Vec<Sampled>, SourceError> {
    check_query(query)?;
    if step_ms <= 0 {
        return Err(SourceError::BadQuery("step must be positive".into()));
    }
    if (window.end_ms - window.start_ms) / step_ms + 1 > limits::MAX_STEPS {
        return Err(SourceError::BadQuery(
            "the range query has more steps than the limit".into(),
        ));
    }
    let source = ParseableSource { scope };
    let range = RangeQuery::new(window.start_ms, window.end_ms, step_ms);
    limited(async {
        let batches = ENGINE
            .range_query_async(&source, query, &range)
            .await
            .map_err(engine_error)?;
        sampled(&batches)
    })
    .await
}

/// The distinct label sets of the granted series that match at least one
/// selector. No selector selects all granted series.
pub async fn label_sets(
    scope: &Scope,
    selectors: &[Vec<Matcher>],
    window: Window,
) -> Result<BTreeSet<LabelSet>, SourceError> {
    let all = [Vec::new()];
    let selectors = if selectors.is_empty() {
        &all[..]
    } else {
        selectors
    };
    limited(async {
        let mut sets = BTreeSet::new();
        for matchers in selectors {
            let rows = scan(scope, matchers, window, Output::LabelSets).await?;
            sets.extend(label_sets_of(&rows)?);
            if sets.len() > limits::MAX_SERIES {
                return Err(SourceError::Execution(
                    "the request reads more series than the limit".into(),
                ));
            }
        }
        Ok(sets)
    })
    .await
}

/// The descriptions of the granted metrics.
pub async fn metadata(scope: &Scope, window: Window) -> Result<Vec<MetricInfo>, SourceError> {
    limited(async {
        let rows = scan(scope, &[], window, Output::Metadata).await?;
        let mut infos = BTreeSet::new();
        for batch in &rows.batches {
            let column = |i| strings(batch.column(i));
            let (names, kinds, units, helps) = (column(0)?, column(1)?, column(2)?, column(3)?);
            for (((name, kind), unit), help) in names.into_iter().zip(kinds).zip(units).zip(helps) {
                let kind = match kind.as_str() {
                    "gauge" => "gauge",
                    "sum" => "counter",
                    _ => "unknown",
                };
                infos.insert(MetricInfo {
                    name,
                    kind: kind.to_owned(),
                    unit,
                    help,
                });
            }
        }
        Ok(infos.into_iter().collect())
    })
    .await
}

#[cfg(test)]
mod tests {
    use datafusion::arrow::array::{Float64Array, Int64Array, StringArray};
    use datafusion::arrow::datatypes::Field;
    use datafusion::prelude::SessionContext;

    use super::*;

    fn m(name: &str, op: MatchOp, value: &str) -> Matcher {
        Matcher::new(name, op, value)
    }

    fn schema() -> Schema {
        Schema::new(vec![
            Field::new("metric_name", DataType::Utf8, true),
            Field::new("guild", DataType::Utf8, true),
            Field::new("service.name", DataType::Utf8, true),
            Field::new(
                "time_unix_nano",
                DataType::Timestamp(TimeUnit::Millisecond, None),
                true,
            ),
            Field::new("data_point_value", DataType::Float64, true),
            Field::new(
                "p_timestamp",
                DataType::Timestamp(TimeUnit::Millisecond, None),
                true,
            ),
            Field::new("exemplars", DataType::new_list(DataType::Utf8, true), true),
        ])
    }

    /// One row: metric, guild, service.name, time, value.
    type Row = (&'static str, Option<&'static str>, &'static str, i64, f64);

    fn batch(rows: &[Row]) -> RecordBatch {
        let strings = |f: fn(&Row) -> Option<&'static str>| {
            Arc::new(rows.iter().map(f).collect::<StringArray>()) as ArrayRef
        };
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("metric_name", DataType::Utf8, true),
                Field::new("guild", DataType::Utf8, true),
                Field::new("service.name", DataType::Utf8, true),
                Field::new("time_unix_nano", DataType::Int64, true),
                Field::new("data_point_value", DataType::Float64, true),
            ])),
            vec![
                strings(|r| Some(r.0)),
                strings(|r| r.1),
                strings(|r| Some(r.2)),
                Arc::new(rows.iter().map(|r| r.3).collect::<Int64Array>()),
                Arc::new(rows.iter().map(|r| r.4).collect::<Float64Array>()),
            ],
        )
        .unwrap()
    }

    const DATA: &[Row] = &[
        ("m_ok", Some("9001"), "svc", 1_000, 1.0),
        ("m_ok", Some("9002"), "svc", 1_000, 2.0),
        ("m_ok", None, "svc", 1_000, 4.0),
        ("m_secret", Some("9001"), "svc", 1_000, 8.0),
        ("m_secret", Some("9002"), "svc", 1_000, 16.0),
    ];

    /// Applies `filter` to `DATA` in a plain DataFusion context, and returns
    /// the sum of the values of the rows that pass. Each row has a distinct
    /// power of two, so the sum names the rows.
    async fn passing(grants: &Grants, matchers: &[Matcher]) -> f64 {
        let columns = label_columns(&schema());
        let ctx = SessionContext::new();
        let df = ctx.read_batch(batch(DATA)).unwrap();
        let df = df
            .with_column(
                TIME,
                cast(
                    ident(TIME),
                    DataType::Timestamp(TimeUnit::Millisecond, None),
                ),
            )
            .unwrap();
        let window = Window {
            start_ms: 0,
            end_ms: 2_000,
        };
        let df = df
            .filter(filter(&columns, grants, matchers, window).unwrap())
            .unwrap();
        let batches = df.collect().await.unwrap();
        batches
            .iter()
            .flat_map(|b| {
                b.column_by_name(VALUE)
                    .unwrap()
                    .as_primitive::<Float64Type>()
                    .values()
                    .to_vec()
            })
            .sum()
    }

    fn guild_grant(guild: &str) -> Grants {
        Grants::new(vec![vec![m("guild", MatchOp::Equal, guild)]])
    }

    #[test]
    fn label_columns_skip_known_internal_and_nested_columns() {
        assert_eq!(label_columns(&schema()), ["guild", "service.name"]);
    }

    #[tokio::test]
    async fn no_grants_give_false() {
        assert_eq!(passing(&Grants::default(), &[]).await, 0.0);
        let any = [m(METRIC_NAME_LABEL, MatchOp::RegexEqual, ".+")];
        assert_eq!(passing(&Grants::default(), &any).await, 0.0);
    }

    #[tokio::test]
    async fn request_matchers_only_narrow_a_grant() {
        let grants = guild_grant("9001");
        assert_eq!(passing(&grants, &[]).await, 1.0 + 8.0);
        let cases = [
            (vec![m("guild", MatchOp::Equal, "9002")], 0.0),
            (vec![m("guild", MatchOp::RegexEqual, ".*")], 9.0),
            (vec![m("guild", MatchOp::NotEqual, "9001")], 0.0),
            (vec![m(METRIC_NAME_LABEL, MatchOp::NotEqual, "")], 9.0),
            (vec![m(METRIC_NAME_LABEL, MatchOp::RegexEqual, ".+")], 9.0),
            (vec![m(METRIC_NAME_LABEL, MatchOp::Equal, "m_ok")], 1.0),
            (vec![m("guild", MatchOp::RegexNotEqual, "9001")], 0.0),
        ];
        for (matchers, expected) in cases {
            assert_eq!(passing(&grants, &matchers).await, expected, "{matchers:?}");
        }
    }

    #[tokio::test]
    async fn two_sets_are_alternatives() {
        let grants = Grants::new(vec![
            vec![
                m(METRIC_NAME_LABEL, MatchOp::Equal, "m_ok"),
                m("guild", MatchOp::Equal, "9001"),
            ],
            vec![
                m(METRIC_NAME_LABEL, MatchOp::Equal, "m_secret"),
                m("guild", MatchOp::Equal, "9002"),
            ],
        ]);
        assert_eq!(passing(&grants, &[]).await, 1.0 + 16.0);
    }

    /// The admin override: `{__name__=~'.+'}` selects each row, the row
    /// without a guild included. A pattern selects the matching metrics.
    #[tokio::test]
    async fn a_regex_on_the_metric_name_grants_by_pattern() {
        let pattern =
            |p: &str| Grants::new(vec![vec![m(METRIC_NAME_LABEL, MatchOp::RegexEqual, p)]]);
        assert_eq!(passing(&pattern(".+"), &[]).await, 31.0);
        assert_eq!(passing(&pattern("m_.*"), &[]).await, 31.0);
        assert_eq!(passing(&pattern("m_s.*"), &[]).await, 8.0 + 16.0);
        assert_eq!(passing(&pattern("m_o"), &[]).await, 0.0);
        let no_guild = [m("guild", MatchOp::Equal, "")];
        assert_eq!(passing(&pattern(".+"), &no_guild).await, 4.0);
    }

    #[tokio::test]
    async fn a_guild_grant_and_a_pattern_grant_add_up() {
        let grants = Grants::new(vec![
            vec![m("guild", MatchOp::Equal, "9001")],
            vec![m(METRIC_NAME_LABEL, MatchOp::RegexEqual, "m_s.*")],
        ]);
        assert_eq!(passing(&grants, &[]).await, 1.0 + 8.0 + 16.0);
    }

    #[tokio::test]
    async fn a_label_that_is_not_a_column_is_empty() {
        let grants = guild_grant("9001");
        let ignore = [m("__ignore_usage__", MatchOp::Equal, "")];
        assert_eq!(passing(&grants, &ignore).await, 9.0);
        let absent = [m("absent", MatchOp::Equal, "x")];
        assert_eq!(passing(&grants, &absent).await, 0.0);
        // A grant on a label that is not a column grants nothing.
        assert_eq!(passing(&Grants::new(vec![absent.to_vec()]), &[]).await, 0.0);
    }

    #[tokio::test]
    async fn a_column_with_a_dot_is_one_column() {
        let grants = guild_grant("9001");
        let dotted = [m("service.name", MatchOp::Equal, "svc")];
        assert_eq!(passing(&grants, &dotted).await, 9.0);
        let other = [m("service.name", MatchOp::Equal, "other")];
        assert_eq!(passing(&grants, &other).await, 0.0);
    }

    #[tokio::test]
    async fn an_absent_label_value_is_empty() {
        let grants = Grants::new(vec![vec![m(METRIC_NAME_LABEL, MatchOp::Equal, "m_ok")]]);
        let no_guild = [m("guild", MatchOp::Equal, "")];
        assert_eq!(passing(&grants, &no_guild).await, 4.0);
    }

    #[test]
    fn an_invalid_regex_is_a_bad_query() {
        let bad = m("guild", MatchOp::RegexEqual, "(");
        assert!(matches!(
            matcher_expr(&bad, &["guild".into()]),
            Err(SourceError::BadQuery(_))
        ));
    }

    /// Rows in the shape of an `Output::Samples` scan.
    fn sample_rows(rows: &[(&str, &str, i64, f64)]) -> Rows {
        let labels = vec![METRIC_NAME_LABEL.to_owned(), "guild".to_owned()];
        let batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(METRIC_NAME_LABEL, DataType::Utf8, false),
                Field::new("guild", DataType::Utf8, false),
                Field::new(OUT_TIME, DataType::Int64, false),
                Field::new(OUT_VALUE, DataType::Float64, false),
            ])),
            vec![
                Arc::new(rows.iter().map(|r| Some(r.0)).collect::<StringArray>()),
                Arc::new(rows.iter().map(|r| Some(r.1)).collect::<StringArray>()),
                Arc::new(rows.iter().map(|r| r.2).collect::<Int64Array>()),
                Arc::new(rows.iter().map(|r| r.3).collect::<Float64Array>()),
            ],
        )
        .unwrap();
        Rows {
            labels,
            batches: vec![batch],
        }
    }

    /// Stage 0 of the design: the engine evaluates a selector, `rate`, and
    /// `sum by` over series that the adapter builds from scan rows.
    #[tokio::test]
    async fn the_engine_evaluates_series_from_scan_rows() {
        let mut rows = Vec::new();
        for i in 0..=10 {
            let t = i * 15_000;
            rows.push(("requests_total", "9001", t, (i * 15) as f64));
            rows.push(("requests_total", "9002", t, (i * 30) as f64));
            rows.push(("requests_total", "", t, (i * 60) as f64));
        }
        // A sample twice at one time: the last one stays.
        rows.push(("requests_total", "9001", 150_000, 150.0));
        let source = MemorySeriesSource::try_new(series_of(&sample_rows(&rows)).unwrap()).unwrap();
        let at = 150_000;

        let eval = |q: &'static str| {
            let source = &source;
            async move {
                match ENGINE.instant_query_async(source, q, at).await.unwrap() {
                    InstantResult::Vector(b) => sampled(&b).unwrap(),
                    other => panic!("{other:?}"),
                }
            }
        };
        let selector = eval("requests_total{guild=\"9001\"}").await;
        assert_eq!(selector.len(), 1);
        assert_eq!(selector[0].points, [(at, 150.0)]);

        let mut rates = eval("rate(requests_total[1m])").await;
        rates.sort_by(|a, b| a.labels.cmp(&b.labels));
        let values: Vec<f64> = rates.iter().map(|s| s.points[0].1).collect();
        for (value, expected) in values.iter().zip([4.0, 1.0, 2.0]) {
            assert!((value - expected).abs() < 1e-9, "{values:?}");
        }

        let sums = eval("sum by (guild) (requests_total)").await;
        assert_eq!(sums.len(), 3);
        let total = eval("sum(requests_total)").await;
        assert_eq!(total[0].points[0].1, 150.0 + 300.0 + 600.0);
    }

    #[test]
    fn label_sets_drop_empty_values() {
        let rows = sample_rows(&[("m", "", 1, 1.0), ("m", "9001", 1, 1.0)]);
        let sets = label_sets_of(&rows).unwrap();
        assert_eq!(
            sets,
            [
                vec![("__name__".to_owned(), "m".to_owned())],
                vec![
                    ("__name__".to_owned(), "m".to_owned()),
                    ("guild".to_owned(), "9001".to_owned())
                ],
            ]
        );
    }

    #[test]
    fn a_window_over_the_limit_is_refused() {
        let window = Window {
            start_ms: 0,
            end_ms: limits::millis(limits::MAX_SELECT_WINDOW) + 1,
        };
        assert!(matches!(window.check(), Err(SourceError::Execution(_))));
    }
}
