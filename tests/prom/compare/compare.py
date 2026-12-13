#!/usr/bin/env python3
"""Compares the Prometheus scope of Parseable with Prometheus.

Loads the data of generate.py into Parseable, runs each query of
queries.txt on both servers, and compares the answers:

- admin: Parseable with the token of user D (allow-all) against the
  Prometheus server that holds all series;
- user_a: Parseable with the token of user A (guild 1234567890123456788) against the
  Prometheus server that holds only the series with guild="1234567890123456788".

A difference that is not in known-differences.json fails the run. A listed
difference that does not occur also fails the run. See tests/prom/README.md,
section "Comparison with Prometheus".

Usage: compare.py DATA_DIR
"""

import base64
import glob
import json
import math
import os
import statistics
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

# Values are equal when |a - b| <= REL_TOL * max(|a|, |b|).
REL_TOL = 1e-9
RANGE_MS = 3_600_000
STEP_S = 15
TIMING_QUERY = "sum by (guild) (rate(cmp_requests_total[5m]))"
TIMING_REPEATS = 7
TOKEN_LIFE_S = 120  # Get a new token after this time. Keycloak gives 300 s.

METRICS = ["cmp_requests_total", "cmp_temperature", "cmp_queue_depth", "cmp_late_gauge"]
# Per metric, because a function over several metrics drops __name__ and
# Prometheus then refuses two series with one label set.
SERIES_QUERY = " + ".join(f"count(count_over_time({m}[2h]))" for m in METRICS)
SAMPLES_QUERY = " + ".join(f"sum(count_over_time({m}[2h]))" for m in METRICS)
RAW_QUERY = 'cmp_temperature{guild="1234567890123456788",zone="x"}'

HERE = os.path.dirname(os.path.abspath(__file__))
KEYCLOAK = os.environ.get("KEYCLOAK", "http://keycloak:8080")
PARSEABLE = os.environ.get("PARSEABLE", "http://parseable:8000")
PROMETHEUS = {
    "admin": os.environ.get("PROMETHEUS", "http://prometheus:9090"),
    "user_a": os.environ.get("PROMETHEUS_GUILD", "http://prometheus-guild:9090"),
}
USERS = {"admin": "dana", "user_a": "alice"}
ADMIN = ("parseableadmin", "parseableadmin")
STREAM = "prom_metrics"
STAGING = os.environ.get("PARSEABLE_STAGING", "/parseable-staging")


def request(url, form=None, headers=None, body=None):
    """Returns (HTTP status, decoded JSON or None)."""
    data = body if body is not None else (urllib.parse.urlencode(form).encode() if form else None)
    req = urllib.request.Request(url, data=data, headers=headers or {})
    try:
        with urllib.request.urlopen(req, timeout=60) as response:
            status, raw = response.status, response.read()
    except urllib.error.HTTPError as e:
        status, raw = e.code, e.read()
    try:
        return status, json.loads(raw)
    except ValueError:
        return status, None


_tokens = {}


def token(user):
    cached = _tokens.get(user)
    if cached and time.monotonic() - cached[1] < TOKEN_LIFE_S:
        return cached[0]
    status, body = request(
        f"{KEYCLOAK}/realms/prom-test/protocol/openid-connect/token",
        form={
            "grant_type": "password",
            "client_id": "grafana",
            "client_secret": "grafana-secret",
            "username": user,
            "password": "test",
            "scope": "openid",
        },
    )
    if status != 200:
        sys.exit(f"FAIL  no token for {user}: HTTP {status}")
    _tokens[user] = (body["access_token"], time.monotonic())
    return body["access_token"]


def ask(server, who, query, mode, meta):
    """Runs one query. Returns the decoded answer."""
    end_s = meta["end_ms"] / 1000
    if mode == "instant":
        path, form = "query", {"query": query, "time": end_s}
    else:
        path, form = "query_range", {
            "query": query,
            "start": end_s - RANGE_MS / 1000,
            "end": end_s,
            "step": STEP_S,
        }
    if server == "parseable":
        headers = {"Authorization": f"Bearer {token(USERS[who])}"}
        status, body = request(f"{PARSEABLE}/prom/api/v1/{path}", form=form, headers=headers)
    else:
        status, body = request(f"{PROMETHEUS[who]}/api/v1/{path}", form=form)
    if body is None:
        return {"status": "error", "errorType": f"http {status}", "error": ""}
    return body


def number(text):
    # float() reads "NaN", "+Inf", and "-Inf" as Prometheus writes them.
    return float(text)


def same_number(a, b):
    if math.isnan(a) or math.isnan(b):
        return math.isnan(a) and math.isnan(b)
    if math.isinf(a) or math.isinf(b):
        return a == b
    return abs(a - b) <= REL_TOL * max(abs(a), abs(b))


def series(answer):
    """The series of a vector or matrix answer as {label set: [(t, v)]}.
    The order of the series is not compared."""
    out = {}
    for s in answer["data"]["result"]:
        key = tuple(sorted(s["metric"].items()))
        points = s.get("values") or [s["value"]]
        out[key] = [(float(t), number(v)) for t, v in points]
    return out


def difference(ours, theirs):
    """Returns None when the answers are equal, else (kind, detail)."""
    if ours.get("status") != "success" or theirs.get("status") != "success":
        if ours.get("status") == theirs.get("status"):
            return None  # Both servers refuse the query.
        refused = ours if ours.get("status") != "success" else theirs
        side = "parseable" if refused is ours else "prometheus"
        message = refused.get("error", "")
        kind = "unsupported" if side == "parseable" and "not supported" in message else "error"
        return kind, f"{side}: {refused.get('errorType')}: {message[:200]}"
    a, b = ours["data"], theirs["data"]
    if a["resultType"] != b["resultType"]:
        return "different type", f"parseable {a['resultType']}, prometheus {b['resultType']}"
    if a["resultType"] in ("scalar", "string"):
        (ta, va), (tb, vb) = a["result"], b["result"]
        if a["resultType"] == "string":
            equal = va == vb
        else:
            equal = same_number(number(va), number(vb))
        if float(ta) != float(tb) or not equal:
            return "different values", f"parseable {a['result']}, prometheus {b['result']}"
        return None
    sa, sb = series(ours), series(theirs)
    if set(sa) != set(sb):
        only_a = sorted(set(sa) - set(sb))[:3]
        only_b = sorted(set(sb) - set(sa))[:3]
        return "different labels", f"only parseable {only_a}, only prometheus {only_b}"
    for key in sa:
        pa, pb = sa[key], sb[key]
        if [t for t, _ in pa] != [t for t, _ in pb]:
            return "different values", f"timestamps of {dict(key)}: {len(pa)} against {len(pb)} points"
        for (t, va), (_, vb) in zip(pa, pb):
            if not same_number(va, vb):
                return "different values", f"{dict(key)} at {t}: parseable {va!r}, prometheus {vb!r}"
    return None


def emptiness(answer):
    """A note for an equal answer that holds no data."""
    if answer.get("status") != "success":
        return "both refuse"
    data = answer["data"]
    if data["resultType"] in ("vector", "matrix") and not data["result"]:
        return "both empty"
    return None


def load_queries():
    queries = []
    with open(os.path.join(HERE, "queries.txt")) as f:
        for line in f:
            line = line.strip()
            if not line or line.startswith("#"):
                continue
            modes = ["instant", "range"]
            for mode in ("instant", "range"):
                if line.startswith(f"{mode}: "):
                    modes, line = [mode], line[len(mode) + 2 :]
            queries.append((line, modes))
    return queries


def load_known():
    with open(os.path.join(HERE, "known-differences.json")) as f:
        entries = json.load(f)
    for entry in entries:
        entry.setdefault("mode", "both")
        entry.setdefault("user", "both")
        entry["seen"] = False
    return entries


def known_entry(known, query, mode, who):
    for entry in known:
        if entry["query"] == query and entry["mode"] in (mode, "both") and entry["user"] in (who, "both"):
            return entry
    return None


def load_parseable(data_dir, meta):
    """Sends the OTLP files to Parseable, then waits until all series are
    visible to the admin, at most 60 seconds."""
    auth = "Basic " + base64.b64encode(":".join(ADMIN).encode()).decode()
    headers = {"Authorization": auth, "X-P-Stream": STREAM, "Content-Type": "application/json"}
    for path in sorted(glob.glob(os.path.join(data_dir, "otlp-*.json"))):
        with open(path, "rb") as f:
            status, _ = request(f"{PARSEABLE}/v1/metrics", headers=headers, body=f.read())
        if status != 200:
            sys.exit(f"FAIL  ingest {os.path.basename(path)}: HTTP {status}")
    wait_persisted()
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        answer = ask("parseable", "admin", SERIES_QUERY, "instant", meta)
        result = answer.get("data", {}).get("result", [])
        if result and int(float(result[0]["value"][1])) == meta["series"]:
            return
        time.sleep(1)
    sys.exit("FAIL  the comparison series are not visible in Parseable after 60 seconds")


def wait_persisted():
    """Waits until the staging directory of Parseable holds no data file of
    the stream, at most 180 seconds. See wait_persisted in checks.sh."""
    pattern = os.path.join(STAGING, STREAM, "*")
    deadline = time.monotonic() + 180
    while any(p.endswith(".parquet") or ".arrows" in p for p in glob.glob(pattern)):
        if time.monotonic() > deadline:
            sys.exit(f"FAIL  the rows of {STREAM} stay in staging")
        time.sleep(1)


def evidence(meta):
    """One line that shows that both servers hold the same data."""

    def value(server, query):
        answer = ask(server, "admin", query, "instant", meta)
        result = answer.get("data", {}).get("result", [])
        return result[0]["value"][1] if result else answer.get("error", "empty")

    parts = []
    for server in ("parseable", "prometheus"):
        parts.append(
            f"{server}: {value(server, SERIES_QUERY)} series, {value(server, SAMPLES_QUERY)} samples, "
            f"{RAW_QUERY} = {value(server, RAW_QUERY)}"
        )
    print(f"DATA  generated: {meta['series']} series, {meta['samples']} samples; " + "; ".join(parts))


def timing(meta):
    """Median time of a range query of one hour at a 15-second step."""
    medians = {}
    for server in ("parseable", "prometheus"):
        times = []
        for _ in range(TIMING_REPEATS):
            start = time.monotonic()
            answer = ask(server, "admin", TIMING_QUERY, "range", meta)
            times.append(time.monotonic() - start)
            if answer.get("status") != "success":
                sys.exit(f"FAIL  timing query on {server}: {answer}")
        medians[server] = statistics.median(times)
    return medians


def main():
    data_dir = sys.argv[1]
    with open(os.path.join(data_dir, "meta.json")) as f:
        meta = json.load(f)
    print(f"--- 8. Comparison with Prometheus ({meta['series']} series, {meta['samples']} samples)")
    load_parseable(data_dir, meta)
    evidence(meta)
    queries = load_queries()
    known = load_known()
    equal = known_count = 0
    notes = {"both empty": 0, "both refuse": 0}
    failures = []
    for query, modes in queries:
        for mode in modes:
            for who in ("admin", "user_a"):
                ours = ask("parseable", who, query, mode, meta)
                found = difference(ours, ask("prometheus", who, query, mode, meta))
                entry = known_entry(known, query, mode, who)
                label = f"{mode:<7} {who:<6} {query}"
                if found is None and entry is None:
                    equal += 1
                    note = emptiness(ours)
                    if note:
                        notes[note] += 1
                    print(f"EQUAL       {label}" + (f"  [{note}]" if note else ""))
                elif found is not None and entry is not None and entry["kind"] == found[0]:
                    entry["seen"] = True
                    known_count += 1
                    print(f"KNOWN       {label}  [{found[0]}: {entry.get('cause', '')}]")
                elif found is None:
                    entry["seen"] = True
                    failures.append(label)
                    print(f"FIXED       {label}  [listed as {entry['kind']}, now equal: update the list]")
                else:
                    failures.append(label)
                    print(f"UNEXPECTED  {label}  [{found[0]}] {found[1]}")
    for entry in known:
        if not entry["seen"]:
            failures.append(entry["query"])
            print(f"UNUSED      {entry['query']}  [the list names a query that did not run]")
    medians = timing(meta)
    print(
        f"TIMING  range query of 1 h at 15 s, median of {TIMING_REPEATS}: "
        f"parseable {medians['parseable']:.3f} s, prometheus {medians['prometheus']:.3f} s"
    )
    print(
        f"COMPARE  {equal} equal ({notes['both empty']} empty on both sides, "
        f"{notes['both refuse']} refused by both), {known_count} known differences, "
        f"{len(failures)} unexpected"
    )
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
