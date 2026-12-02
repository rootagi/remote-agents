#!/usr/bin/env sh
set -eu

REPO="${REMOTE_AGENTS_REPO:-rootagi/remote-agents}"
VERSION="${REMOTE_AGENTS_VERSION:-latest}"
PREFIX="${REMOTE_AGENTS_PREFIX:-$HOME/.local}"
BIN_DIR="$PREFIX/bin"
SHARE_DIR="$PREFIX/share/remote-agents"

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS" in
    Linux)  os_slug="linux" ;;
    Darwin) os_slug="darwin" ;;
    *)
        echo "Unsupported OS: $OS (expected Linux or Darwin)" >&2
        exit 1
        ;;
esac

case "$ARCH" in
    x86_64|amd64)   arch_slug="x86_64" ;;
    aarch64|arm64)  arch_slug="aarch64" ;;
    *)
        echo "Unsupported architecture: $ARCH (expected x86_64 or aarch64)" >&2
        exit 1
        ;;
esac

if [ "$os_slug" = "linux" ] && [ "$arch_slug" = "aarch64" ]; then
    echo "Prebuilt client archives are currently published for linux-x86_64, darwin-x86_64, darwin-aarch64, and windows-x86_64." >&2
    echo "On Linux aarch64, build from source with: cargo build --release --bins" >&2
    exit 1
fi

ARCHIVE="remote-agents-${os_slug}-${arch_slug}.tar.gz"
if [ "$VERSION" = "latest" ]; then
    BASE_URL="https://github.com/${REPO}/releases/latest/download"
else
    BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

echo "Downloading ${ARCHIVE} from ${BASE_URL}..."
curl -fsSL "${BASE_URL}/${ARCHIVE}" -o "${TMP_DIR}/${ARCHIVE}"
curl -fsSL "${BASE_URL}/SHA256SUMS" -o "${TMP_DIR}/SHA256SUMS"

expected_sha="$(awk -v f="$ARCHIVE" '$2 == f || $2 == ("*" f) { print $1; exit }' "${TMP_DIR}/SHA256SUMS")"
if [ -z "$expected_sha" ]; then
    echo "ERROR: checksum entry for ${ARCHIVE} not found in SHA256SUMS" >&2
    exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
    actual_sha="$(sha256sum "${TMP_DIR}/${ARCHIVE}" | awk '{print $1}')"
elif command -v shasum >/dev/null 2>&1; then
    actual_sha="$(shasum -a 256 "${TMP_DIR}/${ARCHIVE}" | awk '{print $1}')"
else
    echo "ERROR: neither sha256sum nor shasum found" >&2
    exit 1
fi

if [ "$actual_sha" != "$expected_sha" ]; then
    echo "ERROR: SHA-256 mismatch for ${ARCHIVE} (expected ${expected_sha}, got ${actual_sha})" >&2
    exit 1
fi

mkdir -p "$BIN_DIR" "$SHARE_DIR"
tar -xzf "${TMP_DIR}/${ARCHIVE}" -C "${TMP_DIR}"

install -m 0755 "${TMP_DIR}/remote-agents" "${BIN_DIR}/remote-agents"
for daemon in "${TMP_DIR}"/share/remote-agents/remote-agentsd-linux-*; do
    if [ -f "$daemon" ]; then
        install -m 0755 "$daemon" "${SHARE_DIR}/$(basename "$daemon")"
    fi
done

echo ""
echo "Installed remote-agents -> ${BIN_DIR}/remote-agents"
echo "Installed static Linux daemons -> ${SHARE_DIR}/"
case ":${PATH}:" in
    *":${BIN_DIR}:"*) ;;
    *)
        echo ""
        echo "Add ${BIN_DIR} to your PATH:"
        echo "  export PATH=\"${BIN_DIR}:\$PATH\""
        ;;
esac
