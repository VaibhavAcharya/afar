#!/bin/sh
set -eu

cd "$(dirname "$0")"
compose="docker compose -f compose.yml"
scenarios="${*:-basic quit resize slow drop roam nat}"

docker build --quiet --target tested -f Dockerfile ../.. >/dev/null
echo "PASS linux: cargo test passed in a Linux container"

$compose build --quiet
$compose up --detach --wait
trap '$compose down --timeout 1 >/dev/null 2>&1' EXIT

server_link() {
    $compose exec -T server sh -c "tc qdisc del dev \$(ip -o -4 addr show | awk '/10.89.1.10/ {print \$2}') root 2>/dev/null; [ -z '$1' ] || tc qdisc add dev \$(ip -o -4 addr show | awk '/10.89.1.10/ {print \$2}') root netem $1"
}

failed=0
for scenario in $scenarios; do
    [ "$scenario" = slow ] && server_link "delay 100ms 20ms loss 5% rate 1mbit"
    if result=$($compose exec -T client python3 /opt/afar-test/scenarios.py "$scenario" 2>&1); then
        echo "PASS $scenario: $result"
    else
        echo "FAIL $scenario: $(echo "$result" | tail -n 1)"
        failed=1
    fi
    [ "$scenario" = slow ] && server_link ""
done
exit $failed
