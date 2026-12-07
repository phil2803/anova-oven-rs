#!/usr/bin/env bash

set -euo pipefail

echo "Running cargo fmt --all --check"
cargo fmt --all --check

echo "Running cargo clippy --release -- -D warnings"
cargo clippy --release -- -D warnings

echo "Running cargo test --release --all"
cargo test --release --all

# pico-core's persist tests (the `/health` JSON shape and its worst-case
# size) need its `serde` feature, which nothing in this workspace enables.
echo "Running cargo test --release -p anova-oven-pico-core --features serde"
cargo test --release -p anova-oven-pico-core --features serde

ANOVA_WIFI_SSID=ci-dummy-ssid \
ANOVA_WIFI_PASSWORD=ci-dummy-password \
ANOVA_SERVER_URL=http://192.0.2.1:8080 \
cargo build --release

# anova-oven-pico is a standalone workspace (see its Cargo.toml) targeting
# thumbv6m-none-eabi, so it can't be covered by the `--all` commands above.
# The default feature set is headless (no display), which compiles none of the
# ui-*/display code, so cover fmt + clippy + build for every display config.
echo "Checking anova-oven-pico (thumbv6m-none-eabi)"
(
  cd crates/anova-oven-pico
  cargo fmt --check
  export ANOVA_WIFI_SSID=ci-dummy-ssid \
         ANOVA_WIFI_PASSWORD=ci-dummy-password \
         ANOVA_SERVER_URL=http://192.0.2.1:8080
  # One build per display backend, plus the OLED's SSD1309 controller variant
  # (same backend, different init table — see crates/anova-oven-pico/src/oled.rs).
  for feat in "" "--features ui-lcd" "--features ui-sharp-basic" \
              "--features ui-oled-basic" "--features ui-oled-basic,oled-ssd1309" \
              "--features ui-tft-basic"; do
    cargo clippy --release --no-default-features $feat -- -D warnings
    cargo build --release --no-default-features $feat
  done
)

