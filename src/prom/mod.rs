// SPDX-License-Identifier: AGPL-3.0-or-later

//! Prometheus query scope of the fork. See `FORK.md` for the edits that
//! connect this module to upstream files.

use std::path::PathBuf;

use actix_web::web;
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

/// Mounts the scope `/prom` at the root, so that the Prometheus API is at
/// `/prom/api/v1`. The scope stays absent without a policy file and in
/// multi-tenant mode.
pub fn configure(config: &mut web::ServiceConfig) {
    let options = &PARSEABLE.options;
    if options.prom.policy_path.is_none() || options.is_multi_tenant() {
        return;
    }
    config.service(web::scope("/prom/api/v1"));
}
