#!/usr/bin/env bash
set -euxo pipefail

cargo test --locked --all-targets
cargo test --locked --manifest-path vendor/embassy-usb-synopsys-otg-0.4.0/Cargo.toml --features host --lib
cargo fmt --all --check
cargo fmt --check --manifest-path firmware/Cargo.toml
cargo check --locked --lib
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked -p hidshift-client -p hidshift-manager-ui
cargo test --locked -p hidshiftctl
cargo test --locked -p hidshift-companion --no-default-features
cargo test --locked -p hidshift-e2e --all-targets
cargo test --locked -p hidshift-mirror-runner --all-targets
cargo test --locked -p hidshift-web
cargo check --locked -p hidshift-web --target wasm32-unknown-unknown
python3 -m unittest discover -s tools/release -p 'test_*.py'
