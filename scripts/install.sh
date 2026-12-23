#!/usr/bin/env bash
# Install the latest Prloom release binary (Linux/macOS).
#
# Downloads the archive for this OS/arch from the GitHub Release, verifies
# its SHA-256 against the release's checksums.txt, and installs `prloom`
# without sudo or prompts. Safe to re-run: the same version is overwritten.
#
# Environment overrides:
#   PRLOOM_VERSION     release tag to install (default: latest release)
#   PRLOOM_PREFIX      install into <prefix>/bin (overrides XDG_BIN_HOME)
#   PRLOOM_BASE_URL    release download base URL (used by tests)
#   XDG_BIN_HOME       install directory (default: ~/.local/bin)

set -euo pipefail

repo_url="https://github.com/LWWZH/prloom"
prefix="${PRLOOM_PREFIX:-}"
version="${PRLOOM_VERSION:-}"
base_url="${PRLOOM_BASE_URL:-}"

usage() {
    cat <<'EOF'
Usage: install.sh [--prefix <dir>] [--help]

Install the latest Prloom release binary for this OS/architecture.

Options:
  --prefix <dir>   Install into <dir>/bin instead of $XDG_BIN_HOME or ~/.local/bin
  --help           Show this help

Environment:
  PRLOOM_VERSION   Release tag to install (default: latest release)
  PRLOOM_PREFIX    Same as --prefix
  PRLOOM_BASE_URL  Release download base URL (used by tests)
  XDG_BIN_HOME     Install directory (default: ~/.local/bin)
EOF
}

die() {
    printf 'error: %s\n' "$1" >&2
    exit 1
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --prefix)
            [ "$#" -ge 2 ] || die "--prefix needs a directory argument"
            prefix="$2"
            shift 2
            ;;
        --prefix=*)
            prefix="${1#--prefix=}"
            [ -n "$prefix" ] || die "--prefix needs a directory argument"
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            printf 'error: unknown argument: %s\n' "$1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

# --- Platform -----------------------------------------------------------------

os_raw="$(uname -s)"
arch_raw="$(uname -m)"

case "$os_raw" in
    Linux)  target_os="unknown-linux-gnu" ;;
    Darwin) target_os="apple-darwin" ;;
    *)      die "no prebuilt Prloom binary for OS '$os_raw' (only Linux and macOS are supported). Try: cargo install prloom" ;;
esac

case "$arch_raw" in
    x86_64|amd64) arch="x86_64" ;;
    aarch64|arm64) arch="aarch64" ;;
    *)      die "no prebuilt Prloom binary for architecture '$arch_raw'. Try: cargo install prloom" ;;
esac

target="${arch}-${target_os}"
asset="prloom-${target}.tar.gz"

# The gnu targets are dynamically linked against glibc; musl-based systems
# (e.g. Alpine) need a source build instead of the prebuilt binary.
if [ "$target_os" = "unknown-linux-gnu" ] && command -v ldd >/dev/null 2>&1; then
    ldd_version="$(ldd --version 2>&1 || true)"
    case "$ldd_version" in
        *musl*|*Musl*|*MUSL*) die "no prebuilt Prloom binary for musl-based Linux (the release binaries need glibc). Try: cargo install prloom" ;;
    esac
fi

# --- Download helpers ---------------------------------------------------------

if command -v curl >/dev/null 2>&1; then
    download() { curl -fsSL --retry 3 -o "$2" "$1"; }
elif command -v wget >/dev/null 2>&1; then
    download() { wget -q -O "$2" "$1"; }
else
    die "neither curl nor wget was found on PATH; install one and re-run, or use: cargo install prloom"
fi

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        die "neither sha256sum nor shasum was found on PATH; cannot verify the download. Try: cargo install prloom"
    fi
}

# --- Resolve download location ------------------------------------------------

if [ -z "$base_url" ]; then
    if [ -n "$version" ]; then
        case "$version" in
            */*|*..*) die "invalid PRLOOM_VERSION: $version" ;;
        esac
        base_url="${repo_url}/releases/download/${version}"
    else
        base_url="${repo_url}/releases/latest/download"
    fi
fi
while [ "$base_url" != "${base_url%/}" ]; do
    base_url="${base_url%/}"
done

if [ -n "$prefix" ]; then
    install_bin="${prefix}/bin"
elif [ -n "${XDG_BIN_HOME:-}" ]; then
    install_bin="$XDG_BIN_HOME"
elif [ -n "${HOME:-}" ]; then
    install_bin="${HOME}/.local/bin"
else
    die "HOME is not set and no --prefix/PRLOOM_PREFIX was given; cannot choose an install directory"
fi

# --- Download and verify ------------------------------------------------------

tmp_dir="$(mktemp -d)"
trap 'rm -rf "$tmp_dir"' EXIT

printf 'Downloading %s...\n' "$asset"
download "${base_url}/${asset}" "${tmp_dir}/${asset}" \
    || die "failed to download ${base_url}/${asset} (is there a release asset for ${target}? see ${repo_url}/releases)"
download "${base_url}/checksums.txt" "${tmp_dir}/checksums.txt" \
    || die "failed to download ${base_url}/checksums.txt (prebuilt installs need a release that publishes checksums.txt)"

expected="$(awk -v asset="$asset" '
    {
        name = $NF
        sub(/^\*/, "", name)
        if (name == asset) { print $1; found = 1 }
    }
    END { exit !found }
' "${tmp_dir}/checksums.txt")" \
    || die "${asset} is not listed in checksums.txt; refusing to install an unverified download"

expected="$(printf '%s' "$expected" | tr '[:upper:]' '[:lower:]')"
actual="$(sha256_of "${tmp_dir}/${asset}" | tr '[:upper:]' '[:lower:]')"

if [ "$actual" != "$expected" ]; then
    die "checksum mismatch for ${asset}: expected ${expected}, got ${actual}. Refusing to install."
fi
printf 'Checksum verified.\n'

# --- Extract and install ------------------------------------------------------

mkdir -p "${tmp_dir}/extract"
tar -xzf "${tmp_dir}/${asset}" -C "${tmp_dir}/extract"
binary="${tmp_dir}/extract/prloom-${target}/prloom"
[ -f "$binary" ] || die "unexpected archive layout: ${binary} not found"

mkdir -p "$install_bin" \
    || die "could not create ${install_bin} (permission denied? re-run with --prefix <writable-dir>; this script never uses sudo)"

tmp_dest="${install_bin}/.prloom.install.$$"
dest="${install_bin}/prloom"
cp "$binary" "$tmp_dest" \
    || die "could not copy the binary into ${install_bin} (permission denied? re-run with --prefix <writable-dir>)"
chmod 0755 "$tmp_dest"

# Verify the binary runs before replacing anything at the destination, so
# an incompatible binary (e.g. wrong libc) cannot clobber a working install.
if ! version_output="$("$tmp_dest" --version 2>/dev/null)"; then
    rm -f "$tmp_dest"
    die "the downloaded binary does not run on this machine (incompatible libc or architecture). Nothing was installed; try: cargo install prloom"
fi
mv -f "$tmp_dest" "$dest"

printf 'Installed %s to %s\n' "$version_output" "$dest"

case ":${PATH}:" in
    *":${install_bin}:"*) ;;
    *) printf 'Note: %s is not on your PATH. Add it (e.g. export PATH="%s:%s") to run prloom.\n' "$install_bin" "$install_bin" "\$PATH" ;;
esac
