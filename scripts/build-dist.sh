#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DIST_DIR="${DIST_DIR:-$ROOT_DIR/target/dist}"
mkdir -p "$DIST_DIR"

TARGETS=("x86_64-unknown-linux-musl")
if [[ "${BUILD_AARCH64:-1}" == "1" ]]; then
    TARGETS+=("aarch64-unknown-linux-musl")
fi

build_one() {
    local target="$1"
    local arch="${target%%-*}"
    local out_bin="$DIST_DIR/remote-agentsd-linux-${arch}"

    echo "==> Building static remote-agentsd for $target"
    rustup target add "$target" >/dev/null 2>&1 || true

    if command -v cargo-zigbuild >/dev/null 2>&1 && command -v zig >/dev/null 2>&1; then
        RUSTFLAGS="-C target-feature=+crt-static" \
            cargo zigbuild --release --target "$target" -p ra-daemon --bin remote-agentsd
    else
        if [[ "$target" == "x86_64-unknown-linux-musl" ]]; then
            CC="${CC_x86_64_unknown_linux_musl:-musl-gcc}" \
            RUSTFLAGS="-C target-feature=+crt-static" \
                cargo build --release --target "$target" -p ra-daemon --bin remote-agentsd
        elif command -v aarch64-linux-musl-gcc >/dev/null 2>&1; then
            CC_aarch64_unknown_linux_musl=aarch64-linux-musl-gcc \
            CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=aarch64-linux-musl-gcc \
            RUSTFLAGS="-C target-feature=+crt-static" \
                cargo build --release --target "$target" -p ra-daemon --bin remote-agentsd
        else
            echo "WARNING: skipping $target (install cargo-zigbuild + zig or aarch64-linux-musl-gcc)" >&2
            return 0
        fi
    fi

    cp "$ROOT_DIR/target/$target/release/remote-agentsd" "$out_bin"
    chmod 0755 "$out_bin"

    if command -v file >/dev/null 2>&1; then
        local file_info
        file_info="$(file "$out_bin")"
        echo "    $file_info"
        if ! grep -Eq "statically linked|static-pie linked" <<<"$file_info"; then
            echo "ERROR: $out_bin is NOT statically linked!" >&2
            exit 1
        fi
    fi
}

for t in "${TARGETS[@]}"; do
    build_one "$t"
done

(
    cd "$DIST_DIR"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum remote-agentsd-linux-* > SHA256SUMS
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 remote-agentsd-linux-* > SHA256SUMS
    fi
)

echo "==> Artifacts ready in $DIST_DIR:"
ls -lh "$DIST_DIR"
