#!/usr/bin/env bash
# Starts a local cluster in ./data: certificates, a token, coordinators and
# volumes. Ctrl+C stops it.

set -euo pipefail

NUM_COORDS="${1:-3}"
NUM_VOLUMES="${2:-3}"
BIN=./target/release/minikv

cargo build --release --locked --bin minikv

mkdir -p data
NAMES=()
for i in $(seq 1 "${NUM_COORDS}"); do NAMES+=("coord-$i"); done
for i in $(seq 1 "${NUM_VOLUMES}"); do NAMES+=("vol-$i"); done
"${BIN}" certs --out ./data/certs "${NAMES[@]}" > /dev/null

if [ ! -f ./data/token ]; then
    (umask 077 && od -An -tx1 -N32 /dev/urandom | tr -d ' \n' > ./data/token)
fi
export MINIKV_TOKEN="$(cat ./data/token)"
export MINIKV_TLS_CA=./data/certs/ca.pem

trap 'kill $(jobs -p) 2>/dev/null || true' EXIT

COORDINATORS=""
for i in $(seq 1 "${NUM_COORDS}"); do
    HTTP=$((8000 + (i - 1) * 2))
    GRPC=$((8001 + (i - 1) * 2))
    COORDINATORS="${COORDINATORS:+$COORDINATORS,}127.0.0.1:${HTTP}"
    PEERS=""
    for j in $(seq 1 "${NUM_COORDS}"); do
        if [ "$j" -ne "$i" ]; then
            PEERS="${PEERS:+$PEERS,}127.0.0.1:$((8001 + (j - 1) * 2))"
        fi
    done
    MINIKV_TLS_CERT="./data/certs/coord-$i.pem" MINIKV_TLS_KEY="./data/certs/coord-$i-key.pem" \
        "${BIN}" coordinator --id "coord-$i" \
        --bind "127.0.0.1:${HTTP}" --grpc "127.0.0.1:${GRPC}" \
        --db "./data/coord$i" --peers "${PEERS}" --replicas 3 \
        > "./data/coord$i.log" 2>&1 &
    echo "coordinator $i: https://127.0.0.1:${HTTP}"
done

for i in $(seq 1 "${NUM_VOLUMES}"); do
    HTTP=$((6000 + (i - 1) * 2))
    GRPC=$((6001 + (i - 1) * 2))
    MINIKV_TLS_CERT="./data/certs/vol-$i.pem" MINIKV_TLS_KEY="./data/certs/vol-$i-key.pem" \
        "${BIN}" volume --id "vol-$i" \
        --bind "127.0.0.1:${HTTP}" --grpc "127.0.0.1:${GRPC}" \
        --data "./data/vol$i-data" --wal "./data/vol$i-wal" \
        --coordinators "${COORDINATORS}" \
        > "./data/vol$i.log" 2>&1 &
    echo "volume $i: https://127.0.0.1:${HTTP}"
done

echo ""
echo "Logs: ./data/*.log"
echo "Client settings:"
echo "  export MINIKV_TLS_CA=./data/certs/ca.pem MINIKV_TOKEN=\$(cat ./data/token)"
echo "Ctrl+C stops the cluster."
wait
