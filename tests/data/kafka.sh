#!/bin/bash
# Fills topics with the tools of Apache Kafka, one for each kind of compression. Runs in its container.
set -e
cd /opt/kafka/bin
at=(--bootstrap-server localhost:9092)
seq 0 2999 | sed 's/.*/{"n":&,"text":"some words that are the same everywhere"}/' > /tmp/lines
for t in java-none java-gzip java-snappy java-lz4 java-zstd shared; do
  ./kafka-topics.sh "${at[@]}" --create --if-not-exists --topic $t --partitions 6 &
done
wait
for z in gzip snappy lz4 zstd; do
  sed 's/^{"n":\([0-9]*\)/\1\t&/' /tmp/lines | ./kafka-console-producer.sh "${at[@]}" --topic java-$z \
    --compression-codec $z --property parse.key=true &
done
# With transactions there is something between the messages.
./kafka-producer-perf-test.sh --topic java-none --num-records 3000 --throughput 20000 \
  --payload-file /tmp/lines --producer-props bootstrap.servers=localhost:9092 \
  --transactional-id pudu --transaction-duration-ms 20 &
wait
