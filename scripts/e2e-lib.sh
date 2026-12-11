# Helpers shared by scripts/e2e*.sh. Callers set `surf` before sourcing.

run() {
    local rc=0 out
    out=$("$surf" "$@" 2>&1) || rc=$?
    printf '%s' "$out"
    if ((rc != 0)); then printf '\n[surf %s exited %d]' "$*" "$rc"; fi
}

failures=0
check() {
    local name=$1 out=$2 needle=$3 mode=${4:-contains}
    if [[ $mode == contains && $out == *"$needle"* ]] || [[ $mode == absent && $out != *"$needle"* ]]; then
        echo "ok   $name"
    else
        echo "FAIL $name: expected output to be $mode \"$needle\""
        echo "$out" | sed 's/^/     | /'
        failures=$((failures + 1))
    fi
}

finish() {
    if ((failures > 0)); then
        echo "$failures e2e check(s) failed"
        exit 1
    fi
    echo "all e2e checks passed"
}
