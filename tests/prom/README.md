# Integration test of the Prometheus scope

This test proves the main rule of the scope `/prom/api/v1` from end to end. A PromQL request returns only the series whose label `guild` is equal to the claim `active_guild` on the access token of the user. A second phase compares the answers of the scope with the answers of Prometheus for the same data.

## Run the test

```
docker compose -f docker-compose-prom-test.yaml up --build --exit-code-from checks
docker compose -f docker-compose-prom-test.yaml down -v
```

Run both commands from the root of the repository. The first command exits with the exit code of the checks: 0 when all checks pass. The first build compiles Parseable in debug mode and takes about 10 minutes. Later builds use the Cargo cache of BuildKit and compile only the changed crates.

The output of the service `checks` has one line for each check, `PASS` or `FAIL`. The comparison adds one line for each query, mode, and user, then the lines `DATA`, `TIMING`, and `COMPARE`. The last line is `RESULT: PASS` or `RESULT: FAIL`. To see only these lines, add `--attach checks` to the first command.

To use the scope by hand from a remote browser, see [live/README.md](live/README.md). The live stack uses the same compose file and realm.

## Variants

Two overrides change Parseable. Add one or both after the test compose file:

| Variant | Command |
|---|---|
| Release image | `docker compose -f docker-compose-prom-test.yaml -f tests/prom/release/compose.yaml up --build --exit-code-from checks` |
| S3 mode | `docker compose -f docker-compose-prom-test.yaml -f tests/prom/s3/compose.yaml up --build --exit-code-from checks` |
| Both | `docker compose -f docker-compose-prom-test.yaml -f tests/prom/s3/compose.yaml -f tests/prom/release/compose.yaml up --build --exit-code-from checks` |

Stop each variant with `down -v` and the same files.

### Release image

`tests/prom/release/compose.yaml` runs the image in `PARSEABLE_IMAGE` instead of the debug build. The default is `parseable-fork:release-local`, which `docker build -f Dockerfile -t parseable-fork:release-local .` makes from the upstream `Dockerfile`. The release image is distroless and has no `curl`, so Parseable has no health check in this variant. The other services wait until Parseable starts, and `checks.sh` polls its liveness endpoint.

### S3 mode

`tests/prom/s3/compose.yaml` adds MinIO and starts Parseable in the mode `s3-store`, with the bucket `parseable`. Its project name is `parseable-prom-s3`. MinIO no longer publishes images, so the override uses the MinIO image of the upstream test compose files, pinned by digest.

## Services

| Service | Image | Purpose |
|---|---|---|
| `keycloak` | `quay.io/keycloak/keycloak:26.8.1` | The identity provider, with the realm `prom-test` |
| `parseable` | Built from this tree (`tests/prom/Dockerfile`, target `parseable`) | Parseable in the mode `local-store`, with the Prometheus scope |
| `grafana` | `grafana/grafana:13.2.7` | OAuth login with Keycloak, and a Prometheus data source with "Forward OAuth Identity" |
| `compare-data` | Built from `tests/prom/Dockerfile`, target `checks` | Runs `compare/generate.py` one time, then stays up |
| `prometheus` | `prom/prometheus:v3.16.0` | Prometheus with all comparison series |
| `prometheus-guild` | `prom/prometheus:v3.16.0` | Prometheus with only the comparison series of guild A |
| `checks` | Built from `tests/prom/Dockerfile`, target `checks` | Runs `checks.sh` with `curl` and `jq`, then `compare/compare.py` |

No service publishes a port to the host. All addresses are names in the Compose network, for example `http://keycloak:8080`. Keycloak uses the same name as its issuer (`KC_HOSTNAME`), so the tokens of Grafana and of the checks have the same `iss`.

## Files

| File | Content |
|---|---|
| `keycloak/prom-test-realm.json` | The realm: the user profile, the clients, and the users |
| `grafana/datasources/parseable.yaml` | The data source `parseable-prom` at `http://parseable:8000/prom` |
| `policy.json` | The policy of the scope: the guild rule `{guild='${/active_guild}'}`, and the admin rule `{__name__=~'.+'}` for the realm role `metrics-admin` |
| `checks.sh` | The data, the requests, and the checks |
| `Dockerfile` | The images of Parseable and of the checks |
| `compare/generate.py` | The generator of the comparison data |
| `compare/compare.py` | The comparison with Prometheus |
| `compare/queries.txt` | The queries of the comparison, one on each line |
| `compare/known-differences.json` | The known differences between the scope and Prometheus |
| `compare/prometheus.yml` | The configuration of both Prometheus servers: no scrape |

### Realm `prom-test`

The user profile declares the attribute `active_guild`. Only an admin can see or change it. Without this declaration, Keycloak 26 drops the attribute at import. A check proves that the account API of Keycloak refuses a change of `active_guild` by the user. The account API has no function to add a realm role, so the check covers the attribute only.

The realm defines the realm role `metrics-admin`. The clients `grafana`, `prom-expiry`, and `other` list their default client scopes explicitly. Without the scope `roles`, an imported client gets no `realm_access` claim. With it, the roles are at `/realm_access/roles` in the access token.

| Client | Secret | Use |
|---|---|---|
| `parseable` | `parseable-secret` | The login client of Parseable (`P_OIDC_CLIENT_ID`) |
| `grafana` | `grafana-secret` | Grafana, and the tokens of the checks. Its access token has the audience `parseable-prom` and the claim `active_guild`. |
| `prom-expiry` | `prom-expiry-secret` | As `grafana`, but the token life is 5 seconds |
| `other` | `other-secret` | The claim `active_guild` with the audience `other-api` instead of `parseable-prom` |

| User | Password | `active_guild` | Realm roles |
|---|---|---|---|
| `alice` (user A) | `test` | guild A | `default-roles-prom-test` |
| `bob` (user B) | `test` | guild B | `default-roles-prom-test` |
| `carol` (user C) | `test` | none | `default-roles-prom-test` |
| `dana` (user D) | `test` | none | `default-roles-prom-test`, `metrics-admin` |
| `erin` | `test` | `1234567890123456790` | `default-roles-prom-test` |

The admin of Keycloak is `admin` with the password `admin`.

## Data

The guild IDs are Discord snowflakes: unsigned 64-bit integers, sent as string attributes. The two IDs differ only in the last digit, and both are above 2^53. A conversion to a float anywhere makes them equal, and then the checks fail.

| Name | Guild ID |
|---|---|
| Guild A | `1234567890123456788` |
| Guild B | `1234567890123456789` |


`checks.sh` captures the time one time, then sends OTLP JSON to `POST /v1/metrics` with the header `X-P-Stream: prom_metrics`. All sample times are relative to the captured time: 10 minutes, 5 minutes, and 1 minute before it.

| Metric | Type | Series and value at the last sample |
|---|---|---|
| `guild_items` | gauge | `guild=A,host=a` 10, `guild=A,host=b` 5, `guild=B,host=a` 20, `guild=B,host=b` 7, `host=a` (no guild) 1000 |
| `guild_uploads_total` | sum | `guild=A` 3, `guild=B` 30, no guild 300 |

The resource attribute `service.name` makes Parseable add the labels `job` and `instance`, and the series `target_info`, which has no guild. A sum over the series of guild A is 15 items and 3 uploads. A leak of another series into an aggregate changes these numbers.

## Checks

1. Direct path: `query` and `query_range` for users A and B return series of their own guild only, and the results are different.
2. User A cannot widen the grant with `{guild="<B>"}`, `{guild=~".*"}`, `{guild!="<A>"}`, `{__name__=~".+"}`, `count by (guild) (...)`, `or`, `sum`, and `count`.
3. User C gets HTTP 200 with an empty result. No token, Parseable basic credentials, a changed payload, a wrong audience, an ID token, and an expired token give 401.
4. `labels`, `label/guild/values`, `label/__name__/values`, `series`, and `metadata` for user A show no other guild and no metric without a grant.
5. The same token on the SQL query endpoint and on the stream list of Parseable gives 401.
6. Users A and B log in to Grafana through Keycloak, with a cookie jar that follows the redirects and posts the login form. The health check of the data source passes. `/api/ds/query` and the data source proxy return series of the guild of the user only.

7. Admin override: user D reads all series, through the scope and through Grafana. `sum(guild_items)` is 1042, `count({__name__=~".+"})` is 9, and `label/guild/values` has both guilds. The token of user A has realm roles but not `metrics-admin`, and user A still counts 3 series. The account API of Keycloak refuses a change of `active_guild` by user A.

8. Comparison with Prometheus. See the next section.

Sections 1 to 6 run with the admin rule in the policy. Thus they also prove that the admin rule does not leak to users A, B, and C.

Parseable moves new rows from staging to the store at the next minute and at the next upload. A query during that move can miss the rows or read them two times. This is a race in Parseable: the SQL endpoint shows it too. Thus both phases wait after their ingest until the staging directory of the stream holds no data file. The service `checks` reads that directory through the volume `parseable-staging`.

## Comparison with Prometheus

The comparison runs after the checks above, because its series change their expected numbers. Its metrics have the prefix `cmp_`, and its queries select only `cmp_` metrics.

### Data

`compare/generate.py` writes all comparison data from one model, with times relative to one captured end time. The data is 75 minutes of samples at a 15-second interval, 14 series and 3665 samples:

| Metric | Series | Content |
|---|---|---|
| `cmp_requests_total` | `guild` A and B, `route` `/a` and `/b`, and one series without guild | A counter. Two series reset in the middle. |
| `cmp_temperature` | `guild` A and B, `zone` `x` and `y`, and one series without guild | A gauge with decimals |
| `cmp_queue_depth` | `guild` A and B | A gauge. The series of guild B stops 25 minutes before the end. |
| `cmp_late_gauge` | `guild` A and B | A gauge that starts 20 minutes before the end |

The sample times of a series have an offset of 0, 250, 500, or 750 ms. These offsets are exact in binary, so both servers store the same milliseconds.

The generator writes three forms of the same model:

- `all.om`: OpenMetrics text. `promtool tsdb create-blocks-from openmetrics` makes blocks from it before Prometheus starts.
- `guild-a.om`: only the series of guild A, for the second Prometheus.
- `otlp-NNN.json`: OTLP JSON, which `compare.py` sends to `POST /v1/metrics` of Parseable.

Both sides get the same names and labels: the OTLP data has no resource attributes, so Parseable adds no `job`, `instance`, or `target_info`. promtool adds no label. The comparison normalizes nothing except the order of the series in a result.

### Comparisons

`compare.py` runs each query two times: as an instant query at the end of the data, and as a range query. The range query covers the last hour at a 15-second step. It compares two pairs:

| Name | Parseable | Prometheus |
|---|---|---|
| `admin` | Token of user D (allow-all) | `prometheus`, all series |
| `user_a` | Token of user A (guild A) | `prometheus-guild`, only the series of guild A |

Two answers are equal when they have the same status, the same result type, the same label sets, and the same timestamps. Values are equal within a relative tolerance of 1e-9 (`REL_TOL` in `compare.py`). NaN is equal to NaN. When both servers refuse a query, the answers are equal. The summary line counts the equal answers that are empty on both sides, and the answers that both servers refuse.

### Known differences

`compare/known-differences.json` lists each difference that the comparison expects. An entry has `query`, `kind`, `cause`, and optionally `mode` (`instant`, `range`, or `both`) and `user` (`admin`, `user_a`, or `both`). The kinds are `unsupported`, `error`, `different type`, `different labels`, and `different values`.

The run fails in three cases:

- `UNEXPECTED`: a difference that the list does not have, or that has another kind.
- `FIXED`: a listed difference that does not occur.
- `UNUSED`: a listed query that is not in `queries.txt`.

### Add a query

1. Add one line to `compare/queries.txt`. Select only `cmp_` metrics. Add `instant: ` or `range: ` at the start of the line to run one mode only.
2. Run the test.
3. If the line shows `UNEXPECTED`, find the cause. If the cause is in the engine, add an entry to `compare/known-differences.json`. If the cause is in `src/prom/source.rs`, fix the adapter.

### Update the list after a new `rev` of promql-rs

1. Run the test.
2. Remove each entry that shows `FIXED`.
3. Add an entry for each `UNEXPECTED` line that comes from the engine.

### Timing

The line `TIMING` gives the median of 7 range queries of one hour at a 15-second step, `sum by (guild) (rate(cmp_requests_total[5m]))`, on each server. The Parseable image is a debug build. The test does not fail on time.

## Add a check

1. Add the data to the `jq` program that writes `metrics.json`, if the check needs new data. Use times relative to `NOW`.
2. Add the request and the check with the function `check`, in the section of the same subject. `check` takes a description and a command. It prints `PASS` when the command succeeds, and else `FAIL` with the start of the response body.
3. Run the test, and make sure that the new check fails when its condition is false.

To run the checks again without a new build, run `docker compose -f docker-compose-prom-test.yaml run --rm checks` while the other services run.
