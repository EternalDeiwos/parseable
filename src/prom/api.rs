// SPDX-License-Identifier: AGPL-3.0-or-later

//! The HTTP handlers of the Prometheus API, and the JSON format of their
//! answers. See the section "HTTP surface" of `FORK_DESIGN.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use actix_web::body::MessageBody;
use actix_web::dev::{ServiceRequest, ServiceResponse};
use actix_web::http::StatusCode;
use actix_web::http::header::{self, ContentType};
use actix_web::middleware::Next;
use actix_web::{HttpMessage, HttpRequest, HttpResponse, ResponseError, web};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};

use super::State;
use super::limits;
use super::source::{
    self, Grants, LabelSet, Matcher, QueryValue, Sampled, Scope, SourceError, Window,
};
use super::token::TokenError;

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("{0}")]
    BadData(String),
    #[error("{0}")]
    Execution(String),
    #[error("query timed out")]
    Timeout,
    #[error("internal error")]
    Internal,
    #[error("unauthorized")]
    Unauthorized,
    #[error("the identity provider is not available")]
    Unavailable,
}

impl From<SourceError> for ApiError {
    fn from(e: SourceError) -> Self {
        match e {
            SourceError::BadQuery(m) => ApiError::BadData(m),
            SourceError::Execution(m) => ApiError::Execution(m),
            SourceError::Timeout => ApiError::Timeout,
            SourceError::Internal => ApiError::Internal,
        }
    }
}

impl From<TokenError> for ApiError {
    fn from(e: TokenError) -> Self {
        tracing::debug!("prom: {e}");
        match e {
            TokenError::KeysUnavailable => ApiError::Unavailable,
            _ => ApiError::Unauthorized,
        }
    }
}

impl ResponseError for ApiError {
    fn status_code(&self) -> StatusCode {
        match self {
            ApiError::BadData(_) => StatusCode::BAD_REQUEST,
            ApiError::Execution(_) => StatusCode::UNPROCESSABLE_ENTITY,
            ApiError::Timeout | ApiError::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            ApiError::Internal => StatusCode::INTERNAL_SERVER_ERROR,
            ApiError::Unauthorized => StatusCode::UNAUTHORIZED,
        }
    }

    fn error_response(&self) -> HttpResponse {
        let kind = match self {
            ApiError::BadData(_) => "bad_data",
            ApiError::Execution(_) => "execution",
            ApiError::Timeout => "timeout",
            ApiError::Internal | ApiError::Unavailable => "internal",
            ApiError::Unauthorized => "unauthorized",
        };
        let mut response = HttpResponse::build(self.status_code());
        if let ApiError::Unauthorized = self {
            response.insert_header((header::WWW_AUTHENTICATE, "Bearer"));
        }
        response
            .insert_header((header::CACHE_CONTROL, "no-store"))
            .content_type(ContentType::json())
            .body(
                json!({"status": "error", "errorType": kind, "error": self.to_string()})
                    .to_string(),
            )
    }
}

type Answer = Result<HttpResponse, ApiError>;

fn success(data: Value) -> Answer {
    Ok(HttpResponse::Ok()
        .insert_header((header::CACHE_CONTROL, "no-store"))
        .content_type(ContentType::json())
        .body(json!({"status": "success", "data": data}).to_string()))
}

/// Validates the bearer token, and gives the request the grants of its
/// claims. A request without a valid token gets 401 and reaches no handler.
pub async fn authenticate(
    state: web::Data<State>,
    req: ServiceRequest,
    next: Next<impl MessageBody + 'static>,
) -> Result<ServiceResponse<impl MessageBody>, actix_web::Error> {
    let token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or(ApiError::Unauthorized)?;
    let claims = state
        .validator
        .validate(token)
        .await
        .map_err(ApiError::from)?;
    let (grants, rules) = state.policy.grants(&claims);
    // Log the subject and the rule indexes only, never the token.
    tracing::debug!(sub = %claims["sub"], ?rules, "prom: request");
    req.extensions_mut().insert(Arc::new(grants));
    next.call(req).await
}

pub fn routes(config: &mut web::ServiceConfig) {
    config
        .route("/query", web::get().to(query))
        .route("/query", web::post().to(query))
        .route("/query_range", web::get().to(query_range))
        .route("/query_range", web::post().to(query_range))
        .route("/series", web::get().to(series))
        .route("/series", web::post().to(series))
        .route("/labels", web::get().to(labels))
        .route("/labels", web::post().to(labels))
        .route("/label/{name}/values", web::get().to(label_values))
        .route("/metadata", web::get().to(metadata))
        .route("/status/buildinfo", web::get().to(buildinfo))
        .route("/rules", web::get().to(rules))
        .route("/query_exemplars", web::get().to(query_exemplars))
        .route("/query_exemplars", web::post().to(query_exemplars));
}

/// The form values of a request: the query string, and a form body.
struct Params(Vec<(String, String)>);

impl Params {
    fn new(req: &HttpRequest, body: &[u8]) -> Self {
        let mut pairs: Vec<(String, String)> =
            url::form_urlencoded::parse(req.query_string().as_bytes())
                .into_owned()
                .collect();
        if req.content_type() == "application/x-www-form-urlencoded" {
            pairs.extend(url::form_urlencoded::parse(body).into_owned());
        }
        Params(pairs)
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn required(&self, name: &str) -> Result<&str, ApiError> {
        self.get(name).ok_or_else(|| missing(name))
    }

    fn required_time(&self, name: &str) -> Result<i64, ApiError> {
        self.time(name)?.ok_or_else(|| missing(name))
    }

    /// A time as Unix seconds or RFC 3339, in milliseconds.
    fn time(&self, name: &str) -> Result<Option<i64>, ApiError> {
        let Some(text) = self.get(name) else {
            return Ok(None);
        };
        let bad = || ApiError::BadData(format!("cannot parse {text:?} to a valid timestamp"));
        if let Ok(seconds) = text.parse::<f64>() {
            return if seconds.is_finite() {
                Ok(Some((seconds * 1000.0).round() as i64))
            } else {
                Err(bad())
            };
        }
        DateTime::parse_from_rfc3339(text)
            .map(|t| Some(t.timestamp_millis()))
            .map_err(|_| bad())
    }

    /// The window of `start` and `end`. Without them, the window ends now
    /// and is as long as the limit.
    fn window(&self) -> Result<Window, ApiError> {
        let end_ms = self.time("end")?.unwrap_or_else(now_ms);
        let start_ms = self
            .time("start")?
            .unwrap_or(end_ms - limits::millis(limits::MAX_SELECT_WINDOW));
        Ok(Window { start_ms, end_ms })
    }

    /// The matchers of each `match[]` value.
    fn selectors(&self) -> Result<Vec<Vec<Matcher>>, ApiError> {
        self.0
            .iter()
            .filter(|(k, _)| k == "match[]")
            .map(|(_, v)| source::parse_selector(v).map_err(ApiError::from))
            .collect()
    }
}

fn missing(name: &str) -> ApiError {
    ApiError::BadData(format!("missing parameter {name:?}"))
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn scope(state: &State, grants: &Grants) -> Scope {
    Scope {
        stream: state.stream.clone(),
        grants: grants.clone(),
    }
}

/// A sample value as Prometheus writes it.
fn value_text(v: f64) -> String {
    match v {
        v if v.is_nan() => "NaN".into(),
        f64::INFINITY => "+Inf".into(),
        f64::NEG_INFINITY => "-Inf".into(),
        v => v.to_string(),
    }
}

fn point(t_ms: i64, v: f64) -> Value {
    json!([t_ms as f64 / 1000.0, value_text(v)])
}

fn metric(labels: &LabelSet) -> Value {
    Value::Object(
        labels
            .iter()
            .map(|(n, v)| (n.clone(), Value::from(v.as_str())))
            .collect::<Map<_, _>>(),
    )
}

fn vector(series: &[Sampled]) -> Value {
    series
        .iter()
        .flat_map(|s| {
            s.points
                .iter()
                .map(|(t, v)| json!({"metric": metric(&s.labels), "value": point(*t, *v)}))
        })
        .collect()
}

fn matrix(series: &[Sampled]) -> Value {
    series
        .iter()
        .map(|s| {
            let values: Vec<Value> = s.points.iter().map(|(t, v)| point(*t, *v)).collect();
            json!({"metric": metric(&s.labels), "values": values})
        })
        .collect()
}

async fn query(
    req: HttpRequest,
    body: web::Bytes,
    state: web::Data<State>,
    grants: web::ReqData<Arc<Grants>>,
) -> Answer {
    let params = Params::new(&req, &body);
    let at_ms = params.time("time")?.unwrap_or_else(now_ms);
    let value =
        source::instant_query(&scope(&state, &grants), params.required("query")?, at_ms).await?;
    let (kind, result) = match value {
        QueryValue::Vector(s) => ("vector", vector(&s)),
        QueryValue::Matrix(s) => ("matrix", matrix(&s)),
        QueryValue::Scalar(v) => ("scalar", point(at_ms, v)),
        QueryValue::String(s) => ("string", json!([at_ms as f64 / 1000.0, s])),
    };
    success(json!({"resultType": kind, "result": result}))
}

async fn query_range(
    req: HttpRequest,
    body: web::Bytes,
    state: web::Data<State>,
    grants: web::ReqData<Arc<Grants>>,
) -> Answer {
    let params = Params::new(&req, &body);
    let window = Window {
        start_ms: params.required_time("start")?,
        end_ms: params.required_time("end")?,
    };
    let step = params.required("step")?;
    let step_ms = match step.parse::<f64>() {
        Ok(seconds) if seconds.is_finite() => (seconds * 1000.0).round() as i64,
        _ => source::parse_duration_ms(step).ok_or_else(|| {
            ApiError::BadData(format!("cannot parse {step:?} to a valid duration"))
        })?,
    };
    let series = source::range_query(
        &scope(&state, &grants),
        params.required("query")?,
        window,
        step_ms,
    )
    .await?;
    success(json!({"resultType": "matrix", "result": matrix(&series)}))
}

/// The label sets of the granted series that match the `match[]` values
/// of the request.
async fn label_sets(
    params: &Params,
    state: &State,
    grants: &Grants,
) -> Result<BTreeSet<LabelSet>, ApiError> {
    let scope = scope(state, grants);
    Ok(source::label_sets(&scope, &params.selectors()?, params.window()?).await?)
}

async fn series(
    req: HttpRequest,
    body: web::Bytes,
    state: web::Data<State>,
    grants: web::ReqData<Arc<Grants>>,
) -> Answer {
    let params = Params::new(&req, &body);
    if params.get("match[]").is_none() {
        return Err(ApiError::BadData("no match[] parameter provided".into()));
    }
    let sets = label_sets(&params, &state, &grants).await?;
    success(sets.iter().map(metric).collect())
}

async fn labels(
    req: HttpRequest,
    body: web::Bytes,
    state: web::Data<State>,
    grants: web::ReqData<Arc<Grants>>,
) -> Answer {
    let sets = label_sets(&Params::new(&req, &body), &state, &grants).await?;
    let names: BTreeSet<&str> = sets.iter().flatten().map(|(n, _)| n.as_str()).collect();
    success(json!(names))
}

async fn label_values(
    req: HttpRequest,
    name: web::Path<String>,
    state: web::Data<State>,
    grants: web::ReqData<Arc<Grants>>,
) -> Answer {
    let sets = label_sets(&Params::new(&req, &[]), &state, &grants).await?;
    let values: BTreeSet<&str> = sets
        .iter()
        .flatten()
        .filter(|(n, _)| *n == *name)
        .map(|(_, v)| v.as_str())
        .collect();
    success(json!(values))
}

async fn metadata(state: web::Data<State>, grants: web::ReqData<Arc<Grants>>) -> Answer {
    let end_ms = now_ms();
    let window = Window {
        start_ms: end_ms - limits::millis(limits::MAX_SELECT_WINDOW),
        end_ms,
    };
    let infos = source::metadata(&scope(&state, &grants), window).await?;
    let mut data: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for info in infos {
        let entry = json!({"type": info.kind, "help": info.help, "unit": info.unit});
        data.entry(info.name).or_default().push(entry);
    }
    success(json!(data))
}

/// The fixed answer of a Prometheus server. Grafana reads the version to
/// select the API features that it uses.
async fn buildinfo() -> Answer {
    success(json!({
        "version": limits::PROMETHEUS_VERSION,
        "revision": "", "branch": "", "buildUser": "", "buildDate": "", "goVersion": "",
    }))
}

async fn rules() -> Answer {
    success(json!({"groups": []}))
}

async fn query_exemplars() -> Answer {
    Err(ApiError::BadData("exemplars are not supported".into()))
}
