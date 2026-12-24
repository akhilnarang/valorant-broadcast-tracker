#!/bin/bash
# Runs every check that CI runs, or only the steps given as arguments, and lists the failed
# ones at the end:
#
#   scripts/check.sh [fmt] [clippy] [doc] [tests] [rules] [commits] [python] [shell] [workflow]
#
# `tests` needs curl and zstd, and the last three steps need uv. The commits after BASE
# (default origin/master) are the pull request.
set -euo pipefail
cd "$(dirname "$0")/.."

# The files git tracks or would add, so that a new file is checked before it is staged.
listed() {
    git ls-files -z --cached --others --exclude-standard "$@"
}

fmt() {
    cargo fmt --all --check
    # The test crates include! this file, so cargo fmt does not see it.
    rustfmt --check --edition 2024 testdata/fixture.rs
}

clippy() {
    cargo clippy --locked --workspace --all-targets -- -D warnings
    cargo clippy --locked -p vbt --no-default-features --all-targets -- -D warnings
    tree=$(cargo tree --locked -p vbt --no-default-features -e normal)
    if grep rten <<<"$tree"; then
        echo "vbt links the model runtime without its scoreboard feature"
        exit 1
    fi
}

doc() {
    RUSTDOCFLAGS="-D warnings" cargo doc --locked --workspace --no-deps --document-private-items
}

tests() {
    scripts/fetch-testdata.sh
    cargo test --locked --workspace
    cargo test --locked -p vbt --no-default-features
}

rules() {
    python3 scripts/repo_rules.py
}

commits() {
    if [ -z "${BASE:-}" ] && ! git rev-parse --verify --quiet origin/master >/dev/null; then
        echo "skipped: there is no origin/master to compare with; set BASE"
        return
    fi
    python3 scripts/repo_rules.py "${BASE:-origin/master}"
}

python() {
    listed '*.py' | xargs -0 uvx ruff@0.16.9 check
    listed '*.py' | xargs -0 uvx ruff@0.16.9 format --check
}

shell() {
    listed '*.sh' | xargs -0 uvx --from shellcheck-py==0.12.0.1 shellcheck
}

workflow() {
    # It runs shellcheck on the `run` lines where it finds one, as on the runners.
    uvx --from actionlint-py==1.7.12.25 --with shellcheck-py==0.12.0.1 actionlint
}

steps=(fmt clippy doc tests rules commits python shell workflow)
for step in "$@"; do
    if [[ " ${steps[*]} " != *" $step "* ]]; then
        echo "no step $step; there are: ${steps[*]}" >&2
        exit 2
    fi
done
if [ $# = 1 ]; then
    "$1"
    exit
fi
failed=()
for step in "${@:-${steps[@]}}"; do
    echo "== $step"
    # A process of its own, so that the step stops at its first failure.
    scripts/check.sh "$step" || failed+=("$step")
done
if [ ${#failed[@]} -gt 0 ]; then
    echo "failed: ${failed[*]}"
    exit 1
fi
