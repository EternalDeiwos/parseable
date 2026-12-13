#!/usr/bin/env python3
"""Writes the comparison data for Prometheus and for Parseable.

One model of series feeds all outputs, so that both servers hold the same
names, label sets, timestamps, and values. All times are relative to one
captured end time. See tests/prom/README.md, section "Comparison with
Prometheus".

Usage: generate.py OUTPUT_DIR

Outputs:
  meta.json          the end time, the start time, and the series count
  all.om             all series, OpenMetrics text for promtool
  guild-9001.om      only the series with guild="9001" (the grant of user A)
  otlp-NNN.json      all series as OTLP JSON for POST /v1/metrics of Parseable
"""

import json
import math
import os
import sys
import time

STEP_MS = 15_000
SPAN_MS = 75 * 60_000  # One hour of range query, plus room for windows and offsets
POINTS_PER_REQUEST = 2_000


def series_model(start_ms, end_ms):
    """Returns a list of (name, kind, labels, points). `kind` is "counter"
    or "gauge". Each point is (time in ms, value). The values depend only on
    the index of the point, so the model is deterministic for one end time."""
    out = []

    def grid(offset_ms, first_ms=start_ms, last_ms=end_ms):
        # The offsets are multiples of 250 ms, which are exact in binary, so
        # the seconds of OpenMetrics convert back to the same milliseconds.
        t = first_ms + offset_ms
        while t <= last_ms:
            yield t
            t += STEP_MS

    # A counter with one reset in two of its series, and one series without
    # guild.
    requests = [
        ({"guild": "9001", "route": "/a"}, True),
        ({"guild": "9001", "route": "/b"}, False),
        ({"guild": "9002", "route": "/a"}, False),
        ({"guild": "9002", "route": "/b"}, False),
        ({"route": "/a"}, True),
    ]
    for k, (labels, reset) in enumerate(requests):
        times = list(grid(250 * (k % 4)))
        value = 0.0
        points = []
        for i, t in enumerate(times):
            increment = ((i * 7 + k * 3) % 5 + 1) * (k + 1) * 0.5
            value = increment if reset and i == len(times) // 2 else value + increment
            points.append((t, value))
        out.append(("cmp_requests_total", "counter", labels, points))

    # A gauge with decimals.
    temperature = [
        {"guild": "9001", "zone": "x"},
        {"guild": "9001", "zone": "y"},
        {"guild": "9002", "zone": "x"},
        {"guild": "9002", "zone": "y"},
        {"zone": "x"},
    ]
    for k, labels in enumerate(temperature):
        points = [
            (t, round(20 + 5 * math.sin(i / 20 + k), 3))
            for i, t in enumerate(grid(250 * ((k + 1) % 4)))
        ]
        out.append(("cmp_temperature", "gauge", labels, points))

    # A gauge whose guild-9002 series stops 25 minutes before the end, to
    # compare the lookback and staleness of both servers.
    for k, guild in enumerate(["9001", "9002"]):
        last = end_ms if guild == "9001" else end_ms - 25 * 60_000
        points = [(t, float((i * (k + 3)) % 17)) for i, t in enumerate(grid(500, last_ms=last))]
        out.append(("cmp_queue_depth", "gauge", {"guild": guild}, points))

    # A gauge that starts 20 minutes before the end: the "recent metrics"
    # query of Grafana Drilldown finds it.
    for k, guild in enumerate(["9001", "9002"]):
        points = [
            (t, float(i % 10 + k))
            for i, t in enumerate(grid(0, first_ms=end_ms - 20 * 60_000))
        ]
        out.append(("cmp_late_gauge", "gauge", {"guild": guild}, points))
    return out


def openmetrics(model):
    """OpenMetrics text: one family after the other, each series in time
    order. A counter family has the name without `_total`."""
    lines = []
    families = {}
    for name, kind, labels, points in model:
        families.setdefault((name, kind), []).append((labels, points))
    for (name, kind), members in families.items():
        family = name.removesuffix("_total") if kind == "counter" else name
        lines.append(f"# TYPE {family} {kind}")
        for labels, points in members:
            label_text = ",".join(f'{k}="{v}"' for k, v in sorted(labels.items()))
            for t, v in points:
                lines.append(f"{name}{{{label_text}}} {v!r} {t / 1000:.3f}")
    lines.append("# EOF")
    return "\n".join(lines) + "\n"


def otlp_requests(model):
    """OTLP JSON requests, each with at most POINTS_PER_REQUEST points."""
    requests = []
    for name, kind, labels, points in model:
        attributes = [{"key": k, "value": {"stringValue": v}} for k, v in sorted(labels.items())]
        for first in range(0, len(points), POINTS_PER_REQUEST):
            data_points = []
            start_ns = str(points[0][0] * 1_000_000)
            for t, v in points[first : first + POINTS_PER_REQUEST]:
                data_points.append(
                    {
                        "attributes": attributes,
                        "startTimeUnixNano": start_ns,
                        "timeUnixNano": str(t * 1_000_000),
                        "asDouble": v,
                    }
                )
            if kind == "counter":
                data = {"sum": {"aggregationTemporality": 2, "isMonotonic": True, "dataPoints": data_points}}
            else:
                data = {"gauge": {"dataPoints": data_points}}
            requests.append(
                {
                    "resourceMetrics": [
                        {"resource": {}, "scopeMetrics": [{"metrics": [{"name": name, **data}]}]}
                    ]
                }
            )
    return requests


def main():
    out_dir = sys.argv[1]
    os.makedirs(out_dir, exist_ok=True)
    end_ms = int(time.time()) // 15 * 15 * 1000
    start_ms = end_ms - SPAN_MS
    model = series_model(start_ms, end_ms)
    with open(os.path.join(out_dir, "all.om"), "w") as f:
        f.write(openmetrics(model))
    with open(os.path.join(out_dir, "guild-9001.om"), "w") as f:
        f.write(openmetrics([s for s in model if s[2].get("guild") == "9001"]))
    for n, request in enumerate(otlp_requests(model)):
        with open(os.path.join(out_dir, f"otlp-{n:03d}.json"), "w") as f:
            json.dump(request, f)
    meta = {
        "end_ms": end_ms,
        "start_ms": start_ms,
        "series": len(model),
        "series_guild_9001": sum(1 for s in model if s[2].get("guild") == "9001"),
        "samples": sum(len(s[3]) for s in model),
    }
    with open(os.path.join(out_dir, "meta.json"), "w") as f:
        json.dump(meta, f)
    print(f"generate: {json.dumps(meta)}")


if __name__ == "__main__":
    main()
