#!/bin/sh
# V-max installer
#
#   curl -fsSL https://raw.githubusercontent.com/nemakir92/vmax/main/install.sh | sh
#
# Options (flags after `sh -s --`, or environment variables):
#   --version vX.Y.Z   | VMAX_VERSION        install a specific release (default: latest)
#   --dir PATH         | VMAX_INSTALL_DIR    install directory (default: ~/.local/bin)
#   --repo OWNER/NAME  | VMAX_REPO           GitHub repository to download from
#                      | VMAX_DOWNLOAD_BASE  base URL of the release assets (mirror, or file:///dir for offline)
#                      | VMAX_TARGET         override the detected target triple
#   --uninstall                                remove the installed binary
#   VMAX_VERIFY_ATTESTATION=1                 also verify the GitHub build-provenance attestation (needs gh)
#
# Every download is verified against its published SHA-256 checksum before anything is installed.
# No sudo is needed for the default install location.

set -eu

REPO="${VMAX_REPO:-nemakir92/vmax}"
VERSION="${VMAX_VERSION:-latest}"
INSTALL_DIR="${VMAX_INSTALL_DIR:-$HOME/.local/bin}"
BASE="${VMAX_DOWNLOAD_BASE:-}"
UNINSTALL=0

while [ $# -gt 0 ]; do
  case "$1" in
    --version) VERSION="$2"; shift 2 ;;
    --dir) INSTALL_DIR="$2"; shift 2 ;;
    --repo) REPO="$2"; shift 2 ;;
    --uninstall) UNINSTALL=1; shift ;;
    -h|--help) sed -n '2,16p' "$0" 2>/dev/null || true; exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 2 ;;
  esac
done

if [ -t 1 ]; then B="$(printf '\033[1m')"; G="$(printf '\033[32m')"; Y="$(printf '\033[33m')"; R="$(printf '\033[31m')"; N="$(printf '\033[0m')"; else B=""; G=""; Y=""; R=""; N=""; fi
info() { printf '%s▲%s %s\n' "$B" "$N" "$*"; }
warn() { printf '%s!%s %s\n' "$Y" "$N" "$*" >&2; }
die()  { printf '%serror:%s %s\n' "$R" "$N" "$*" >&2; exit 1; }

if [ "$UNINSTALL" = 1 ]; then
  rm -f "$INSTALL_DIR/vmax" && info "removed $INSTALL_DIR/vmax"
  info "your settings, sessions and memory remain in ~/.vmax (delete it manually if you want them gone)"
  exit 0
fi

# ---- platform detection -------------------------------------------------------------
os="$(uname -s)"; arch="$(uname -m)"
case "$os" in
  Linux)  os_part="unknown-linux-musl" ;;
  Darwin) os_part="apple-darwin" ;;
  MINGW*|MSYS*|CYGWIN*) die "native Windows is not supported yet — install inside WSL2 (wsl --install), then rerun this command there" ;;
  *) die "unsupported OS: $os" ;;
esac
case "$arch" in
  x86_64|amd64) arch_part="x86_64" ;;
  aarch64|arm64) arch_part="aarch64" ;;
  *) die "unsupported CPU architecture: $arch" ;;
esac
# Rosetta: prefer the native arm64 build on Apple Silicon.
if [ "$os" = Darwin ] && [ "$arch_part" = x86_64 ] && [ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = 1 ]; then
  arch_part="aarch64"
fi
TARGET="${VMAX_TARGET:-${arch_part}-${os_part}}"
ASSET="vmax-${TARGET}.tar.gz"

if [ -z "$BASE" ]; then
  if [ "$VERSION" = latest ]; then
    BASE="https://github.com/${REPO}/releases/latest/download"
  else
    case "$VERSION" in v*|cloud-v*) ;; *) VERSION="v$VERSION" ;; esac
    BASE="https://github.com/${REPO}/releases/download/${VERSION}"
  fi
fi

# ---- tools --------------------------------------------------------------------------
if command -v curl >/dev/null 2>&1; then
  fetch() { curl --proto '=https' --tlsv1.2 -fsSL --retry 3 -o "$2" "$1" 2>/dev/null || curl -fsSL --retry 3 -o "$2" "$1" 2>/dev/null; }
elif command -v wget >/dev/null 2>&1; then
  fetch() { wget -q -O "$2" "$1"; }
else
  die "curl or wget is required"
fi
if command -v sha256sum >/dev/null 2>&1; then
  sha256() { sha256sum "$1" | awk '{print $1}'; }
elif command -v shasum >/dev/null 2>&1; then
  sha256() { shasum -a 256 "$1" | awk '{print $1}'; }
else
  die "sha256sum or shasum is required to verify the download"
fi
command -v tar >/dev/null 2>&1 || die "tar is required"

TMP="$(mktemp -d 2>/dev/null || mktemp -d -t vmax)"
trap 'rm -rf "$TMP"' EXIT INT TERM

# ---- download + verify --------------------------------------------------------------
info "downloading V-max ($VERSION) for $TARGET"
fetch "$BASE/$ASSET" "$TMP/$ASSET" || die "download failed: $BASE/$ASSET
  (is there a published release for $TARGET? set VMAX_REPO / --version if needed)"
fetch "$BASE/$ASSET.sha256" "$TMP/$ASSET.sha256" || die "checksum file missing: $BASE/$ASSET.sha256 — refusing to install unverified binary"

expected="$(awk '{print $1}' "$TMP/$ASSET.sha256" | tr 'A-F' 'a-f')"
actual="$(sha256 "$TMP/$ASSET")"
[ -n "$expected" ] && [ "$expected" = "$actual" ] || die "checksum mismatch for $ASSET
  expected: $expected
  actual:   $actual"
info "checksum verified ${G}✓${N}"

# Optional: prove the archive came from this repository's release workflow (GitHub attestation).
if [ "${VMAX_VERIFY_ATTESTATION:-}" = 1 ]; then
  command -v gh >/dev/null 2>&1 || die "VMAX_VERIFY_ATTESTATION=1 needs the GitHub CLI (gh), logged in"
  gh attestation verify "$TMP/$ASSET" --repo "$REPO" >/dev/null 2>&1 || die "build provenance could not be verified for $ASSET — not installing"
  info "build provenance verified ${G}✓${N}"
fi

tar -xzf "$TMP/$ASSET" -C "$TMP"
BIN="$(find "$TMP" -type f -name vmax | head -n 1)"
[ -n "$BIN" ] || die "archive does not contain a 'vmax' binary"

# ---- install ------------------------------------------------------------------------
mkdir -p "$INSTALL_DIR" || die "cannot create $INSTALL_DIR (try --dir or VMAX_INSTALL_DIR)"
[ -w "$INSTALL_DIR" ] || die "$INSTALL_DIR is not writable (choose another --dir; avoid installing with sudo)"
chmod 0755 "$BIN"
mv -f "$BIN" "$INSTALL_DIR/vmax.tmp.$$"
mv -f "$INSTALL_DIR/vmax.tmp.$$" "$INSTALL_DIR/vmax"   # atomic replace
if [ "$os" = Darwin ]; then xattr -d com.apple.quarantine "$INSTALL_DIR/vmax" 2>/dev/null || true; fi

ver="$("$INSTALL_DIR/vmax" --version 2>/dev/null || echo "vmax (version unknown)")"
info "installed ${G}${ver}${N} to $INSTALL_DIR/vmax"

# ---- point out commands from before a rename (V-max was called Ved, and before that Venus Code)
# V-max does not use their settings or keys. We only mention them; removing them is your call.
for oldname in ved venus; do
  old="$INSTALL_DIR/$oldname"
  if [ -x "$old" ] && "$old" --version 2>/dev/null | grep -q "^$oldname "; then
    warn "the old '$oldname' command is still installed. V-max does not use its settings or keys."
    warn "  to remove it and its data:  rm $old && rm -rf ~/.$oldname"
  fi
done

# ---- PATH + recommended dependencies ------------------------------------------------
case ":$PATH:" in
  *":$INSTALL_DIR:"*) ;;
  *)
    shell_rc="$HOME/.profile"
    case "${SHELL:-}" in */zsh) shell_rc="$HOME/.zshrc" ;; */bash) shell_rc="$HOME/.bashrc" ;; esac
    warn "$INSTALL_DIR is not on your PATH. Add it with:"
    printf '    echo '\''export PATH="%s:$PATH"'\'' >> %s && . %s\n' "$INSTALL_DIR" "$shell_rc" "$shell_rc" >&2
    ;;
esac

missing=""
command -v git >/dev/null 2>&1 || missing="$missing git"
command -v rg  >/dev/null 2>&1 || missing="$missing ripgrep"
if [ "$os" = Linux ] && ! command -v bwrap >/dev/null 2>&1; then missing="$missing bubblewrap"; fi
if [ -n "$missing" ]; then
  warn "recommended packages missing:$missing"
  if [ "$os" = Linux ]; then
    if command -v apt-get >/dev/null 2>&1; then printf '    sudo apt-get install -y%s\n' "$missing" >&2
    elif command -v dnf >/dev/null 2>&1; then printf '    sudo dnf install -y%s\n' "$missing" >&2
    elif command -v pacman >/dev/null 2>&1; then printf '    sudo pacman -S%s\n' "$missing" >&2
    fi
    case "$missing" in *bubblewrap*) warn "without bubblewrap, shell commands run without the OS sandbox and bypass mode is disabled" ;; esac
  else
    printf '    brew install%s\n' "$missing" >&2
  fi
fi

printf '\n%sNext:%s\n  export ANTHROPIC_API_KEY=...   %s# or OPENAI_API_KEY, or use a local model: vmax -m ollama/qwen2.5-coder:32b%s\n  vmax doctor\n  cd your-project && vmax\n' "$B" "$N" "$Y" "$N"
