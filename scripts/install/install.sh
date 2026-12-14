#!/bin/sh
set -eu

DEFAULT_REPO="jeesonwang/tandrio"
REPO="${TANDRIO_REPO:-${DEFAULT_REPO}}"
INSTALL_DIR="${TANDRIO_INSTALL_DIR:-${HOME}/.local/bin}"
REQUESTED_VERSION="${TANDRIO_VERSION:-}"
BUILD_FROM_SOURCE=0
TMP_DIR=""

usage() {
  cat <<'EOF'
Tandrio installer (macOS / Linux)

Usage:
  install.sh [OPTIONS]

Options:
  -v, --version, --ref <TAG>   Install a specific release tag (e.g. v0.1.0 or 0.1.0)
  -d, --dir <DIR>              Install binaries into DIR (default: ~/.local/bin)
      --repo <OWNER/REPO>      GitHub repository slug (default: $TANDRIO_REPO)
      --source                 Clone and build from source via cargo install --locked
  -h, --help                   Show this help message and exit

Environment overrides:
  TANDRIO_REPO                 GitHub repository slug (OWNER/REPO)
  TANDRIO_INSTALL_DIR          Target install directory (default: ~/.local/bin)
  TANDRIO_RELEASE_BASE_URL     Custom release download base URL (for mirrors/tests)
  TANDRIO_SOURCE_URL           Custom git clone URL for --source mode
EOF
}

log() {
  printf '%s\n' "$*" >&2
}

die() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

cleanup() {
  if [ -n "${TMP_DIR}" ] && [ -d "${TMP_DIR}" ]; then
    rm -rf "${TMP_DIR}"
  fi
}

trap cleanup EXIT INT TERM

require_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    die "required command '$1' was not found in PATH"
  fi
}

validate_tag() {
  tag="$1"
  case "${tag}" in
    ""|-*|.*|*..*|*/*|*\\*)
      return 1
      ;;
    *[!A-Za-z0-9._+-]*)
      return 1
      ;;
  esac
  return 0
}

normalize_tag() {
  raw="$1"
  if ! validate_tag "${raw}"; then
    die "invalid version/tag '${raw}'"
  fi
  case "${raw}" in
    v*) printf '%s\n' "${raw}" ;;
    *) printf 'v%s\n' "${raw}" ;;
  esac
}

validate_repo() {
  slug="$1"
  case "${slug}" in
    "<owner>/tandrio"|"")
      return 1
      ;;
    *..*|/*|*/|*\\*|*[!A-Za-z0-9._/-]*)
      return 1
      ;;
    */*)
      return 0
      ;;
    *)
      return 1
      ;;
  esac
}

detect_target() {
  os_name="${TANDRIO_OS:-$(uname -s)}"
  arch_name="${TANDRIO_ARCH:-$(uname -m)}"

  case "${os_name}" in
    Darwin)
      case "${arch_name}" in
        arm64|aarch64) printf 'aarch64-apple-darwin\n' ;;
        x86_64|amd64) printf 'x86_64-apple-darwin\n' ;;
        *)
          die "unsupported macOS architecture '${arch_name}'; try --source"
          ;;
      esac
      ;;
    Linux)
      case "${arch_name}" in
        x86_64|amd64) printf 'x86_64-unknown-linux-gnu\n' ;;
        aarch64|arm64) printf 'aarch64-unknown-linux-gnu\n' ;;
        *)
          die "unsupported Linux architecture '${arch_name}'; try --source"
          ;;
      esac
      ;;
    MINGW*|MSYS*|CYGWIN*|Windows_NT)
      die "native Windows is not supported; please use WSL2 on Windows"
      ;;
    *)
      die "unsupported operating system '${os_name}'; try --source or WSL2"
      ;;
  esac
}

sha256_file() {
  file_path="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "${file_path}" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "${file_path}" | awk '{print $1}'
  elif command -v openssl >/dev/null 2>&1; then
    openssl dgst -sha256 "${file_path}" | awk '{print $NF}'
  else
    die "no SHA-256 tool found (expected sha256sum, shasum, or openssl)"
  fi
}

lookup_expected_sha256() {
  sums_file="$1"
  archive_name="$2"
  awk -v target="${archive_name}" '
    NF >= 2 {
      fname = $2
      sub(/^\*/, "", fname)
      if (fname == target) {
        print tolower($1)
        exit
      }
    }
  ' "${sums_file}"
}

resolve_latest_tag() {
  if [ -n "${TANDRIO_RELEASE_BASE_URL:-}" ]; then
    latest_url="${TANDRIO_RELEASE_BASE_URL%/}/latest"
  else
    latest_url="https://github.com/${REPO}/releases/latest"
  fi

  effective=""
  if ! effective="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "${latest_url}" 2>/dev/null)"; then
    effective="$(curl -fsSL -o /dev/null -w '%{url_effective}' "${latest_url}")" \
      || die "failed to resolve latest release from ${latest_url}"
  fi

  case "${effective}" in
    */tag/*)
      tag="${effective##*/tag/}"
      tag="${tag%%\?*}"
      tag="${tag%%#*}"
      tag="${tag%%/}"
      ;;
    *)
      die "could not determine release tag from redirect URL '${effective}'; pass --version vX.Y.Z"
      ;;
  esac

  if ! validate_tag "${tag}"; then
    die "resolved invalid release tag '${tag}'"
  fi
  printf '%s\n' "${tag}"
}

install_binary_atomic() {
  src="$1"
  name="$2"
  dest_dir="$3"
  tmp_dest="${dest_dir}/.${name}.tmp.$$"

  if [ ! -f "${src}" ]; then
    die "expected binary '${name}' missing in extracted package"
  fi
  cp "${src}" "${tmp_dest}"
  chmod 0755 "${tmp_dest}"
  mv -f "${tmp_dest}" "${dest_dir}/${name}"
}

install_binaries_from_dir() {
  src_dir="$1"
  mkdir -p "${INSTALL_DIR}"
  for bin in tandrio tandrio-acp-helper tandrio-acp-workspace; do
    install_binary_atomic "${src_dir}/${bin}" "${bin}" "${INSTALL_DIR}"
  done
}

print_post_install_notes() {
  if [ -x "${INSTALL_DIR}/tandrio" ]; then
    version_out="$("${INSTALL_DIR}/tandrio" --version 2>/dev/null || true)"
    if [ -n "${version_out}" ]; then
      log "Installed ${version_out} into ${INSTALL_DIR}"
    else
      log "Installed tandrio binaries into ${INSTALL_DIR}"
    fi
  fi

  case ":${PATH:-}:" in
    *":${INSTALL_DIR}:"*) ;;
    *)
      log ""
      log "Add ${INSTALL_DIR} to your PATH:"
      log "  export PATH=\"${INSTALL_DIR}:\$PATH\""
      ;;
  esac

  if ! command -v rg >/dev/null 2>&1; then
    log ""
    log "Note: ripgrep (rg) was not found in PATH. Install ripgrep for the grep tool."
  fi
}

install_from_release() {
  require_cmd curl
  require_cmd tar
  require_cmd awk

  target="$(detect_target)"
  if [ -n "${REQUESTED_VERSION}" ]; then
    tag="$(normalize_tag "${REQUESTED_VERSION}")"
  else
    tag="$(resolve_latest_tag)"
  fi

  archive="tandrio-${tag}-${target}.tar.gz"
  stage="tandrio-${tag}-${target}"

  if [ -n "${TANDRIO_RELEASE_BASE_URL:-}" ]; then
    base="${TANDRIO_RELEASE_BASE_URL%/}/${tag}"
  else
    base="https://github.com/${REPO}/releases/download/${tag}"
  fi

  archive_url="${base}/${archive}"
  sums_url="${base}/SHA256SUMS.txt"

  log "Downloading tandrio ${tag} (${target})..."
  curl -fsSL "${archive_url}" -o "${TMP_DIR}/${archive}" \
    || die "failed to download ${archive_url}"
  curl -fsSL "${sums_url}" -o "${TMP_DIR}/SHA256SUMS.txt" \
    || die "failed to download ${sums_url}"

  expected="$(lookup_expected_sha256 "${TMP_DIR}/SHA256SUMS.txt" "${archive}")"
  if [ -z "${expected}" ]; then
    die "checksum entry for '${archive}' was not found in SHA256SUMS.txt"
  fi
  case "${expected}" in
    *[!0-9a-f]*)
      die "malformed SHA-256 checksum '${expected}' in SHA256SUMS.txt"
      ;;
  esac
  if [ "${#expected}" -ne 64 ]; then
    die "malformed SHA-256 checksum length for '${archive}'"
  fi

  actual="$(sha256_file "${TMP_DIR}/${archive}" | tr '[:upper:]' '[:lower:]')"
  if [ "${actual}" != "${expected}" ]; then
    die "SHA-256 mismatch for ${archive}: expected ${expected}, got ${actual}"
  fi
  log "Verified SHA-256 checksum (${actual})."

  mkdir -p "${TMP_DIR}/extract"
  tar -C "${TMP_DIR}/extract" -xzf "${TMP_DIR}/${archive}"
  install_binaries_from_dir "${TMP_DIR}/extract/${stage}"
}

install_from_source() {
  require_cmd git
  require_cmd cargo

  if [ -n "${TANDRIO_SOURCE_URL:-}" ]; then
    clone_url="${TANDRIO_SOURCE_URL}"
  else
    clone_url="https://github.com/${REPO}.git"
  fi

  if [ -n "${REQUESTED_VERSION}" ]; then
    tag="$(normalize_tag "${REQUESTED_VERSION}")"
    log "Cloning tandrio (${tag}) from source..."
    git clone --depth 1 --branch "${tag}" "${clone_url}" "${TMP_DIR}/src"
  else
    log "Cloning tandrio default branch from source..."
    git clone --depth 1 "${clone_url}" "${TMP_DIR}/src"
  fi

  cargo install --path "${TMP_DIR}/src/crates/tandrio" --locked --force --root "${TMP_DIR}/cargo-root"
  install_binaries_from_dir "${TMP_DIR}/cargo-root/bin"
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    -v|--version|--ref)
      [ "$#" -ge 2 ] || die "$1 requires an argument"
      REQUESTED_VERSION="$2"
      shift 2
      ;;
    --version=*)
      REQUESTED_VERSION="${1#*=}"
      shift
      ;;
    --ref=*)
      REQUESTED_VERSION="${1#*=}"
      shift
      ;;
    -d|--dir)
      [ "$#" -ge 2 ] || die "$1 requires an argument"
      INSTALL_DIR="$2"
      shift 2
      ;;
    --dir=*)
      INSTALL_DIR="${1#*=}"
      shift
      ;;
    --repo)
      [ "$#" -ge 2 ] || die "$1 requires an argument"
      REPO="$2"
      shift 2
      ;;
    --repo=*)
      REPO="${1#*=}"
      shift
      ;;
    --source)
      BUILD_FROM_SOURCE=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    --)
      shift
      break
      ;;
    *)
      die "unknown option '$1' (run with --help for usage)"
      ;;
  esac
done

[ -n "${INSTALL_DIR}" ] || die "install directory cannot be empty"

if [ -n "${REQUESTED_VERSION}" ]; then
  REQUESTED_VERSION="$(normalize_tag "${REQUESTED_VERSION}")"
fi

if [ -z "${TANDRIO_RELEASE_BASE_URL:-}" ] && { [ "${BUILD_FROM_SOURCE}" -eq 0 ] || [ -z "${TANDRIO_SOURCE_URL:-}" ]; }; then
  if ! validate_repo "${REPO}"; then
    die "GitHub repository is not configured (got '${REPO}'). Pass --repo <owner>/tandrio or set TANDRIO_REPO."
  fi
fi

TMP_DIR="$(mktemp -d)"

if [ "${BUILD_FROM_SOURCE}" -eq 1 ]; then
  install_from_source
else
  install_from_release
fi

print_post_install_notes
