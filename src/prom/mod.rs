// SPDX-License-Identifier: AGPL-3.0-or-later

//! Prometheus query scope of the fork. See `FORK.md` for the edits that
//! connect this module to upstream files, and `FORK_DESIGN.md` for the
//! design.
//!
//! - `token`: validation of the access token
//! - `policy`: the rules that turn claims into grants
//! - `source`: the row filter, the scan, and the adapter to `promql-rs`
//! - `api`: the HTTP handlers

mod api;
mod policy;
mod source;
mod token;

use std::path::PathBuf;
use std::sync::OnceLock;

use actix_web::{middleware::from_fn, web};
use clap::Parser;

use crate::{option::validation, parseable::PARSEABLE};

#[derive(Parser, Debug, Default)]
pub struct PromOptions {
    #[arg(
        long = "promql-policy-path",
        name = "promql-policy-path",
        env = "P_PROMQL_POLICY_PATH",
        value_parser = validation::file_path,
        help = "Path of the PromQL policy file. Without it, the server does not mount the Prometheus scope"
    )]
    pub policy_path: Option<PathBuf>,

    #[arg(
        long = "promql-stream",
        name = "promql-stream",
        env = "P_PROMQL_STREAM",
        help = "Name of the metrics stream that the Prometheus scope reads"
    )]
    pub stream: Option<String>,

    #[arg(
        long = "promql-audience",
        name = "promql-audience",
        env = "P_PROMQL_AUDIENCE",
        help = "Expected `aud` claim of an access token for the Prometheus scope"
    )]
    pub audience: Option<String>,
}

/// The limits and other fixed values of the scope. At a limit, the scope
/// returns an error. It does not cut a result.
pub(crate) mod limits {
    use std::time::Duration;

    pub const fn millis(d: Duration) -> i64 {
        d.as_millis() as i64
    }

    /// Time window of one selector, and the default window of the label
    /// endpoints
    pub const MAX_SELECT_WINDOW: Duration = Duration::from_secs(7 * 24 * 3600);
    /// Steps of one range query
    pub const MAX_STEPS: i64 = 11_000;
    /// Series of one selector, and label sets of one label request
    pub const MAX_SERIES: usize = 10_000;
    /// Samples of one selector
    pub const MAX_SAMPLES: usize = 5_000_000;
    /// Queries at the same time
    pub const MAX_CONCURRENT_QUERIES: usize = 4;
    /// Time for one query
    pub const QUERY_TIMEOUT: Duration = Duration::from_secs(30);
    /// Length of the query text
    pub const MAX_QUERY_BYTES: usize = 8 * 1024;
    /// Values of one policy variable
    pub const MAX_VARIABLE_VALUES: usize = 256;
    /// Tolerance for the time claims of a token, and for the clock of a
    /// sample source
    pub const CLOCK_SKEW: Duration = Duration::from_secs(30);
    /// Minimum time between two key downloads from the issuer
    pub const JWKS_REFRESH_INTERVAL: Duration = Duration::from_secs(60);
    /// Maximum time from the time of a sample to its ingestion. A scan
    /// reads files of ingestion times up to this much after its window.
    pub const MAX_INGEST_DELAY: Duration = Duration::from_secs(24 * 3600);
    /// The version that `status/buildinfo` gives to Grafana
    pub const PROMETHEUS_VERSION: &str = "2.53.0";
}

/// The state of the scope, made one time at startup.
pub(crate) struct State {
    policy: policy::Policy,
    validator: token::Validator,
    stream: String,
}

impl State {
    fn new(options: &crate::cli::Options) -> Result<Self, String> {
        let path = options
            .prom
            .policy_path
            .as_ref()
            .ok_or("P_PROMQL_POLICY_PATH is not set")?;
        let stream = options
            .prom
            .stream
            .clone()
            .ok_or("P_PROMQL_STREAM is not set")?;
        let audience = options
            .prom
            .audience
            .clone()
            .ok_or("P_PROMQL_AUDIENCE is not set")?;
        let openid = options.openid().ok_or(
            "the Prometheus scope needs P_OIDC_ISSUER, P_OIDC_CLIENT_ID, and P_OIDC_CLIENT_SECRET",
        )?;
        if audience == openid.id {
            return Err("P_PROMQL_AUDIENCE must be different from P_OIDC_CLIENT_ID".into());
        }
        let policy = policy::Policy::load(path).map_err(|e| e.to_string())?;
        Ok(State {
            policy,
            validator: token::Validator::new(openid, audience),
            stream,
        })
    }
}

static STATE: OnceLock<web::Data<State>> = OnceLock::new();

/// Mounts the scope `/prom` at the root, so that the Prometheus API is at
/// `/prom/api/v1`. The scope stays absent without a policy file and in
/// multi-tenant mode.
pub fn configure(config: &mut web::ServiceConfig) {
    let options = &PARSEABLE.options;
    if options.prom.policy_path.is_none() || options.is_multi_tenant() {
        return;
    }
    // Each HTTP worker calls this function. The first call makes the state.
    // A configuration error stops the server, because the seam has no other
    // way to report an error at startup.
    let state = STATE.get_or_init(|| match State::new(options) {
        Ok(state) => web::Data::new(state),
        Err(e) => {
            tracing::error!("prom: the Prometheus scope cannot start: {e}");
            std::process::exit(1);
        }
    });
    let auth_state = state.clone();
    config.service(
        web::scope("/prom/api/v1")
            .app_data(state.clone())
            .wrap(from_fn(move |req, next| {
                api::authenticate(auth_state.clone(), req, next)
            }))
            .configure(api::routes),
    );
}
