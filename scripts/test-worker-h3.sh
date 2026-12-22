#!/usr/bin/env bash
# End-to-end local test for the HTTP/3 Workers (quinn and/or quiche) over node:dgram.
# Starts `wrangler dev` with local UDP ingress + udp_egress and exercises:
#   - HTTP GET /health
#   - Inbound HTTP/3: GET /, GET /health, POST /echo, 404, and concurrent clients
#   - Outbound HTTP/3: GET /client (dials cloudflare-quic.com via node:dgram)
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TARGET="${1:-both}"

find_h3_curl() {
  for candidate in "${CURL:-}" /opt/homebrew/opt/curl/bin/curl /usr/local/opt/curl/bin/curl "$(command -v curl || true)"; do
    if [ -n "$candidate" ] && [ -x "$candidate" ] && "$candidate" --version 2>/dev/null | grep -q 'HTTP3'; then
      echo "$candidate"
      return 0
    fi
  done
  echo "error: curl with HTTP/3 support is required (on macOS: brew install curl)." >&2
  exit 1
}

CURL_BIN="$(find_h3_curl)"
echo "Using HTTP/3 curl: $CURL_BIN ($("$CURL_BIN" --version | head -n 1))"

test_worker() {
  local name="$1" dir="$2" http_port="$3" udp_port="$4" expected_stack="$5"
  local log="/tmp/wrangler-test-${name}.log"
  rm -f "$log"

  echo ""
  echo "==> Testing $name Worker (HTTP :$http_port, UDP/HTTP3 :$udp_port)"
  (cd "$dir" && npx wrangler dev >"$log" 2>&1) &
  local wpid=$!
  trap 'kill $wpid 2>/dev/null || true; wait $wpid 2>/dev/null || true' RETURN

  local ready=0
  for _ in $(seq 1 180); do
    if "$CURL_BIN" -sf "http://127.0.0.1:${http_port}/health" >/dev/null 2>&1; then
      ready=1
      break
    fi
    if ! kill -0 "$wpid" 2>/dev/null; then
      echo "error: wrangler dev exited early for $name:" >&2
      cat "$log" >&2
      return 1
    fi
    sleep 0.5
  done
  if [ "$ready" -ne 1 ]; then
    echo "error: timed out waiting for $name wrangler dev:" >&2
    cat "$log" >&2
    return 1
  fi

  local http_health
  http_health="$("$CURL_BIN" -sf "http://127.0.0.1:${http_port}/health")"
  echo "  HTTP  GET /health -> $http_health"
  echo "$http_health" | grep -q "\"stack\":\"$expected_stack\""
  echo "$http_health" | grep -q '"transport":"node:dgram"'

  local h3_root
  h3_root="$("$CURL_BIN" --http3-only -k -sf --max-time 10 "https://127.0.0.1:${udp_port}/")"
  echo "  HTTP3 GET /       -> $h3_root"
  echo "$h3_root" | grep -q '"protocol":"HTTP/3"'
  echo "$h3_root" | grep -q "\"stack\":\"$expected_stack\""

  local h3_health
  h3_health="$("$CURL_BIN" --http3-only -k -sf --max-time 10 "https://127.0.0.1:${udp_port}/health")"
  echo "  HTTP3 GET /health -> $h3_health"
  echo "$h3_health" | grep -q '"ok":true'

  local payload="hello-http3-${name}-payload"
  local h3_echo
  h3_echo="$("$CURL_BIN" --http3-only -k -sf --max-time 10 -X POST -d "$payload" "https://127.0.0.1:${udp_port}/echo")"
  echo "  HTTP3 POST /echo  -> $h3_echo"
  if [ "$h3_echo" != "$payload" ]; then
    echo "error: echo mismatch: expected '$payload', got '$h3_echo'" >&2
    return 1
  fi

  local h3_404_code
  h3_404_code="$("$CURL_BIN" --http3-only -k -s --max-time 10 -o /dev/null -w '%{http_code}' "https://127.0.0.1:${udp_port}/does-not-exist")"
  echo "  HTTP3 GET /404    -> status $h3_404_code"
  if [ "$h3_404_code" != "404" ]; then
    echo "error: expected 404, got $h3_404_code" >&2
    return 1
  fi

  # Concurrent inbound HTTP/3 clients over the shared node:dgram socket
  local tmp_a="/tmp/h3-conc-${name}-a" tmp_b="/tmp/h3-conc-${name}-b"
  "$CURL_BIN" --http3-only -k -sf --max-time 10 -X POST -d "conc-a-${name}" "https://127.0.0.1:${udp_port}/echo" >"$tmp_a" &
  local p1=$!
  "$CURL_BIN" --http3-only -k -sf --max-time 10 -X POST -d "conc-b-${name}" "https://127.0.0.1:${udp_port}/echo" >"$tmp_b" &
  local p2=$!
  wait "$p1" "$p2"
  test "$(cat "$tmp_a")" = "conc-a-${name}"
  test "$(cat "$tmp_b")" = "conc-b-${name}"
  rm -f "$tmp_a" "$tmp_b"
  echo "  HTTP3 concurrent  -> PASS (2 concurrent clients)"

  # Outbound HTTP/3 client via GET /client over node:dgram (udp_egress)
  local cf_ip client_url client_resp
  cf_ip="$(dig +short A cloudflare-quic.com 2>/dev/null | head -n 1 || true)"
  client_url="http://127.0.0.1:${http_port}/client?host=cloudflare-quic.com"
  if [ -n "$cf_ip" ]; then
    client_url="${client_url}&ip=${cf_ip}"
  fi
  client_resp="$("$CURL_BIN" -sf --max-time 25 "$client_url")"
  echo "  HTTP  GET /client -> $client_resp"
  echo "$client_resp" | grep -q '"ok":true'
  echo "$client_resp" | grep -q '"status":200'

  kill "$wpid" 2>/dev/null || true
  wait "$wpid" 2>/dev/null || true
  trap - RETURN
  echo "PASS: $name Worker HTTP/3 (inbound + outbound over node:dgram) verified!"
}

case "$TARGET" in
  quinn)
    test_worker quinn "$REPO/workers/quinn-h3" 8787 4433 quinn
    ;;
  quiche)
    test_worker quiche "$REPO/workers/quiche-h3" 8788 4434 quiche
    ;;
  both)
    test_worker quinn "$REPO/workers/quinn-h3" 8787 4433 quinn
    test_worker quiche "$REPO/workers/quiche-h3" 8788 4434 quiche
    ;;
  *)
    echo "usage: $0 [quinn|quiche|both]" >&2
    exit 2
    ;;
esac
