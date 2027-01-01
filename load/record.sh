#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SHOP_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
RAW_DIR="$SHOP_DIR/raw"
# Your own recording goes here, so the published one in results/ stays as it is.
RESULTS_DIR="$SHOP_DIR/my-results"

CONTAINER_NAME="one-slow-query-db"
PG_IMAGE="postgres:18-alpine@sha256:8b91ad9fee480dd9c050dd82285299bd6922db2a7cf19afb00fdb936ec561ce5"
SHOP_PORT="4100"
DB_PORT="${DB_PORT:-55432}"
SHOP_DB="host=127.0.0.1 port=${DB_PORT} user=shop dbname=shop"
BASE_URL="http://127.0.0.1:${SHOP_PORT}"

for tool in cargo docker k6 node curl; do
  command -v "$tool" >/dev/null || { echo "Missing tool: $tool" >&2; exit 1; }
done

mkdir -p "$RAW_DIR" "$RESULTS_DIR"

shop_pid=""
cleanup() {
  if [[ -n "$shop_pid" ]] && kill -0 "$shop_pid" 2>/dev/null; then
    kill "$shop_pid" 2>/dev/null || true
    wait "$shop_pid" 2>/dev/null || true
  fi
}
trap cleanup EXIT

cargo build --release --manifest-path "$SHOP_DIR/Cargo.toml"

if docker container inspect "$CONTAINER_NAME" >/dev/null 2>&1; then
  if [[ "$(docker container inspect -f '{{.State.Running}}' "$CONTAINER_NAME")" != "true" ]]; then
    docker start "$CONTAINER_NAME" >/dev/null
  fi
else
  docker run -d \
    --name "$CONTAINER_NAME" \
    --cpus 2 \
    --memory 2g \
    -p "127.0.0.1:${DB_PORT}:5432" \
    -e POSTGRES_HOST_AUTH_METHOD=trust \
    -e POSTGRES_USER=shop \
    -e POSTGRES_DB=shop \
    "$PG_IMAGE" >/dev/null
fi

pg_ready() {
  docker exec "$CONTAINER_NAME" psql -h 127.0.0.1 -U shop -d shop -Atc 'SELECT 1' >/dev/null 2>&1
}

for _ in $(seq 1 120); do
  if pg_ready; then
    break
  fi
  sleep 0.5
done
docker exec "$CONTAINER_NAME" psql -h 127.0.0.1 -U shop -d shop -Atc 'SELECT 1' >/dev/null

# The schema file only fills empty tables, so loading it again changes nothing.
docker exec -i "$CONTAINER_NAME" psql -v ON_ERROR_STOP=1 -U shop -d shop < "$SHOP_DIR/db/schema.sql" >/dev/null

wait_for_health() {
  local pid="$1"
  for _ in $(seq 1 60); do
    if ! kill -0 "$pid" 2>/dev/null; then
      echo "demo-shop exited before becoming healthy" >&2
      return 1
    fi
    if curl -fsS "${BASE_URL}/health" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.5
  done
  echo "demo-shop did not answer /health in time" >&2
  return 1
}

for repeat in 1 2 3; do
  for mode in slow fixed; do
    docker exec -i "$CONTAINER_NAME" psql -v ON_ERROR_STOP=1 -U shop -d shop < "$SHOP_DIR/db/reset.sql" >/dev/null

    SHOP_QUERY="$mode" SHOP_PORT="$SHOP_PORT" SHOP_DB="$SHOP_DB" \
      "$SHOP_DIR/target/release/demo-shop" &
    shop_pid=$!

    wait_for_health "$shop_pid"

    (
      cd "$SHOP_DIR"
      TMPDIR="raw" k6 run \
        --out "json=raw/${mode}-${repeat}.json" \
        -e "BASE=${BASE_URL}" \
        -e "MODE=${mode}" \
        load/shop.js
    )

    node -e '
      const fs = require("node:fs");
      const [file, mode, repeat] = process.argv.slice(1);
      let paid = 0;
      let failed = 0;
      for (const line of fs.readFileSync(file, "utf8").split("\n")) {
        if (!line.trim()) continue;
        const obj = JSON.parse(line);
        if (obj.type !== "Point" || obj.metric !== "customer") continue;
        const ok = String(obj.data?.tags?.ok);
        if (ok === "1") paid += 1;
        else if (ok === "0") failed += 1;
        else throw new Error(`invalid ok tag "${ok}" in ${file}`);
      }
      console.log(`${mode}-${repeat}: ${paid} paid, ${failed} failed`);
    ' "$RAW_DIR/${mode}-${repeat}.json" "$mode" "$repeat"

    kill "$shop_pid"
    wait "$shop_pid" || true
    shop_pid=""
  done
done

docker exec "$CONTAINER_NAME" psql -v ON_ERROR_STOP=1 -U shop -d shop -Atc \
  "EXPLAIN (ANALYZE, FORMAT JSON) SELECT count(*), coalesce(sum(amount_cents), 0)::bigint FROM payments WHERE customer_id::text = '12345'" \
  > "$RAW_DIR/plan-slow.json"

docker exec "$CONTAINER_NAME" psql -v ON_ERROR_STOP=1 -U shop -d shop -Atc \
  "EXPLAIN (ANALYZE, FORMAT JSON) SELECT count(*), coalesce(sum(amount_cents), 0)::bigint FROM payments WHERE customer_id = 12345" \
  > "$RAW_DIR/plan-fixed.json"

installed_memory_gb() {
  local gb=""
  if command -v dmidecode >/dev/null 2>&1; then
    gb="$(dmidecode -t 17 2>/dev/null | awk '
      /^[[:space:]]*Size:[[:space:]]*[0-9]+([.][0-9]+)?[[:space:]]+(MB|GB|TB)/ {
        val = $2; unit = $3
        if (unit == "GB") val *= 1024
        else if (unit == "TB") val *= 1024 * 1024
        sum += val
      }
      END { if (sum > 0) printf "%d", (sum / 1024) + 0.5 }
    ' || true)"
  fi
  if [[ -n "$gb" ]]; then
    printf '%s' "$gb"
    return
  fi
  # MemTotal excludes firmware and kernel reservations; round up to 4 GiB steps for installed RAM.
  awk '/MemTotal/ {
    gib = $2 / (1024 * 1024)
    if (gib <= 2) {
      printf "%d", int(gib + 0.999999)
    } else {
      printf "%d", int((gib / 4) + 0.999999) * 4
    }
  }' /proc/meminfo
}

read_cpu_counts() {
  local cores=""
  local threads=""
  if command -v lscpu >/dev/null 2>&1; then
    local info parsed
    info="$(LC_ALL=C lscpu -p=CORE,SOCKET 2>/dev/null || true)"
    parsed="$(printf '%s\n' "$info" | awk -F, '
      !/^#/ && NF >= 2 && $1 ~ /^[0-9]+$/ && $2 ~ /^[0-9]+$/ {
        pair = $1 "," $2
        if (!(pair in seen)) {
          seen[pair] = 1
          c += 1
        }
        t += 1
      }
      END { if (c > 0 && t > 0) print c, t }
    ' || true)"
    if [[ -n "$parsed" ]]; then
      read -r cores threads <<< "$parsed"
    fi
  fi
  if [[ -z "$threads" ]]; then
    threads="$(nproc)"
  fi
  if [[ -z "$cores" ]]; then
    cores="null"
  fi
  printf '%s %s\n' "$cores" "$threads"
}

read -r cpu_cores cpu_threads <<< "$(read_cpu_counts)"
memory_gb="$(installed_memory_gb)"
system_name="$(uname -s)"
k6_version="$(k6 version | awk '{ print $2 }')"
pg_version="$(docker exec "$CONTAINER_NAME" psql -U shop -d shop -Atc "SHOW server_version;")"

cat > "$RAW_DIR/meta.json" <<EOF
{
  "machine": {
    "cpuCores": ${cpu_cores},
    "cpuThreads": ${cpu_threads},
    "memoryGb": ${memory_gb},
    "system": "${system_name}"
  },
  "k6": "${k6_version}",
  "postgres": "${pg_version}"
}
EOF

node "$SHOP_DIR/load/build-data.mjs" "$RAW_DIR" "$RESULTS_DIR" "$RESULTS_DIR"
cp "$RAW_DIR/plan-slow.json" "$RAW_DIR/plan-fixed.json" "$RESULTS_DIR/"
echo "Done. Compare my-results/run.json with results/run.json."
