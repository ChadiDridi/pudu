#!/bin/sh
# Starts Elasticsearch and Pudu in containers with the same limits, for diff.py and run.py.
#   bench/servers.sh up|down        needs: docker, a built target/release/pudu (or PUDU=path)
set -eu
ES_IMAGE=${ES_IMAGE:-docker.elastic.co/elasticsearch/elasticsearch:9.2.3}
PUDU=${PUDU:-$(pwd)/target/release/pudu}
LIMITS="--cpus ${CPUS:-4} --memory ${MEMORY:-4g}"
case "$1" in
up)
  # shellcheck disable=SC2086
  docker run -d --name pudu-bench-es $LIMITS -p 127.0.0.1:9201:9200 \
    -e discovery.type=single-node -e xpack.security.enabled=false \
    -e cluster.routing.allocation.disk.threshold_enabled=false \
    -e indices.merge.disk.check_interval=0 "$ES_IMAGE"
  printf '[auth]\nallow_anonymous = true\n' >"${TMPDIR:-/tmp}/pudu-bench.toml"
  # shellcheck disable=SC2086
  docker run -d --name pudu-bench-pudu $LIMITS -p 127.0.0.1:9202:9200 \
    -v "$PUDU:/pudu:ro" -v "${TMPDIR:-/tmp}/pudu-bench.toml:/pudu.toml:ro" -v /data \
    ubuntu:24.04 /pudu --config /pudu.toml --data /data --listen 0.0.0.0:9200
  for port in 9201 9202; do
    until curl -fs "http://127.0.0.1:$port/" >/dev/null; do sleep 1; done
  done
  ;;
down) docker rm -fv pudu-bench-es pudu-bench-pudu ;;
esac
