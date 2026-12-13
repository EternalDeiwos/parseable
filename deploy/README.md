# Deploy Parseable with the Prometheus scope

This directory holds the files for one Parseable container on a shared Docker host. The container stores data in S3 and serves the claim-filtered Prometheus API at `/prom/api/v1`. The design of the scope is in [FORK_DESIGN.md](../FORK_DESIGN.md).

| File | Content |
|---|---|
| `compose.yaml` | The service `parseable`: image, limits, hardening, logs |
| `.env.example` | All options of the container, with comments |
| `policy.example.json` | The policy: the guild rule and the admin rule |

## Deploy

You need an S3 bucket, a Keycloak realm (see [Keycloak](#keycloak)), and Docker with the Compose plugin.

1. Copy the three files to an empty directory on the host, for example `/srv/parseable`.
2. Run `cp .env.example .env` and `cp policy.example.json policy.json`.
3. Set each value in `<angle brackets>` in `.env`. Set `PARSEABLE_TAG` to a release tag, for example `fork-v3.2.9.1`.
4. Run `chmod 600 .env`.
5. Run `docker compose up -d`.
6. Run `docker compose logs parseable`. The log must show the address `0.0.0.0:8000` and no error.
7. Run `curl -s http://127.0.0.1:8000/api/v1/liveness`. The answer must be HTTP 200.

To check the Prometheus scope, get an access token of a test user (see [Verify a token](#verify-a-token)), then run:

```
curl -s -H "Authorization: Bearer $TOKEN" \
  --data-urlencode 'query=count by (guild) ({__name__=~".+"})' \
  http://127.0.0.1:8000/prom/api/v1/query
```

A guild user gets series of the guild of the user only. A request without a token gets HTTP 401.

### Grafana on the same host

Grafana reaches Parseable at `http://parseable:8000/prom` when both containers are in one Docker network.

1. Find the network of Grafana with `docker network ls`.
2. In `compose.yaml`, remove the `#` from the line `networks: [default, grafana]` and from the block `networks:` at the end.
3. Set `name` in that block to the network of Grafana.
4. Run `docker compose up -d`.

### Resource limits

`compose.yaml` limits the container to 1 GiB of memory and one CPU. Measured on 2026-12-13 with the release image and the settings of `.env.example`:

| State | Memory | CPU |
|---|---|---|
| Idle, after start | 18 MiB | 0 % |
| Integration test (14 series, about 200 queries in sequence) | 31 MiB at most | 49 % of one CPU at most |
| The same test with the default settings | 115 MiB at most | 67 % of one CPU at most |

The test data is small. A PromQL selector reads up to 5,000,000 samples into memory, outside the memory pool of DataFusion, so a large query needs much more memory. The limit of 1 GiB stops such a query: the kernel ends the process, and Docker starts it again. Raise the limit if your queries need more.

### Hardening

- The root file system is read-only. Parseable writes only to the staging volume and to `/tmp`, a tmpfs of 256 MiB.
- The container drops all capabilities and cannot gain privileges. The process runs as root in the container, as the upstream image does.
- The port is bound to 127.0.0.1. Other hosts reach Parseable only through a reverse proxy or a Docker network.
- The image is distroless: no shell, no `curl`, and the binary has no health subcommand. Thus the container has no health check. `restart: unless-stopped` starts the process again when it stops.

## Keycloak

These steps add the claims of the scope to an existing realm in Keycloak 26. Each step names the menus of the admin console. The test realm `tests/prom/keycloak/prom-test-realm.json` holds the same configuration. The column "Status" says what the integration test proves. "Derived" means that the step comes from the test realm, and nobody did it by hand in the console.

| Step | Status |
|---|---|
| 1. Client for Grafana | Result proved, console steps derived |
| 2. Audience mapper | Result proved, console steps derived |
| 3. User attribute `active_guild` | Result proved (a user cannot change it), console steps derived |
| 4. User attribute mapper | Result proved, console steps derived |
| 5. Realm role and `roles` scope | Result proved, console steps derived |
| 6. Client for Parseable | Result proved, console steps derived |
| 7. Token lifetime | Derived |
| 8. Verify a token | Derived |

### 1. Client for Grafana

Use the existing client of Grafana, or make one:

1. Go to **Clients** > **Create client**.
2. Set **Client type** to OpenID Connect and **Client ID** to `grafana`. Click **Next**.
3. Set **Client authentication** to On. In **Authentication flow**, keep **Standard flow** on. Click **Next**.
4. Set **Valid redirect URIs** to `https://<grafana host>/login/generic_oauth` and **Web origins** to `https://<grafana host>`. Click **Save**.
5. Copy the secret from the tab **Credentials**.

### 2. Audience mapper

The access token must have the value of `P_PROMQL_AUDIENCE` in `aud`.

1. Go to **Clients** > `grafana` > tab **Client scopes** > `grafana-dedicated`.
2. Click **Configure a new mapper** (or **Add mapper** > **By configuration**), then **Audience**.
3. Set **Name** to `parseable-prom-audience` and **Included Custom Audience** to the value of `P_PROMQL_AUDIENCE`, for example `parseable-prom`.
4. Set **Add to access token** to On and **Add to ID token** to Off. Click **Save**.

### 3. User attribute `active_guild`

1. Go to **Realm settings** > tab **User profile** > **Create attribute**.
2. Set **Attribute [Name]** to `active_guild` and **Display name** to `Active guild`. Keep **Multivalued** off and **Required field** off.
3. In **Permission**, set **Who can edit** to Admin only. Set **Who can view** to Admin, and add User only if users may see their guild.
4. Optional: add the validator **pattern** with `^[0-9]{17,20}$`, so that a value is a Discord snowflake.
5. Click **Create**.
6. For each user, go to **Users** > the user > tab **Details**, and set **Active guild** to the guild ID as text.

Without the declaration in the user profile, Keycloak 26 does not keep the attribute. The test proves that the account API refuses a change of `active_guild` by the user (`error-user-attribute-read-only`).

### 4. User attribute mapper

1. Go to **Clients** > `grafana` > tab **Client scopes** > `grafana-dedicated` > **Add mapper** > **By configuration** > **User Attribute**.
2. Set **Name**, **User Attribute**, and **Token Claim Name** to `active_guild`.
3. Set **Claim JSON Type** to String.
4. Set **Add to access token** to On. Set **Add to ID token**, **Add to userinfo**, **Multivalued**, and **Aggregate attribute values** to Off. Click **Save**.

### 5. Realm role `metrics-admin` and the scope `roles`

The admin rule of the policy needs the role in `realm_access.roles` of the access token.

1. Go to **Realm roles** > **Create role**. Set **Role name** to `metrics-admin`. Click **Save**.
2. For each admin, go to **Users** > the user > tab **Role mapping** > **Assign role**, select **Filter by realm roles**, and assign `metrics-admin`.
3. Go to **Clients** > `grafana` > tab **Client scopes**. Make sure that `roles` is in the list with the type Default. Add it with **Add client scope** if it is not there.

A client that a realm import makes without `defaultClientScopes` gets no `roles` scope. The test realm lists the scopes for this reason.

### 6. Client for Parseable

`P_OIDC_CLIENT_ID` and `P_OIDC_CLIENT_SECRET` name a client. The scope uses only the issuer of the realm. The same options also enable the OIDC login to the Parseable UI.

1. Go to **Clients** > **Create client**, with **Client ID** `parseable` and **Client authentication** On.
2. If users must log in to the Parseable UI, keep **Standard flow** on, and set **Valid redirect URIs** to `<P_ORIGIN_URI>/api/v1/o/code`.
3. If nobody logs in to the Parseable UI with Keycloak, set **Standard flow** to Off. Parseable still starts, because it only reads the discovery document of the issuer.
4. Copy the secret from the tab **Credentials** to `P_OIDC_CLIENT_SECRET`.

### 7. Token lifetime

Go to **Realm settings** > tab **Tokens**, and set **Access Token Lifespan** to 5 minutes. Grafana gets a new access token with the refresh token (`use_refresh_token = true`). A short lifetime limits the time that a removed grant still works, because the scope does not check revocation.

### 8. Verify a token

Go to **Clients** > `grafana` > tab **Client scopes** > tab **Evaluate**, select a user, and click **Generated access token**. The token must have these claims:

| Claim | Value |
|---|---|
| `iss` | Equal to `P_OIDC_ISSUER`, character for character |
| `aud` | Contains the value of `P_PROMQL_AUDIENCE` |
| `exp` | Present |
| `typ` | `Bearer` |
| `active_guild` | The guild ID as a JSON string, for a guild user |
| `realm_access.roles` | Contains `metrics-admin`, for an admin |

To decode a token on the command line, run `cut -d. -f2 <<<"$TOKEN" | tr '_-' '/+' | base64 -d 2>/dev/null | jq .`. Do not decode a token with a JSON tool that converts large numbers to floats.

## Grafana

Set the generic OAuth login of Grafana to the realm (environment variables, or the same keys in `grafana.ini`):

| Setting | Value |
|---|---|
| `GF_SERVER_ROOT_URL` | The public URL of Grafana |
| `GF_AUTH_GENERIC_OAUTH_ENABLED` | `true` |
| `GF_AUTH_GENERIC_OAUTH_CLIENT_ID` | `grafana` |
| `GF_AUTH_GENERIC_OAUTH_CLIENT_SECRET` | The secret of step 1 |
| `GF_AUTH_GENERIC_OAUTH_SCOPES` | `openid profile email` |
| `GF_AUTH_GENERIC_OAUTH_AUTH_URL` | `<issuer>/protocol/openid-connect/auth` |
| `GF_AUTH_GENERIC_OAUTH_TOKEN_URL` | `<issuer>/protocol/openid-connect/token` |
| `GF_AUTH_GENERIC_OAUTH_API_URL` | `<issuer>/protocol/openid-connect/userinfo` |
| `GF_AUTH_GENERIC_OAUTH_USE_REFRESH_TOKEN` | `true` |

Add a data source of the type Prometheus:

1. Set **Prometheus server URL** to `http://parseable:8000/prom` (or the URL of your reverse proxy, ending in `/prom`).
2. In **Authentication**, select **Forward OAuth Identity**. Set no basic authentication.
3. Click **Save & test**.

A user who logs in to Grafana with a password, not with Keycloak, has no token to forward, and the scope answers 401.

## Security notes

- The `P_OIDC_*` options also enable the OIDC login of the Parseable UI. A user who logs in gets the Parseable roles whose names are equal to the groups in the `groups` claim of the user. If no group matches, the user gets the default role. An admin sets the default role through the Parseable API (`PUT /api/v1/role/default`). No environment option sets it. Set no default role. Also set no Parseable role whose name is equal to a Keycloak group, unless that group must have the role.
- The scope is only as safe as the attribute `active_guild` and the role `metrics-admin`. Only an admin of the realm must be able to change them.
- Do not expose port 8000 to the internet directly. Put a reverse proxy with TLS in front, or let only Grafana reach Parseable.
- An allow-all rule (`{__name__=~'.+'}`) must have a `when` condition on a protected claim, such as the role. With an empty `when`, it opens all data to each valid token. The server logs a warning for such a rule at startup.
- Producers must send the attribute `guild` as a string (or as an OTLP integer). A double attribute cannot hold a Discord snowflake exactly. See "Large integer IDs" in [FORK_DESIGN.md](../FORK_DESIGN.md).

## Operations

### Upgrade and roll back

1. Set `PARSEABLE_TAG` in `.env` to the new tag.
2. Run `docker compose pull` and `docker compose up -d`.

To roll back, set the old tag and run the same commands. The data stays in S3 and in the staging volume. Read the release notes of upstream before an upgrade across a Parseable version, because a new version can migrate the metadata in the bucket.

### Logs

`docker compose logs parseable` shows the log. Docker keeps at most three files of 10 MB. Set `RUST_LOG=warn,parseable::prom=debug` in `.env` to see one line for each request of the scope. That line holds the `sub` claim and the indexes of the rules that applied, never the token.

### Startup failures

With `P_PROMQL_POLICY_PATH` set, the process stops at startup and logs `prom: the Prometheus scope cannot start` in these cases:

- `P_PROMQL_STREAM`, `P_PROMQL_AUDIENCE`, or one of the `P_OIDC_*` options is absent.
- `P_PROMQL_AUDIENCE` is equal to `P_OIDC_CLIENT_ID`.
- The policy file has an error, for example an unknown field or a regex that does not compile.

Without `P_PROMQL_POLICY_PATH`, the server starts without the scope.

### Limits

- The engine does not support `topk`, `quantile`, `quantile_over_time`, subqueries, and `scalar()` inside an expression. A query with one of these gets an error. The current list is in `tests/prom/compare/known-differences.json`.
- A sample that arrives more than 24 hours after its own time is not found.
- A query can miss rows while Parseable moves them from staging to S3. This race is in Parseable and is an open item.

## Make a release

1. Choose a tag: `fork-v<upstream version>.<fork number>`, for example `fork-v3.2.9.1`.
2. Create and push the tag on the branch `fork`:

   ```
   git tag -a fork-v3.2.9.1 -m "fork-v3.2.9.1" fork
   git push origin fork-v3.2.9.1
   ```

3. The workflow `.github/workflows/fork-image.yaml` runs. It runs the unit tests, clippy, and the integration test. Then it builds the image from the upstream `Dockerfile` and pushes it as `ghcr.io/eternaldeiwos/parseable:fork-v3.2.9.1` and as `ghcr.io/eternaldeiwos/parseable:<commit SHA>`. It pushes no `latest` tag.
4. The image appears under **Packages** of the repository owner on GitHub.

A tag `v*` starts the upstream release workflow, so never push such a tag.

The first push creates the package as private. To make it public:

1. Open the package on GitHub, and click **Package settings**.
2. In **Danger Zone**, click **Change visibility**, select **Public**, type the package name, and confirm.

A public package cannot become private again. GitHub documents these steps in "Configuring a package's access control and visibility" (read on 2026-12-13).

To build an image without a push, start the workflow by hand (**Actions** > **fork-image** > **Run workflow**).
