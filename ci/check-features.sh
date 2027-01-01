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
echo 'Checking ag2 with sqlite'
check_ag2 --features sqlite
echo 'Checking ag2 with full'
check_ag2 --features full
