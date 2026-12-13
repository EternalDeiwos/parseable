#!/usr/bin/env bash
# Checks of the Prometheus scope of Parseable, with tokens from Keycloak and
# queries through Grafana. Each check prints one line: PASS or FAIL.
# The script exits with 1 if a check fails. See tests/prom/README.md.

set -euo pipefail

KEYCLOAK=${KEYCLOAK:-http://keycloak:8080}
PARSEABLE=${PARSEABLE:-http://parseable:8000}
GRAFANA=${GRAFANA:-http://grafana:3000}
REALM=prom-test
STREAM=prom_metrics
ADMIN=parseableadmin:parseableadmin
DS_UID=parseable-prom
PROM=$PARSEABLE/prom/api/v1
TOKEN_URL=$KEYCLOAK/realms/$REALM/protocol/openid-connect/token

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
FAILED=0

pass() { echo "PASS  $1"; }
fail() {
    echo "FAIL  $1"
    [[ -n ${2:-} ]] && echo "      $2"
    FAILED=1
}
# check DESCRIPTION COMMAND...: the check passes when the command succeeds.
check() {
    local description=$1
    shift
    if "$@"; then pass "$description"; else fail "$description" "$(head -c 400 "$WORK/body" 2>/dev/null)"; fi
}

# wait_for URL: polls until the URL answers 2xx, at most 120 seconds.
wait_for() {
    local deadline=$((SECONDS + 120))
    until curl -sf -o /dev/null "$1"; do
        ((SECONDS < deadline)) || { echo "FAIL  $1 is not ready"; exit 1; }
        sleep 1
    done
}

# wait_persisted: waits until the staging directory of Parseable holds no
# data file of the stream, at most 180 seconds. Parseable moves new rows to
# the store at the next minute and the next upload. A query during that move
# can miss the rows or read them two times (a race in Parseable, not in the
# scope), so the checks run after it.
wait_persisted() {
    local deadline=$((SECONDS + 180))
    while find /parseable-staging/$STREAM -type f \( -name '*.arrows*' -o -name '*.parquet' \) 2>/dev/null | grep -q .; do
        ((SECONDS < deadline)) || { echo "FAIL  the rows of $STREAM stay in staging"; exit 1; }
        sleep 1
    done
}

# ---------------------------------------------------------------------------
# Requests

# token CLIENT USER [FIELD]: a token from the password grant. FIELD is
# access_token (the default) or id_token.
token() {
    curl -sf "$TOKEN_URL" -d grant_type=password -d "client_id=$1" -d "client_secret=$1-secret" \
        -d "username=$2" -d password=test -d scope=openid | jq -r ".${3:-access_token}"
}

# prom TOKEN PATH [CURL ARGS]: calls the scope. The body goes to
# $WORK/body, the HTTP status to standard output.
prom() {
    local token=$1 path=$2
    shift 2
    local auth=()
    [[ -n $token ]] && auth=(-H "Authorization: Bearer $token")
    curl -s -o "$WORK/body" -w '%{http_code}' "${auth[@]}" "$@" "$PROM/$path"
}

# query TOKEN EXPR: an instant query (GET).
query() { prom "$1" query -G --data-urlencode "query=$2"; }

# query_range TOKEN EXPR: a range query over the last 15 minutes (POST form).
query_range() {
    prom "$1" query_range --data-urlencode "query=$2" -d "start=$((NOW - 900))" -d "end=$NOW" -d step=30
}

# claims TOKEN: the payload of a JWT as JSON.
claims() {
    local payload
    payload=$(cut -d. -f2 <<<"$1" | tr '_-' '/+')
    while ((${#payload} % 4)); do payload+="="; done
    base64 -d <<<"$payload"
}

# ---------------------------------------------------------------------------
# Assertions on $WORK/body

status_is() { [[ $STATUS == "$1" ]]; }
result_not_empty() { jq -e '.status == "success" and (.data.result | length > 0)' "$WORK/body" >/dev/null; }
result_empty() { jq -e '.status == "success" and (.data.result | length == 0)' "$WORK/body" >/dev/null; }
# Each series of the result has the label guild=G.
only_guild() { jq -e --arg g "$1" '[.data.result[].metric.guild] | all(. == $g)' "$WORK/body" >/dev/null; }
# The result is one series without labels and the value V.
single_value() { jq -e --arg v "$1" '.data.result | length == 1 and .[0].value[1] == $v' "$WORK/body" >/dev/null; }
no_text() { ! grep -q "$1" "$WORK/body"; }
data_is() { jq -e --argjson d "$1" '.status == "success" and .data == $d' "$WORK/body" >/dev/null; }

# ok_query DESCRIPTION TOKEN EXPR GUILD: HTTP 200, not empty, only GUILD.
ok_query() {
    local guild=$4
    STATUS=$(query "$2" "$3")
    check "$1" eval 'status_is 200 && result_not_empty && only_guild "$guild"'
}

# ---------------------------------------------------------------------------
# Data

wait_for "$KEYCLOAK/realms/$REALM/.well-known/openid-configuration"
wait_for "$PARSEABLE/api/v1/liveness"
wait_for "$GRAFANA/api/health"

# All sample times are relative to one captured time.
NOW=$(date +%s)
T1=$((NOW - 600))000000000
T2=$((NOW - 300))000000000
T3=$((NOW - 60))000000000

# guild_items (gauge): two series per guild and one series without guild.
# guild_uploads_total (sum): one series per guild and one without guild.
# Sums at NOW: guild 1234567890123456788 has 10+5=15 items and 3 uploads, guild 1234567890123456789 has
# 20+7=27 items and 30 uploads. All series together have 1042 and 333.
jq -n --arg t1 "$T1" --arg t2 "$T2" --arg t3 "$T3" '
  def points($attrs; $values):
    [range(0; 3) as $i | {
      timeUnixNano: [$t1, $t2, $t3][$i],
      asDouble: $values[$i],
      attributes: ($attrs | to_entries | map({key, value: {stringValue: .value}}))
    }];
  {resourceMetrics: [{
    resource: {attributes: [{key: "service.name", value: {stringValue: "prom-test"}}]},
    scopeMetrics: [{scope: {name: "prom-test"}, metrics: [
      {name: "guild_items", description: "Items of a guild", unit: "1", gauge: {dataPoints: (
          points({guild: "1234567890123456788", host: "a"}; [10, 10, 10])
        + points({guild: "1234567890123456788", host: "b"}; [5, 5, 5])
        + points({guild: "1234567890123456789", host: "a"}; [20, 20, 20])
        + points({guild: "1234567890123456789", host: "b"}; [7, 7, 7])
        + points({host: "a"}; [1000, 1000, 1000]))}},
      {name: "guild_uploads_total", description: "Uploads of a guild", unit: "1", sum: {
        aggregationTemporality: 2, isMonotonic: true, dataPoints: (
          points({guild: "1234567890123456788"}; [1, 2, 3])
        + points({guild: "1234567890123456789"}; [10, 20, 30])
        + points({}; [100, 200, 300]))}}
    ]}]
  }]}' >"$WORK/metrics.json"

STATUS=$(curl -s -o "$WORK/body" -w '%{http_code}' -u "$ADMIN" -H "X-P-Stream: $STREAM" \
    -H 'Content-Type: application/json' --data-binary @"$WORK/metrics.json" "$PARSEABLE/v1/metrics")
check "ingest OTel metrics through /v1/metrics" status_is 200
wait_persisted

ALICE=$(token grafana alice)
BOB=$(token grafana bob)
CAROL=$(token grafana carol)
DANA=$(token grafana dana)

# Poll until the ingested rows are visible to user A, at most 60 seconds.
deadline=$((SECONDS + 60))
until [[ $(query "$ALICE" guild_items) == 200 ]] && result_not_empty; do
    ((SECONDS < deadline)) || break
    sleep 1
done

echo "--- 1. Direct path: each user sees only the guild of the claim"
ok_query "user A: query guild_items gives only guild 1234567890123456788" "$ALICE" guild_items 1234567890123456788
cp "$WORK/body" "$WORK/alice_items"
ok_query "user B: query guild_items gives only guild 1234567890123456789" "$BOB" guild_items 1234567890123456789
check "users A and B get different results" eval '! cmp -s "$WORK/alice_items" "$WORK/body"'
for user in ALICE:1234567890123456788 BOB:1234567890123456789; do
    name=${user%%:*} guild=${user##*:}
    STATUS=$(query_range "${!name}" 'rate(guild_uploads_total[5m])')
    check "user ${name,,}: query_range rate(guild_uploads_total[5m]) gives only guild $guild" \
        eval 'status_is 200 && result_not_empty && only_guild "$guild"'
    STATUS=$(query_range "${!name}" guild_items)
    check "user ${name,,}: query_range guild_items gives only guild $guild" \
        eval 'status_is 200 && result_not_empty && only_guild "$guild"'
done

echo "--- 2. User A cannot widen the grant"
STATUS=$(query "$ALICE" '{guild="1234567890123456789"}')
check 'user A: {guild="1234567890123456789"} is empty' eval 'status_is 200 && result_empty'
ok_query 'user A: {guild=~".*"} gives only guild 1234567890123456788' "$ALICE" '{guild=~".*"}' 1234567890123456788
STATUS=$(query "$ALICE" '{guild!="1234567890123456788"}')
check 'user A: {guild!="1234567890123456788"} is empty' eval 'status_is 200 && result_empty'
ok_query 'user A: {__name__=~".+"} gives only guild 1234567890123456788' "$ALICE" '{__name__=~".+"}' 1234567890123456788
ok_query 'user A: count by (guild) ({__name__!=""}) gives only guild 1234567890123456788' "$ALICE" 'count by (guild) ({__name__!=""})' 1234567890123456788
ok_query 'user A: guild_items or target_info gives only guild 1234567890123456788' "$ALICE" 'guild_items or target_info' 1234567890123456788
STATUS=$(query "$ALICE" 'sum(guild_items)')
check 'user A: sum(guild_items) is 15 (all series give 1042)' eval 'status_is 200 && single_value 15'
STATUS=$(query "$ALICE" 'sum(guild_uploads_total)')
check 'user A: sum(guild_uploads_total) is 3 (all series give 333)' eval 'status_is 200 && single_value 3'
STATUS=$(query "$ALICE" 'count({__name__=~".+"})')
check 'user A: count({__name__=~".+"}) is 3 (all series give 9)' eval 'status_is 200 && single_value 3'
STATUS=$(query "$BOB" 'sum(guild_items)')
check 'user B: sum(guild_items) is 27' eval 'status_is 200 && single_value 27'
STATUS=$(query "$ALICE" 'target_info')
check 'user A: target_info (no guild label) is empty' eval 'status_is 200 && result_empty'
STATUS=$(query "$ALICE" '{guild=~"("}')
check 'user A: an invalid regex gives 400 bad_data' \
    eval 'status_is 400 && jq -e ".errorType == \"bad_data\"" "$WORK/body" >/dev/null'
STATUS=$(query "$ALICE" 'sum(')
check 'user A: a query that does not parse gives 400 bad_data' \
    eval 'status_is 400 && jq -e ".errorType == \"bad_data\"" "$WORK/body" >/dev/null'

echo "--- 3. Users and tokens without a grant"
STATUS=$(query "$CAROL" '{__name__=~".+"}')
check 'user C (no claim): {__name__=~".+"} gives HTTP 200 and an empty result' eval 'status_is 200 && result_empty'
STATUS=$(query "$CAROL" 'sum(guild_items)')
check 'user C (no claim): sum(guild_items) gives HTTP 200 and an empty result' eval 'status_is 200 && result_empty'
STATUS=$(query "" guild_items)
check 'no token gives 401' status_is 401
STATUS=$(prom "" query -G --data-urlencode query=guild_items -H "Authorization: Basic $(printf %s "$ADMIN" | base64)")
check 'Parseable basic credentials give 401' status_is 401
# Replace the payload of the token of user A with the claims of user B.
IFS=. read -r h _ s <<<"$ALICE"
IFS=. read -r _ p _ <<<"$BOB"
STATUS=$(query "$h.$p.$s" guild_items)
check 'a token with a changed payload gives 401' status_is 401
STATUS=$(query "$(token other alice)" guild_items)
check 'a token with the audience other-api gives 401' status_is 401
STATUS=$(query "$(token grafana alice id_token)" guild_items)
check 'an ID token gives 401' status_is 401
SHORT=$(token prom-expiry alice)
STATUS=$(query "$SHORT" guild_items)
check 'a token of 5 seconds is accepted before it expires' status_is 200
# The scope accepts 30 seconds of clock skew. Poll until the token expires,
# at most 60 seconds.
deadline=$((SECONDS + 60))
until [[ $(query "$SHORT" guild_items) == 401 ]] || ((SECONDS >= deadline)); do sleep 1; done
STATUS=$(query "$SHORT" guild_items)
check 'the same token gives 401 after it expires' status_is 401

echo "--- 4. Label endpoints of user A"
STATUS=$(prom "$ALICE" labels -G -d "start=$((NOW - 900))" -d "end=$NOW")
check 'user A: labels has guild and no 1234567890123456789' eval 'status_is 200 && jq -e ".data | index(\"guild\")" "$WORK/body" >/dev/null && no_text 1234567890123456789'
STATUS=$(prom "$ALICE" label/guild/values)
check 'user A: label/guild/values is ["1234567890123456788"]' eval 'status_is 200 && data_is "[\"1234567890123456788\"]"'
STATUS=$(prom "$ALICE" label/__name__/values)
check 'user A: label/__name__/values is the two granted metrics' \
    eval 'status_is 200 && data_is "[\"guild_items\",\"guild_uploads_total\"]"'
STATUS=$(prom "$ALICE" series -G --data-urlencode 'match[]={__name__=~".+"}')
check 'user A: series has 3 series, all of guild 1234567890123456788' \
    eval 'status_is 200 && jq -e "(.data | length == 3) and ([.data[].guild] | all(. == \"1234567890123456788\"))" "$WORK/body" >/dev/null'
STATUS=$(prom "$ALICE" series --data-urlencode 'match[]={guild="1234567890123456789"}')
check 'user A: series {guild="1234567890123456789"} (POST) is empty' eval 'status_is 200 && data_is "[]"'
STATUS=$(prom "$ALICE" metadata)
check 'user A: metadata has the two granted metrics only' \
    eval 'status_is 200 && jq -e "(.data | keys) == [\"guild_items\",\"guild_uploads_total\"]" "$WORK/body" >/dev/null'
STATUS=$(prom "$CAROL" label/__name__/values)
check 'user C: label/__name__/values is empty' eval 'status_is 200 && data_is "[]"'

echo "--- 5. The token outside /prom"
STATUS=$(curl -s -o "$WORK/body" -w '%{http_code}' -H "Authorization: Bearer $ALICE" \
    -H 'Content-Type: application/json' "$PARSEABLE/api/v1/query" \
    -d "{\"query\": \"select * from $STREAM\", \"startTime\": \"10m\", \"endTime\": \"now\"}")
check 'the token of user A on the SQL query endpoint gives 401' status_is 401
STATUS=$(curl -s -o "$WORK/body" -w '%{http_code}' -H "Authorization: Bearer $ALICE" "$PARSEABLE/api/v1/logstream")
check 'the token of user A on the stream list gives 401' status_is 401

echo "--- 6. Through Grafana"
# grafana_login USER JAR: the OAuth login of Grafana with Keycloak, as a
# browser does it. Prints the Grafana login name.
grafana_login() {
    local jar=$2 page action
    page=$(curl -s -L -c "$jar" -b "$jar" "$GRAFANA/login/generic_oauth")
    action=$(grep -o 'action="[^"]*"' <<<"$page" | head -n 1 | sed -e 's/^action="//' -e 's/"$//' -e 's/&amp;/\&/g')
    [[ -n $action ]] || return 1
    curl -s -L -c "$jar" -b "$jar" -o /dev/null -d "username=$1" -d password=test -d credentialId= "$action"
    curl -sf -b "$jar" "$GRAFANA/api/user" | jq -r .login
}

# frames_of_guild N G: the /api/ds/query answer has N series, all with guild=G.
frames_of_guild() {
    jq -e --argjson n "$1" --arg g "$2" \
        '[.results[].frames[]?.schema.fields[] | select(.labels) | .labels.guild] | length == $n and all(. == $g)' \
        "$WORK/body" >/dev/null
}

for user in alice:1234567890123456788 bob:1234567890123456789; do
    name=${user%%:*} guild=${user##*:}
    jar=$WORK/$name.jar
    check "$name logs in to Grafana through Keycloak" eval '[[ $(grafana_login "$name" "$jar") == "$name" ]]'

    STATUS=$(curl -s -o "$WORK/body" -w '%{http_code}' -b "$jar" "$GRAFANA/api/datasources/uid/$DS_UID/health")
    check "$name: data source health check passes" eval 'status_is 200 && jq -e ".status == \"OK\"" "$WORK/body" >/dev/null'

    jq -n --arg uid "$DS_UID" --arg expr '{__name__=~".+"}' '{
        queries: [{refId: "A", datasource: {uid: $uid, type: "prometheus"}, expr: $expr, range: true, instant: false}],
        from: "now-15m", to: "now"}' >"$WORK/ds_query.json"
    STATUS=$(curl -s -o "$WORK/body" -w '%{http_code}' -b "$jar" -H 'Content-Type: application/json' \
        --data-binary @"$WORK/ds_query.json" "$GRAFANA/api/ds/query")
    check "$name: /api/ds/query {__name__=~\".+\"} gives only guild $guild" \
        eval 'status_is 200 && frames_of_guild 3 "$guild"'

    STATUS=$(curl -s -o "$WORK/body" -w '%{http_code}' -b "$jar" -G --data-urlencode 'query=sum(guild_items)' \
        "$GRAFANA/api/datasources/proxy/uid/$DS_UID/api/v1/query")
    expected=$([[ $guild == 1234567890123456788 ]] && echo 15 || echo 27)
    check "$name: data source proxy sum(guild_items) is $expected" eval 'status_is 200 && single_value "$expected"'

    STATUS=$(curl -s -o "$WORK/body" -w '%{http_code}' -b "$jar" -G --data-urlencode 'query={guild=~".+"}' \
        "$GRAFANA/api/datasources/proxy/uid/$DS_UID/api/v1/query")
    check "$name: data source proxy {guild=~\".+\"} gives only guild $guild" \
        eval 'status_is 200 && result_not_empty && only_guild "$guild"'
done

echo "--- 7. Admin override: the realm role metrics-admin reads all series"
check 'user D: the token has the role at /realm_access/roles and no active_guild' \
    eval 'claims "$DANA" | jq -e "(.realm_access.roles | index(\"metrics-admin\")) and .active_guild == null" >/dev/null'
STATUS=$(query "$DANA" 'sum(guild_items)')
check 'user D: sum(guild_items) is 1042 (all series)' eval 'status_is 200 && single_value 1042'
STATUS=$(query "$DANA" 'count({__name__=~".+"})')
check 'user D: count({__name__=~".+"}) is 9 (all series)' eval 'status_is 200 && single_value 9'
STATUS=$(query "$DANA" 'count(guild_items{guild=""})')
check 'user D: the series without guild is visible' eval 'status_is 200 && single_value 1'
STATUS=$(query "$DANA" target_info)
check 'user D: target_info is not empty' eval 'status_is 200 && result_not_empty'
STATUS=$(query_range "$DANA" 'sum(rate(guild_uploads_total[5m]))')
check 'user D: query_range sum(rate(guild_uploads_total[5m])) is not empty' eval 'status_is 200 && result_not_empty'
STATUS=$(prom "$DANA" label/guild/values)
check 'user D: label/guild/values is ["1234567890123456788","1234567890123456789"]' eval 'status_is 200 && data_is "[\"1234567890123456788\",\"1234567890123456789\"]"'
STATUS=$(prom "$DANA" label/__name__/values)
check 'user D: label/__name__/values has the three metrics' \
    eval 'status_is 200 && data_is "[\"guild_items\",\"guild_uploads_total\",\"target_info\"]"'
check 'user A: the token has realm roles, but not metrics-admin' \
    eval 'claims "$ALICE" | jq -e "(.realm_access.roles | length > 0) and (.realm_access.roles | index(\"metrics-admin\") | not)" >/dev/null'
STATUS=$(query "$ALICE" 'count({__name__=~".+"})')
check 'user A: the admin rule does not apply (count is 3, not 9)' eval 'status_is 200 && single_value 3'
# A user cannot change the claim through the account API of Keycloak: the
# user profile makes active_guild read-only for users.
STATUS=$(curl -s -o "$WORK/body" -w '%{http_code}' -H "Authorization: Bearer $ALICE" -H 'Content-Type: application/json' \
    -d '{"username": "alice", "email": "alice@example.test", "firstName": "Alice", "lastName": "Test", "attributes": {"active_guild": ["1234567890123456789"]}}' \
    "$KEYCLOAK/realms/$REALM/account")
check 'user A: the account API refuses a change of active_guild' \
    eval 'status_is 400 && grep -q error-user-attribute-read-only "$WORK/body"'
check 'user A: a new token still has active_guild 1234567890123456788' \
    eval '[[ $(claims "$(token grafana alice)" | jq -r .active_guild) == 1234567890123456788 ]]'

jar=$WORK/dana.jar
check "dana logs in to Grafana through Keycloak" eval '[[ $(grafana_login dana "$jar") == dana ]]'
STATUS=$(curl -s -o "$WORK/body" -w '%{http_code}' -b "$jar" "$GRAFANA/api/datasources/uid/$DS_UID/health")
check "dana: data source health check passes" eval 'status_is 200 && jq -e ".status == \"OK\"" "$WORK/body" >/dev/null'
STATUS=$(curl -s -o "$WORK/body" -w '%{http_code}' -b "$jar" -H 'Content-Type: application/json' \
    --data-binary @"$WORK/ds_query.json" "$GRAFANA/api/ds/query")
check 'dana: /api/ds/query {__name__=~".+"} gives 9 series' \
    eval 'status_is 200 && jq -e "[.results[].frames[]?.schema.fields[] | select(.labels)] | length == 9" "$WORK/body" >/dev/null'
STATUS=$(curl -s -o "$WORK/body" -w '%{http_code}' -b "$jar" -G --data-urlencode 'query=sum(guild_items)' \
    "$GRAFANA/api/datasources/proxy/uid/$DS_UID/api/v1/query")
check "dana: data source proxy sum(guild_items) is 1042" eval 'status_is 200 && single_value 1042'

# The comparison with Prometheus runs last: its series would change the
# expected numbers of the checks above.
python3 /usr/local/compare/compare.py /data || FAILED=1

if ((FAILED)); then
    echo "RESULT: FAIL"
    exit 1
fi
echo "RESULT: PASS"
