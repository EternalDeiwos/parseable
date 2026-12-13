#!/usr/bin/env python3
"""Sends live OTel metrics to Parseable every 15 seconds.

Series: a counter `live_requests_total` and a gauge `live_temperature`, for
three guilds and for one series without guild. The guild IDs are Discord
snowflakes, sent as string attributes. See tests/prom/live/README.md.
"""

import base64
import json
import math
import time
import urllib.request

URL = "http://localhost:8000/v1/metrics"
HEADERS = {
    "Authorization": "Basic " + base64.b64encode(b"parseableadmin:parseableadmin").decode(),
    "X-P-Stream": "prom_metrics",
    "Content-Type": "application/json",
}
INTERVAL_S = 15
# The users alice, bob, and erin have these guilds as their claim.
GUILDS = ["1234567890123456788", "1234567890123456789", "1234567890123456790", None]


def attributes(index, guild):
    attrs = [{"key": "host", "value": {"stringValue": f"host-{index}"}}]
    if guild is not None:
        attrs.append({"key": "guild", "value": {"stringValue": guild}})
    return attrs


def main():
    start_ns = time.time_ns()
    totals = [0.0] * len(GUILDS)
    while True:
        now_ns = time.time_ns()
        step = (now_ns - start_ns) / 1e9 / INTERVAL_S
        counters, gauges = [], []
        for i, guild in enumerate(GUILDS):
            totals[i] += (i + 1) * (1 + (int(step) % 3))
            common = {"attributes": attributes(i, guild), "timeUnixNano": str(now_ns)}
            counters.append({**common, "startTimeUnixNano": str(start_ns), "asDouble": totals[i]})
            gauges.append({**common, "asDouble": round(20 + 5 * math.sin(step / 8 + i), 2)})
        body = {
            "resourceMetrics": [
                {
                    "resource": {},
                    "scopeMetrics": [
                        {
                            "metrics": [
                                {
                                    "name": "live_requests_total",
                                    "sum": {"aggregationTemporality": 2, "isMonotonic": True, "dataPoints": counters},
                                },
                                {"name": "live_temperature", "gauge": {"dataPoints": gauges}},
                            ]
                        }
                    ],
                }
            ]
        }
        request = urllib.request.Request(URL, data=json.dumps(body).encode(), headers=HEADERS)
        try:
            with urllib.request.urlopen(request, timeout=10) as response:
                print(f"feed: HTTP {response.status}", flush=True)
        except OSError as e:
            print(f"feed: {e}", flush=True)
        time.sleep(INTERVAL_S - (time.time_ns() - now_ns) / 1e9 % INTERVAL_S)


if __name__ == "__main__":
    main()
