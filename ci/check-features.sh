#!/usr/bin/env bash
# Build the public crate in isolation so workspace feature unification cannot
# accidentally supply a missing dependency.
set -euo pipefail

check_ag2() {
    cargo check --locked --package ag2 --lib --no-default-features "$@"
}

echo 'Checking minimal ag2'
check_ag2
for manifest in crates/providers/ag2-*/Cargo.toml; do
    package=${manifest%/Cargo.toml}
    feature=${package##*/ag2-}
    if [[ $feature == http ]]; then
        continue  # Shared transport, not a model provider.
    fi
    echo "Checking ag2 with $feature"
    check_ag2 --features "$feature"
done
for feature in duckduckgo tavily perplexity; do
    echo "Checking ag2 with $feature"
    check_ag2 --features "$feature"
    dependencies=$(cargo tree --locked -p ag2 --no-default-features --features "$feature" -e normal --prefix none)
    for service in duckduckgo tavily perplexity; do
        if [[ $service != "$feature" && $dependencies == *"ag2-$service "* ]]; then
            echo "$feature unexpectedly enabled $service" >&2
            exit 1
        fi
    done
done
echo 'Checking ag2 with skills'
check_ag2 --features skills
echo 'Checking ag2 with sqlite'
check_ag2 --features sqlite
echo 'Checking ag2 with full'
check_ag2 --features full
