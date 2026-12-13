# Integration test of the Prometheus scope

This test proves the main rule of the scope `/prom/api/v1` from end to end. A PromQL request returns only the series whose label `guild` is equal to the claim `active_guild` on the access token of the user.

## Run the test

```
docker compose -f docker-compose-prom-test.yaml up --build --exit-code-from checks
docker compose -f docker-compose-prom-test.yaml down -v
```

Run both commands from the root of the repository. The first command exits with the exit code of the checks: 0 when all checks pass. The first build compiles Parseable in debug mode and takes about 10 minutes. Later builds use the Cargo cache of BuildKit and compile only the changed crates.

The output of the service `checks` has one line for each check, `PASS` or `FAIL`, and the last line `RESULT: PASS` or `RESULT: FAIL`. To see only these lines, add `--attach checks` to the first command.

## Services

| Service | Image | Purpose |
|---|---|---|
| `keycloak` | `quay.io/keycloak/keycloak:26.8.1` | The identity provider, with the realm `prom-test` |
| `parseable` | Built from this tree (`tests/prom/Dockerfile`, target `parseable`) | Parseable in the mode `local-store`, with the Prometheus scope |
| `grafana` | `grafana/grafana:13.2.7` | OAuth login with Keycloak, and a Prometheus data source with "Forward OAuth Identity" |
| `checks` | Built from `tests/prom/Dockerfile`, target `checks` | Runs `checks.sh` with `curl` and `jq` |

No service publishes a port to the host. All addresses are names in the Compose network, for example `http://keycloak:8080`. Keycloak uses the same name as its issuer (`KC_HOSTNAME`), so the tokens of Grafana and of the checks have the same `iss`.

## Files

| File | Content |
|---|---|
| `keycloak/prom-test-realm.json` | The realm: the user profile, the clients, and the users |
| `grafana/datasources/parseable.yaml` | The data source `parseable-prom` at `http://parseable:8000/prom` |
| `policy.json` | The policy of the scope: the guild rule `{guild='${/active_guild}'}`, and the admin rule `{__name__=~'.+'}` for the realm role `metrics-admin` |
| `checks.sh` | The data, the requests, and the checks |
| `Dockerfile` | The images of Parseable and of the checks |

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
| `alice` (user A) | `test` | `9001` | `default-roles-prom-test` |
| `bob` (user B) | `test` | `9002` | `default-roles-prom-test` |
| `carol` (user C) | `test` | none | `default-roles-prom-test` |
| `dana` (user D) | `test` | none | `default-roles-prom-test`, `metrics-admin` |

The admin of Keycloak is `admin` with the password `admin`.

## Data

`checks.sh` captures the time one time, then sends OTLP JSON to `POST /v1/metrics` with the header `X-P-Stream: prom_metrics`. All sample times are relative to the captured time: 10 minutes, 5 minutes, and 1 minute before it.

| Metric | Type | Series and value at the last sample |
|---|---|---|
| `guild_items` | gauge | `guild=9001,host=a` 10, `guild=9001,host=b` 5, `guild=9002,host=a` 20, `guild=9002,host=b` 7, `host=a` (no guild) 1000 |
| `guild_uploads_total` | sum | `guild=9001` 3, `guild=9002` 30, no guild 300 |

The resource attribute `service.name` makes Parseable add the labels `job` and `instance`, and the series `target_info`, which has no guild. A sum over the series of guild 9001 is 15 items and 3 uploads. A leak of another series into an aggregate changes these numbers.

## Checks

1. Direct path: `query` and `query_range` for users A and B return series of their own guild only, and the results are different.
2. User A cannot widen the grant with `{guild="9002"}`, `{guild=~".*"}`, `{guild!="9001"}`, `{__name__=~".+"}`, `count by (guild) (...)`, `or`, `sum`, and `count`.
3. User C gets HTTP 200 with an empty result. No token, Parseable basic credentials, a changed payload, a wrong audience, an ID token, and an expired token give 401.
4. `labels`, `label/guild/values`, `label/__name__/values`, `series`, and `metadata` for user A show no other guild and no metric without a grant.
5. The same token on the SQL query endpoint and on the stream list of Parseable gives 401.
6. Users A and B log in to Grafana through Keycloak, with a cookie jar that follows the redirects and posts the login form. The health check of the data source passes. `/api/ds/query` and the data source proxy return series of the guild of the user only.

7. Admin override: user D reads all series, through the scope and through Grafana. `sum(guild_items)` is 1042, `count({__name__=~".+"})` is 9, and `label/guild/values` has both guilds. The token of user A has realm roles but not `metrics-admin`, and user A still counts 3 series. The account API of Keycloak refuses a change of `active_guild` by user A.

Sections 1 to 6 run with the admin rule in the policy. Thus they also prove that the admin rule does not leak to users A, B, and C.

## Add a check

1. Add the data to the `jq` program that writes `metrics.json`, if the check needs new data. Use times relative to `NOW`.
2. Add the request and the check with the function `check`, in the section of the same subject. `check` takes a description and a command. It prints `PASS` when the command succeeds, and else `FAIL` with the start of the response body.
3. Run the test, and make sure that the new check fails when its condition is false.

To run the checks again without a new build, run `docker compose -f docker-compose-prom-test.yaml run --rm checks` while the other services run.
