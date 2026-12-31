#!/bin/sh
# Run from the xapi-rs root. Keep both executables on the same stable compiler.
set -eu
baseline=1e41d847a2b4ca53dec8c36cc62c0cc8ea678bbe
root=$PWD
dest=${1:-"$root/target/measurements"}
mkdir -p "$dest"
dest=$(cd "$dest" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
git archive "$baseline" | tar -xf - -C "$tmp"
cp -R crates/xapi/benches crates/xapi/Cargo.toml "$tmp/crates/xapi/"
rustc -Vv > "$dest/compiler.txt"
for phase in baseline optimized; do
    if [ "$phase" = baseline ]; then cd "$tmp"; else cd "$root"; fi
    mkdir -p "$dest/$phase" "$tmp/wire-$phase"
    WIRE_DIR="$tmp/wire-$phase" cargo bench --offline --locked -p xplatform-dataset --bench allocations > "$dest/$phase/allocations.csv"
    cargo bench --offline --locked -p xplatform-dataset --bench throughput > "$dest/$phase/throughput.csv"
    rustc -Vv | diff "$dest/compiler.txt" -
done
diff -rq "$tmp/wire-baseline" "$tmp/wire-optimized"
cargo bench --offline --locked -p xapi-http --features tokio --bench paths > "$dest/optimized/paths.csv"
cargo bench --offline --locked -p xplatform-dataset --bench buffers > "$dest/optimized/buffers.csv"
