#!/usr/bin/env sh
# Install chrome_lens_ocr on macOS or Linux from GitHub Releases.
set -eu

REPO="bropines/chrome-lens-rs"
VERSION="${1:-latest}"
INSTALL_DIR="${INSTALL_DIR:-$HOME/.local/bin}"

OS="$(uname -s)"
ARCH="$(uname -m)"

case "${OS}:${ARCH}" in
  Darwin:arm64)          TARGET="aarch64-apple-darwin" ;;
  Darwin:x86_64)         TARGET="x86_64-apple-darwin" ;;
  Linux:x86_64)          TARGET="x86_64-unknown-linux-gnu" ;;
  Linux:aarch64|Linux:arm64) TARGET="aarch64-unknown-linux-gnu" ;;
  *)
    echo "Unsupported platform: ${OS} ${ARCH}" >&2
    exit 1
    ;;
esac

if [ "$VERSION" = "latest" ]; then
  TAG="$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" | sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -n 1)"
  if [ -z "$TAG" ]; then
    echo "Could not resolve latest release tag for ${REPO}." >&2
    exit 1
  fi
else
  TAG="$VERSION"
fi

ARCHIVE="chrome_lens_ocr-${TAG}-${TARGET}.tar.gz"
BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

echo "Downloading ${ARCHIVE}..."
curl -fsSL "${BASE_URL}/${ARCHIVE}" -o "${TMP_DIR}/${ARCHIVE}"
if curl -fsSL "${BASE_URL}/${ARCHIVE}.sha256" -o "${TMP_DIR}/${ARCHIVE}.sha256" 2>/dev/null; then
  if command -v sha256sum >/dev/null 2>&1; then
    (cd "$TMP_DIR" && sha256sum -c "${ARCHIVE}.sha256")
  elif command -v shasum >/dev/null 2>&1; then
    EXPECTED="$(awk '{print $1}' "${TMP_DIR}/${ARCHIVE}.sha256")"
    ACTUAL="$(shasum -a 256 "${TMP_DIR}/${ARCHIVE}" | awk '{print $1}')"
    if [ "$EXPECTED" != "$ACTUAL" ]; then
      echo "SHA-256 mismatch: expected ${EXPECTED}, got ${ACTUAL}" >&2
      exit 1
    fi
  fi
fi

tar -xzf "${TMP_DIR}/${ARCHIVE}" -C "$TMP_DIR"
mkdir -p "$INSTALL_DIR"
install -m 0755 "${TMP_DIR}/chrome_lens_ocr-${TAG}-${TARGET}/chrome_lens_ocr" "${INSTALL_DIR}/chrome_lens_ocr"
echo "Installed ${INSTALL_DIR}/chrome_lens_ocr (${TAG})"
