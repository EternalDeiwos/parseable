# Live stack of the Prometheus scope

The live stack runs Keycloak, Parseable, Grafana, and a feeder of live metrics. Use it by hand, from a browser on another machine, through an SSH tunnel.

## Start and stop

Run these commands from the root of the repository on the host:

```
docker compose -f docker-compose-prom-test.yaml -f tests/prom/live/compose.yaml up -d --build --wait keycloak parseable grafana feeder
docker compose -p parseable-prom-live down -v
```

The project name is `parseable-prom-live`. The automated test uses the project `parseable-prom-test`, so the two stacks do not collide.

## Connect

1. On the machine with the browser, open the tunnel:

   ```
   ssh -N -L 23000:127.0.0.1:23000 -L 28080:127.0.0.1:28080 <user>@<host>
   ```

2. Open `http://localhost:23000` and click "Sign in with Keycloak".
3. In Explore or in Drilldown, select the data source "Parseable".

The host binds both ports to 127.0.0.1 only. The local ports of the tunnel must be the same numbers, because the URLs of the OAuth flow contain them. You need no change to a hosts file.

| Port | Service |
|---|---|
| 23000 | Grafana |
| 28080 | Keycloak (the admin console is at `/admin`, user `admin`, password `admin`) |

## Users

The password of each user is `test`.

| User | Grants | Sees |
|---|---|---|
| `alice` | `active_guild` = `1234567890123456788` | The series of that guild |
| `bob` | `active_guild` = `1234567890123456789` | The series of that guild |
| `erin` | `active_guild` = `1234567890123456790` | The series of that guild |
| `carol` | No claim | No series |
| `dana` | Realm role `metrics-admin` | All series |

## Data

`feed.py` sends OTLP metrics to Parseable every 15 seconds, with the current time:

- `live_requests_total`: a counter
- `live_temperature`: a gauge

Each metric has one series for each of the three guilds and one series without guild. The guild IDs are string attributes.

## How the issuer works

Keycloak, Parseable, Grafana, and the feeder share the network namespace of the service `keycloak`. Keycloak listens on port 28080 and uses `http://localhost:28080` as its host name. Thus the browser, at the far end of the tunnel, and each container reach Keycloak at the same URL. The `iss` of each token is equal to `P_OIDC_ISSUER`. Grafana reaches Parseable at `http://localhost:8000/prom`.
