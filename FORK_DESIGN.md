# POC design: a claim-filtered Prometheus query scope in a Parseable fork

Status: proof of concept of 2026-12-13 on the branch `fork`. The scope works for `query`, `query_range`, the label endpoints, and the Grafana data source. The integration test in `tests/prom` passes, and the comparison with Prometheus meets spike criteria 2 and 3 (see "Stages"). Sections that changed after the first draft say so.

## Context

The owner wants one process on a small host that stores telemetry and also gives guests a Prometheus-compatible query endpoint. A guest must see only the series that the identity provider (IdP) exposes on the token of that guest. Grafana forwards the token with the option "Forward OAuth Identity".

Three facts make a change necessary (Parseable 3.2.9, commit `5e2251c`):

- The open-source Parseable has no PromQL engine and no Prometheus HTTP API.
- Its middleware treats each bearer value as a Parseable API key, so a forwarded JWT gets 401 (`src/handlers/http/middleware.rs:332-393`).
- Its permissions apply to a full stream. They do not filter rows (`src/rbac/role.rs:83-97`).

The POC must prove three things:

1. `promql-rs` can evaluate PromQL on the metrics table of Parseable.
2. Token claims decide which metrics a user can read, and which label filters apply to each metric.
3. Grafana Explore and Grafana Metrics Drilldown work against the scope, and show only granted series.

## Decisions

1. **Enforce at the table scan, not in the PromQL text.** One function builds the row filter. Each endpoint reads rows only through that function. This also covers a selector without a metric name, which Drilldown sends.
2. **Engine: `prometheus-community/promql-rs`, as a git dependency on one fixed commit.** It uses DataFusion 56.0.0, the same version as Parseable.
3. **No other new library.** Token validation uses `openid::biscuit`, which Parseable already has. The policy file is JSON (`serde_json`).
4. **Smallest scope:** one metrics stream, one tenant, gauge and sum metrics only.
5. **The adapter materializes the scan.** The engine runs plans in its own DataFusion context, which cannot reach the object stores of Parseable.

## Non-goals

- Histograms: no `_bucket` series and no `histogram_quantile`. Percentile panels do not work.
- Native histograms, exemplars, rules, and alerts.
- Multi-tenant mode, a reload of the policy without a restart, and token revocation.
- PromQL in the Parseable UI or in Parseable alerts.
- A contribution to upstream, and performance work.

## Request flow

1. Grafana sends a request with `Authorization: Bearer <access token>`.
2. The scope validates the token and gets the claims as `serde_json::Value`.
3. The policy turns the claims into grants: a map from a metric name to one or more matcher sets.
4. The handler makes one `ParseableSource` for this request. The source holds the grants.
5. `scan` reads rows with this filter: grants AND request matchers AND time window.
6. The handler converts the result to the Prometheus JSON format.

The scope makes no Parseable session, no user record, and no role.

## Policy file

The file holds generic rules. All data of a user comes from the token.

```json
{
  "version": 1,
  "rules": [
    { "when": [],
      "allow": ["example_items{guild='${/custos/guild/id}'}"] },
    { "when": [],
      "allow": ["{guild='${/active_guild}'}"] },
    { "when": [{ "claim": "/discord_id" }],
      "allow": ["example_uploads_total{guild='${/custos/guilds}', uploader='${/discord_id}'}"] },
    { "when": [{ "claim": "/realm_access/roles", "contains": "metrics-admin" }],
      "allow": ["example_items", "up{job=~'custos-.*'}"] }
  ]
}
```

The metric names in this example are not real names.

**Rules**

- `when` is a list of conditions on claims. All conditions must be true. An empty list accepts each valid token.
- A condition is `{"claim": P}` (the claim exists), with an optional `"equals": v` or `"contains": v`. `P` is a JSON Pointer (RFC 6901). The comparison is JSON equality.
- `allow` is a list of PromQL vector selectors. A matcher value can hold one variable `${P}`, with optional text before and after it.
- A selector without a metric name, for example `{guild='${/active_guild}'}`, applies to each metric. Its grant has no `metric_name = ...` conjunct. A selector must have at least one matcher.
- A claim that is null counts as absent. `contains` is true only when the claim is an array that holds the value.
- A regex on `__name__` in a selector without a metric name grants by pattern. `{__name__=~'custos_.*'}` grants each metric whose name starts with `custos_`. `{__name__=~'.+'}` grants all series ("allow all"). This needs no other syntax.
- Two rules for one metric are alternatives (OR). There is no deny rule, so the order of rules has no effect.
- The parser of `promql-rs` reads each selector at startup. The policy replaces a variable in the parsed value, never in the selector text.

**Admin override**

An admin rule is a nameless selector with a regex on `__name__`, under a condition on a role:

```json
{ "when": [{ "claim": "/realm_access/roles", "contains": "metrics-admin" }],
  "allow": ["{__name__=~'.+'}"] }
```

Keycloak puts the realm roles at `/realm_access/roles` when the client has the client scope `roles`. A user with the guild rule and the admin rule gets the union of both grants.

> **Warning:** An allow-all rule must have a `when` condition on a protected claim, for example a realm role. Only an admin of the identity provider must be able to set that claim. An allow-all rule with an empty `when` opens all data to each valid token.

At startup, the server logs a warning for each rule that has an empty `when` and a selector with no matcher other than `__name__`. It does not refuse such a policy.

**Expansion of a variable**

A string gives one value. An integer gives its decimal text. An array gives its elements.

| Operator | One value | Many values |
|---|---|---|
| `=` | `l="v"` | `l=~"(?:a\|b)"`, each element escaped |
| `!=` | `l!="v"` | `l!~"(?:a\|b)"`, each element escaped |
| `=~`, `!~` | the variable becomes `(?:v)`, escaped | the variable becomes `(?:a\|b)`, each element escaped |

`regex::escape` does the escape. For `=` and `!=` with many values, the text around the variable goes into each element before the escape. For `=~` and `!~`, the text around the variable is regex text. At startup, the policy makes sure that each regex compiles.

**Large integer IDs**

A Discord guild ID is a snowflake: an unsigned 64-bit integer with up to 20 digits. It can be larger than 2^53, so a float cannot hold it exactly. The scope compares label values as text, with no number conversion, so the producer and the identity provider must give the exact decimal text.

| Producer sends `guild` as | Parseable column | Text in the scan | Result |
|---|---|---|---|
| `stringValue` | `Utf8` | Exact | Equal to the claim. Use this form. |
| `intValue` (JSON string or JSON number) | `Utf8` | Exact | Equal to the claim. Parseable converts an integer attribute to text. |
| `doubleValue` | `Float64` | `1.2345678901234568e18` | Two IDs can become one value. No claim is equal to that text, so the grant gives no rows. |

A real ingest of 2026-12-13 gave these results. The producer must send `guild` as a string attribute, and must never send it as a double. A client that converts JSON numbers to doubles, for example `jq`, also changes an ID before Parseable receives it.

The claim side: a Keycloak user attribute mapper with the JSON type String gives a JSON string, which the policy uses exactly. A JSON integer claim up to `u64::MAX` gives its exact decimal text. A float claim is not usable, so the policy drops its rule.

**Fail closed**

- A file error stops the server at startup. Unknown fields are errors.
- A token error gives 401.
- The policy drops a rule when a variable has no usable value. A dropped rule grants nothing.
- Values that are not usable: absent, null, a boolean, a float, an object, an empty array, an empty string, or more than 256 values.
- No grants give the filter `false`. The answer is HTTP 200 with an empty result.

**Limits of the format**

No deny rules, no negation, and no iteration through an array of objects. A Keycloak mapper must supply flat values. This is sufficient for a POC, because grants only add access.

## Token validation

The access token in `Authorization` carries the policy claims. Its `aud` claim binds it to this API. The scope never reads `X-ID-Token`.

- **Keys:** `src/prom` runs its own discovery with `PARSEABLE.options.openid()` and `OpenidConfig::connect` (`src/oidc.rs:52`), and reads the public field `jwks` of the `openid::Client`. This needs no edit to `src/oauth/`. The cost is a second discovery and a second JWKS cache, apart from the client of the Parseable login.
- **Signature:** `openid::biscuit` `Compact::new_encoded(token).decode_with_jwks(jwks, Some(RS256))`. The call needs a `kid`, and it refuses `none` and HS256.
- **Claims:** `RegisteredClaims::validate` with `exp`, `iss`, and `aud` required, and a tolerance of 30 seconds. The scope also validates `nbf` and `iat` when they are present. Changed from the draft: `nbf` is not required, because a Keycloak access token has no `nbf`.
- **Issuer:** the `iss` claim must be equal to `P_OIDC_ISSUER`, character for character.
- **Token type:** require `typ == "Bearer"`. A Keycloak access token has it, and a Keycloak ID token has `typ == "ID"`.
- **Key rotation:** on an unknown `kid`, run the discovery again, then try one more time. The scope downloads the keys at most one time in 60 seconds, the first download included. If the first download fails, the scope answers 503 for 60 seconds, until it can try the next download.
- **Not usable:** `Client::validate_token` of `openid`, because it compares `azp` with the client ID of Parseable.

The proof of concept compiled and tested these calls of `openid` 0.18.3 and `biscuit` 0.7.0: `Jws::new_encoded`, `decode_with_jwks`, `payload`, `RegisteredClaims::validate`, `OpenidConfig::connect`, and the field `jwks` of the client. The payload type is `ClaimsSet<Map<String, Value>>`. The policy reads the whole claim set, registered claims included.

Keycloak settings (realm `prom-test` in `tests/prom/keycloak`, tested with Keycloak 26.8.1):

- An audience mapper for the Grafana client.
- A user attribute mapper that adds `active_guild` to the access token only.
- The attribute `active_guild` in the user profile, which only an admin can see or edit. Without this declaration, Keycloak drops the attribute at import.
- A token life of 5 minutes, with a refresh token in Grafana.

## Enforcement and adapter

**`scan`** is the one function that reads metric rows. Its filter is:

```
( metric_name = 'a' AND ( set1 OR set2 ) )  OR  ( metric_name = 'b' AND set3 )  ...
AND request matchers
AND time_unix_nano in the window
AND data_point_value IS NOT NULL
```

**Matcher semantics.** `c` is `coalesce(cast(ident(col), Utf8View), '')`. Use `ident`, because `col("service.name")` reads the dot as a qualifier.

| Operator | Expression |
|---|---|
| `=` | `c = v` |
| `!=` | `c != v` |
| `=~` | `regexp_like(c, '^(?s:v)$')` |
| `!~` | `NOT regexp_like(c, '^(?s:v)$')` |

- `__name__` maps to the column `metric_name`.
- A label that is not a column gives a constant: the result of the matcher on the empty string. This answers the matcher `__ignore_usage__=""` of Drilldown.
- Grants and request matchers use the same function.

**User filters.** A user can add matchers in a query, in a Grafana filter, or in `match[]`. `scan` combines them with the grants through AND. A user filter can thus only make the result smaller. The scope never replaces and never removes a matcher of a grant. Examples with the grant `guild="9001"`:

| Request matcher | Result |
|---|---|
| `env="prod"` | The series of guild 9001 that have `env="prod"` |
| `guild="9002"` | Empty |
| `guild=~".*"` | The series of guild 9001 only |
| `guild!="9001"` | Empty |

**`scan`** has three outputs: the samples (label columns, time, value), the distinct label sets, and the distinct metric descriptions. All three apply the same filter.

**`ParseableSource::select`** (the `SeriesSource` trait of `promql-rs`):

1. Label columns are the stream schema without `OTEL_METRICS_KNOWN_FIELD_LIST` (`src/otel/metrics.rs:42-92`), without `p_*` columns, and without columns that are not scalar. `__name__` comes from `metric_name`.
2. Call `scan` with the matchers and the window of `SelectHints` (`start_ms`, `end_ms`).
3. Run the plan through `crate::query::execute` (`src/query/mod.rs:503`). Give it a wider `TimeRange`, so that `transform` adds the `p_timestamp` filter that prunes files. This path keeps the query timeout and the memory pool of Parseable. The range of `p_timestamp` is the window, 30 seconds earlier at the start and 24 hours later at the end. A sample that arrives more than 24 hours after its own time is not found.
4. Group the rows by label set in Rust, sort each series by time, and keep the last sample of two at one time. Build one `promql_engine::Series` for each label set.
5. Give the series to `MemorySeriesSource` of `promql-rs`, and return its `select`. It cuts the samples into the shape of the engine. It applies the matchers a second time, which can only remove rows.

Changed from the draft: steps 3 to 5 replace a group by `__series_hash_u64` with `array_agg` in DataFusion, and the arrays that the draft built by hand. The reasons: fewer lines, and the adapter uses only `Series::new` and `MemorySeriesSource` of the engine API. The series identity is the label set, which is the fallback that the draft named under "Risks".

All `promql-rs` types stay in `src/prom/source.rs`. The other modules use its own types (`Matcher`, `Grants`, `QueryValue`), so a new `rev` changes one file.

**Limits.** These are start values, kept as constants in one place. The scope returns an error at a limit. It does not cut a result.

| Limit | Value |
|---|---|
| Time window of one selector | 7 days |
| Steps of one range query | 11,000 |
| Series of one selector | 10,000 |
| Samples of one selector | 5,000,000 |
| Queries at the same time | 4 |
| Time for one query | 30 seconds |
| Query text | 8 KiB |
| Values of one policy variable | 256 |
| Delay from a sample to its ingestion | 24 hours |

The constants are in the module `limits` of `src/prom/mod.rs`.

## HTTP surface

The scope is at the root of the server, not below the base path `/api/v1` of Parseable. The Prometheus API is at `/prom/api/v1`, and the data source URL in Grafana is `https://<host>/prom`. Each handler accepts GET, and POST with a form body.

`crate::prom::configure` mounts the scope before the UI service, because the UI service accepts all other paths. `Server::configure_routes` is the only caller, so the scope exists in the mode `all` only.

| Path below `/prom/api/v1` | Implementation |
|---|---|
| `query`, `query_range` | `instant_query_async` and `range_query_async` of the engine, then `series::decode` to JSON |
| `series` | `scan`, then the distinct label sets |
| `labels` | `scan`, then the label columns that have a value |
| `label/{name}/values` | `scan`, then the distinct values of one column |
| `metadata` | Name, type, unit, and description of granted metrics only |
| `status/buildinfo` | Fixed answer of a Prometheus server |
| `rules` | Fixed answer with no groups |
| `query_exemplars` | Fixed error "not supported". Grafana then stops the exemplar calls. |

- The scope sends a request to a handler only after the token is valid. A request without a valid token gets 401, also on the fixed endpoints.
- `labels`, `label/{name}/values`, and `series` read the last 7 days when the request has no `start` and `end`. `metadata` always reads the last 7 days. `series` needs at least one `match[]`.
- `metadata` gives the type `gauge` for an OTel gauge, `counter` for an OTel sum, and `unknown` for all other types.
- Error codes:

  | Status | `errorType` | Cause |
  |---|---|---|
  | 400 | `bad_data` | A request that is not valid |
  | 422 | `execution` | A query that cannot run, or a limit |
  | 503 | `timeout`, `internal` | A timeout, or an identity provider that is not available |
  | 500 | `internal` | All other errors |

- `parse_metric_selector` of the `promql-rs` parser reads each `match[]` value.
- A metric that is not granted and a metric that does not exist give the same empty answer.
- An error answer never contains DataFusion text.
- Each answer has `Cache-Control: no-store`. There is no result cache.

## Code layout

The fork is the branch `fork` of this repository, on the tag `v3.2.9`. [FORK.md](FORK.md) holds the branch layout, the permitted edits to upstream files, and the procedure to rebase on an upstream release.

New files:

- `src/prom/mod.rs`: the options (`PromOptions`), the mount function (`configure`), the limits, and the engine instance. The options and the mount function exist.
- `src/prom/token.rs`: the discovery, the JWKS refresh, and the token validation.
- `src/prom/policy.rs`: the file format, the conditions, and the expansion.
- `src/prom/source.rs`: `scan`, the matcher expressions, and `ParseableSource`.
- `src/prom/api.rs`: the handlers and the JSON conversion.
- `src/prom/testdata`: a test-only RSA key for the token tests.
- `docker-compose-prom-test.yaml` and `tests/prom`: the integration test with Keycloak and Grafana.

Edits to upstream files, about 11 lines:

| File | Change |
|---|---|
| `src/lib.rs` | `pub mod prom;` |
| `src/handlers/http/modal/server.rs` | `.configure(crate::prom::configure)` as the first call on `config` in `configure_routes` |
| `src/cli.rs` | The flattened field `prom: crate::prom::PromOptions` in `Options` |
| `Cargo.toml` | Two `[dependencies.<name>]` tables (`promql-engine`, `promql-parser`) with `git` and `rev`, at the end of the file |

`src/oauth/` gets no edit. A new option goes into `PromOptions`, so `src/cli.rs` gets no further edit.

Existing items to use again: `QUERY_SESSION`, `execute`, `Query`, `TimeRange` (`src/query/mod.rs`), `Options::openid` (`src/cli.rs`), `OpenidConfig::connect` (`src/oidc.rs:52`), `validation::file_path` (`src/option.rs:98`), and `actix_web::middleware::from_fn` (used in `server.rs`).

## Configuration

| Option | Purpose |
|---|---|
| `P_PROMQL_POLICY_PATH` | Path of the policy file. Without it, the server does not mount the scope. |
| `P_PROMQL_STREAM` | Name of the metrics stream |
| `P_PROMQL_AUDIENCE` | Expected `aud`. It must be different from `P_OIDC_CLIENT_ID`. |
| `P_OIDC_ISSUER` (existing) | Discovery, `iss`, and the JWKS |

`PromOptions` in `src/prom/mod.rs` declares the three new options. The server does not mount the scope in multi-tenant mode, and not in the modes `query` and `ingest`.

With a policy path, the server stops at startup in three cases:

- Another option is absent.
- `P_PROMQL_AUDIENCE` is equal to `P_OIDC_CLIENT_ID`.
- The policy file has an error.
 The seam has no other way to report an error, so `configure` logs the error and ends the process.

## Isolation and threats

| Threat | Mitigation |
|---|---|
| A guest uses the token on SQL, Arrow Flight, or live tail | Those paths refuse a JWT today. The scope adds no session and no role. A test proves it. |
| A guest logs in to Parseable through OIDC | The OIDC options also open the login of Parseable. Set no default role. Let only Grafana reach Parseable. |
| A selector without a name, or a regex on `__name__` | The grant filter is part of each `scan`. |
| Label names, label values, and metric names of other series | The label endpoints and `metadata` read through `scan`, never from the schema. |
| Injection through a claim value | The policy replaces variables in parsed values, with an escape. |
| An unsigned token, or a wrong algorithm | RS256 only, key by `kid`. |
| Expensive queries | The limits above, and the linear-time `regex` crate |
| Tokens in logs | Log the `sub` claim and the rule index only. |

## Risks

- **Engine revision.** The fork uses `promql-rs` at `ce7e57edc53008add0fc535bc8f4eea3ad060858` (HEAD on 2026-12-13). It compiles with DataFusion 56.0.0, and `cargo tree -i datafusion` shows one version.
- **`promql-rs` is not mature.** Its first commit is from 2026-08-28. It has no release and is not on crates.io. Its README says: "Neither the engine nor the parser is complete." It passes 790 of 1,056 conformance tests. Its API changes without a compatible alias. The comparison with Prometheus found these gaps of the engine: `topk`, `quantile`, `quantile_over_time`, subqueries, and `scalar()` inside an expression are not implemented. Two series with one label set below an aggregation give a result where Prometheus gives an error. `tests/prom/compare/known-differences.json` holds the current list.
- **Staging race in Parseable.** While Parseable moves new rows to the store, a query can miss them or read them two times. The SQL endpoint of Parseable shows the same race. The adapter keeps one sample for each time of a series. Thus a double read does not change a result, but a missed row does. The race also occurs with S3 storage: a probe saw a SQL count of 0 at the conversion of staging files. The integration test waits until staging is empty.
- **Build.** The parser adds the grmtools crates. The dependency tree must hold only one `datafusion`. An upgrade of DataFusion in one project blocks the fork until the other project follows.
- **Series identity.** One label set can get two hashes, for example with an explicit empty attribute. The adapter groups by label set, so this does not split a series.
- **Names with dots.** Label columns keep dots. For metric names this is not verified. Queries then need the quoted form `{"name"}`.
- **Memory.** The adapter holds all samples of a window in memory, outside the memory pool of Parseable.
- **Drilldown.** Its query for recent metrics uses `unless` with `offset`. No test of the engine covers this combination.
- **Two JWKS caches.** The scope and the Parseable login each hold a discovery result. A key rotation reaches each one separately.
- **Fork upkeep.** Upstream got 90 commits in 30 days. The procedure in [FORK.md](FORK.md) limits the cost of each rebase. The license is AGPL-3.0, so the fork must offer its source to guests.

## Stages

| Stage | Content | Estimate |
|---|---|---|
| 0. Spike | Add the dependencies. Write `select` and `query_range` without a policy. Compare 10 queries with a Prometheus server that has the same data. | 2 days |
| 1. Core | Token validation, policy, `scan` with grants, `query`, `query_range` | 5 days |
| 2. Grafana | Label endpoints, `metadata`, fixed answers, Drilldown | 4 days |
| 3. Proof | Unit tests, limits, the curl tests | 3 days |

The total is 14 work days. The spike passes when all three criteria are true:

1. The dependency tree has one `datafusion`.
2. The 10 results are equal to the results of Prometheus.
3. One hour at a 15-second step takes less than 2 seconds.

A failure of criterion 1 or 2 stops the approach.

Results of 2026-12-13, with `promql-rs` at `ce7e57e` and Prometheus 3.16.0:

1. Met. `cargo tree -i datafusion` shows only 56.0.0.
2. Met for the supported queries. The comparison in `tests/prom/compare` runs 52 queries for the admin and for user A. Each query runs as an instant query and as a range query. 180 answers are equal. 24 answers differ, for 6 queries, and all 6 causes are in the engine. No difference comes from the adapter. For user A, the second Prometheus holds only the series of guild 9001. Thus the comparison also proves that the filtered answers are equal to Prometheus over the granted series.
3. Met. The median of 7 range queries of one hour at a 15-second step is about 0.05 seconds in the debug build of Parseable. In Prometheus, it is about 0.002 seconds. The release image gives 0.011 to 0.016 seconds with local storage, and 0.023 to 0.024 seconds with S3 storage (MinIO). The data is small: 14 series and 3665 samples. Nobody measured a large stream.

## Verification

**Unit tests**

- Expansion: a scalar, an array, each drop case, and claim values such as `.*|x` that must stay literal.
- Filter: no grants give `false`. Two rules for one metric give OR. `{__name__!=""}` gives granted rows only. A label that is not a column. A column with a dot.
- Token: valid, `none`, HS256, expired, wrong `iss`, wrong `aud`, no `kid`, and an unknown `kid` that causes one refresh.

**End-to-end tests with curl.** User A has guild 9001. The data holds `m_ok` for guilds 9001 and 9002, and `m_secret`.

1. `query=m_secret` and `query=nonexistent` give the same empty body.
2. `{__name__=~".+"}` and `count by (__name__) ({__name__!=""})` give only `m_ok` for 9001.
3. `m_ok{guild="9002"}`, `m_ok{guild!="9001"}`, `m_ok or m_secret`, and `absent(m_secret)` show no data of other users. `m_ok{guild=~".*"}` gives only guild 9001.
4. `labels`, `label/__name__/values`, `label/guild/values`, `series`, and `metadata` show no `m_secret` and no `9002`.
5. No token, an expired token, a changed payload, a wrong `aud`, and an ID token give 401.
6. The same token on the SQL query, on a stream endpoint, and on the Flight port gives 401.

**Grafana.** "Save & test" passes. Explore shows a `rate` query. Drilldown lists only granted metrics and their label values.

**Integration test.** `docker compose -f docker-compose-prom-test.yaml up --build --exit-code-from checks` runs Keycloak, Parseable, Grafana, and the script `tests/prom/checks.sh`. The script covers the end-to-end tests above with the data of `tests/prom/README.md`, and the login and the queries through Grafana. A second phase compares 52 queries with Prometheus. The Drilldown UI is not part of it, but its query for recent metrics is.

## Open questions

1. How do the guild values get on the token? The token has `discord_id` today and no guild claim. The POC uses a user attribute that an admin sets by hand.
2. Does upstream plan a PromQL endpoint or a row filter in the open-source build? An answer changes the value of the fork.
