# POC design: a claim-filtered Prometheus query scope in a Parseable fork

Status: draft of 2026-12-13. Exploration only. The seam to upstream exists (see [FORK.md](FORK.md)). No other POC code exists.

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
- `allow` is a list of PromQL vector selectors. Each selector has a literal metric name. A matcher value can hold one variable `${P}`.
- Two rules for one metric are alternatives (OR). There is no deny rule, so the order of rules has no effect.
- The parser of `promql-rs` reads each selector at startup. The policy replaces a variable in the parsed value, never in the selector text.

**Expansion of a variable**

A string gives one value. An integer gives its decimal text. An array gives its elements.

| Operator | One value | Many values |
|---|---|---|
| `=` | `l="v"` | `l=~"(?:a\|b)"`, each element escaped |
| `!=` | `l!="v"` | `l!~"(?:a\|b)"`, each element escaped |
| `=~`, `!~` | the variable becomes `(?:v)`, escaped | the variable becomes `(?:a\|b)`, each element escaped |

`regex::escape` does the escape.

**Fail closed**

- A file error stops the server at startup. Unknown fields are errors.
- A token error gives 401.
- The policy drops a rule when a variable has no usable value. A dropped rule grants nothing.
- Values that are not usable: absent, null, a boolean, a float, an object, an empty array, an empty string, or more than 256 values.
- No grants give the filter `false`. The answer is HTTP 200 with an empty result.

**Limits of the format**

No deny rules, no negation, no patterns for metric names, and no iteration through an array of objects. A Keycloak mapper must supply flat values. This is sufficient for a POC, because grants only add access.

## Token validation

The access token in `Authorization` carries the policy claims. Its `aud` claim binds it to this API. The scope never reads `X-ID-Token`.

- **Keys:** `src/prom` runs its own discovery with `PARSEABLE.options.openid()` and `OpenidConfig::connect` (`src/oidc.rs:52`), and reads the public field `jwks` of the `openid::Client`. This needs no edit to `src/oauth/`. The cost is a second discovery and a second JWKS cache, apart from the client of the Parseable login.
- **Signature:** `openid::biscuit` `Compact::new_encoded(token).decode_with_jwks(jwks, Some(RS256))`. The call needs a `kid`, and it refuses `none` and HS256.
- **Claims:** `RegisteredClaims::validate` with `exp`, `nbf`, `iss`, and `aud` required, and a tolerance of 30 seconds.
- **Token type:** require `typ == "Bearer"`. Not verified for Keycloak.
- **Key rotation:** on an unknown `kid`, run the discovery again, at most one time in 60 seconds, then try one more time.
- **Not usable:** `Client::validate_token` of `openid`, because it compares `azp` with the client ID of Parseable.

These calls come from a read of the crate sources and of docs.rs for `openid` 0.18.3. Nobody compiled them. The spike must compile this path.

Keycloak settings, not verified:

- An audience mapper for the Grafana client.
- User attribute mappers that add claims to the access token.
- Attributes that only an admin can edit.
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

**`ParseableSource::select`** (the `SeriesSource` trait of `promql-rs`):

1. Label columns are the stream schema without `OTEL_METRICS_KNOWN_FIELD_LIST` (`src/otel/metrics.rs:42-92`), without `p_*` columns, and without columns that are not scalar. `__name__` comes from `metric_name`.
2. Call `scan` with the matchers and the window of `SelectHints` (`start_ms`, `end_ms`).
3. Group by `__series_hash_u64` and the label columns. Aggregate with `array_agg(named_struct(timestamp, value))`, ordered by timestamp. One row is then one series.
4. Run the plan through `crate::query::execute` (`src/query/mod.rs:503`). Give it a wider `TimeRange`, so that `transform` adds the `p_timestamp` filter that prunes files. This path keeps the query timeout and the memory pool of Parseable.
5. Build arrays without nulls, as the test source `SlicedRawSource` of `promql-rs` does: one block, an absent label as `""`. Then call `series::drop_unused_labels` and return `MemorySourceConfig::try_new_exec`.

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

Edits to upstream files, about 11 lines:

| File | Change |
|---|---|
| `src/lib.rs` | `pub mod prom;` |
| `src/handlers/http/modal/server.rs` | `.configure(crate::prom::configure)` as the first call on `config` in `configure_routes` |
| `src/cli.rs` | The flattened field `prom: crate::prom::PromOptions` in `Options` |
| `Cargo.toml` | Two `[dependencies.<name>]` tables with `git` and `rev`, at the end of the file |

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

- **`promql-rs` is not mature.** Its first commit is from 2026-08-28. It has no release and is not on crates.io. Its README says: "Neither the engine nor the parser is complete." It passes 790 of 1,056 conformance tests. Its API changes without a compatible alias.
- **Build.** The parser adds the grmtools crates. The dependency tree must hold only one `datafusion`. An upgrade of DataFusion in one project blocks the fork until the other project follows.
- **Series identity.** One label set can get two hashes, for example with an explicit empty attribute. The fallback is to group by labels only.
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

## Open questions

1. How do the guild values get on the token? The token has `discord_id` today and no guild claim. The POC uses a user attribute that an admin sets by hand.
2. Does upstream plan a PromQL endpoint or a row filter in the open-source build? An answer changes the value of the fork.
