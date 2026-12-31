#!/usr/bin/env bash
# GitHub queues jobs. Only Bencher guests execute the workloads.
set -euo pipefail
batch="$GITHUB_RUN_ID-$GITHUB_RUN_ATTEMPT"
case "$SUITE" in
    check) echo 'check 1' >plan.txt ;;
    all) python3 benchmarks/report.py plan all | jq -r '.include[] | "\(.kind) \(.replica)"' >plan.txt ;;
    *) exit 2 ;;
esac

while read -r kind replica; do
    name="$kind-$replica"
    "$RUNNER_TEMP/bencher" run --detach --quiet --format json --project roka --branch master --hash "$GITHUB_SHA" \
        --testbed "roka-linux-$BENCH_SPEC" --spec "$BENCH_SPEC" --image "$IMAGE" \
        --env "KIND=$kind" --env "REPLICA=$replica" --env "REVISION=$GITHUB_SHA" \
        --env "BATCH=$batch" --env "BENCH_SPEC=$BENCH_SPEC" \
        --artifact "$name.json" --job-timeout 300 --adapter json </dev/null >report.json
    id=$(jq -er '.uuid' report.json)
    echo "- [$name.json](https://bencher.dev/perf/roka/reports/$id)" >> "$GITHUB_STEP_SUMMARY"
    # Wait for this guest before spending time on the next replica.
    job=$(jq -er '.job' report.json)
    echo "Waiting for $name on Bencher (job $job)"
    "$RUNNER_TEMP/bencher" run --project roka --job "$job" --job-timeout 1800 </dev/null
done <plan.txt
