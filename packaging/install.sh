#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
REPO_ROOT="$(cd -- "${SCRIPT_DIR}/.." && pwd -P)"

PREFIX="${PREFIX:-/usr/local}"
DESTDIR="${DESTDIR:-}"
BUILD_ONLY=0
SKIP_BUILD=0
UNINSTALL=0
CHECK_DEPS_ONLY=0

usage() {
  cat <<'EOF'
Usage: install.sh [OPTIONS]

Build and install nss-emulator, its desktop entry, and documentation on Linux.

Options:
  --prefix DIR       Installation prefix (default: $PREFIX or /usr/local)
                     Example for user install: --prefix "$HOME/.local"
  --destdir DIR      Staging root directory (default: $DESTDIR or empty)
  --check-deps       Verify build prerequisites and exit
  --build-only       Verify prerequisites and build release binary without installing
  --skip-build       Install an existing release binary without running cargo build
  --uninstall        Remove installed nss-emulator files from DESTDIR+PREFIX
  -h, --help         Show this help text and exit

Environment:
  PREFIX             Default installation prefix if --prefix is not passed
  DESTDIR            Staging root prepended to PREFIX during install/uninstall
  CARGO_TARGET_DIR   Optional Cargo target directory containing release/nss-emulator
  CARGO_BUILD_TARGET Optional Cargo target triple (uses <target-dir>/<triple>/release/)
EOF
}

die() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --prefix)
      [[ $# -ge 2 ]] || { printf 'error: --prefix requires a directory argument\n' >&2; exit 2; }
      PREFIX="$2"
      shift 2
      ;;
    --prefix=*)
      PREFIX="${1#*=}"
      shift
      ;;
    --destdir)
      [[ $# -ge 2 ]] || { printf 'error: --destdir requires a directory argument\n' >&2; exit 2; }
      DESTDIR="$2"
      shift 2
      ;;
    --destdir=*)
      DESTDIR="${1#*=}"
      shift
      ;;
    --check-deps)
      CHECK_DEPS_ONLY=1
      shift
      ;;
    --build-only)
      BUILD_ONLY=1
      shift
      ;;
    --skip-build)
      SKIP_BUILD=1
      shift
      ;;
    --uninstall)
      UNINSTALL=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      printf 'error: unknown option %q\n\n' "$1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

if [[ ! -f "${REPO_ROOT}/Cargo.toml" ]]; then
  die "could not locate Cargo.toml in '${REPO_ROOT}'"
fi

if [[ "${BUILD_ONLY}" -eq 1 && "${SKIP_BUILD}" -eq 1 ]]; then
  die "--build-only and --skip-build cannot be used together"
fi
if [[ "${UNINSTALL}" -eq 1 && ( "${BUILD_ONLY}" -eq 1 || "${SKIP_BUILD}" -eq 1 || "${CHECK_DEPS_ONLY}" -eq 1 ) ]]; then
  die "--uninstall cannot be combined with build or --check-deps flags"
fi
if [[ "${CHECK_DEPS_ONLY}" -eq 1 && ( "${BUILD_ONLY}" -eq 1 || "${SKIP_BUILD}" -eq 1 ) ]]; then
  die "--check-deps cannot be combined with --build-only or --skip-build"
fi

if [[ -z "${PREFIX}" ]]; then
  die "--prefix must not be empty"
fi
if [[ "${PREFIX}" != /* ]]; then
  die "--prefix must be an absolute path (got '${PREFIX}')"
fi
while [[ "${PREFIX}" != "/" && "${PREFIX}" == */ ]]; do
  PREFIX="${PREFIX%/}"
done
while [[ -n "${DESTDIR}" && "${DESTDIR}" != "/" && "${DESTDIR}" == */ ]]; do
  DESTDIR="${DESTDIR%/}"
done
if [[ "${DESTDIR}" == "/" ]]; then
  DESTDIR=""
fi

if [[ "${PREFIX}" == "/" ]]; then
  STAGE_PREFIX="${DESTDIR:-/}"
else
  STAGE_PREFIX="${DESTDIR}${PREFIX}"
fi

TMP_DESKTOP_DIR=""
cleanup() {
  if [[ -n "${TMP_DESKTOP_DIR}" ]]; then
    rm -rf -- "${TMP_DESKTOP_DIR}"
  fi
}
trap cleanup EXIT

detect_c_compiler() {
  local cc_bin
  if [[ -n "${CC:-}" ]]; then
    if command -v "${CC}" >/dev/null 2>&1; then
      printf '%s\n' "${CC}"
      return 0
    fi
    return 1
  fi
  for cc_bin in cc gcc clang; do
    if command -v "${cc_bin}" >/dev/null 2>&1; then
      printf '%s\n' "${cc_bin}"
      return 0
    fi
  done
  return 1
}

is_libclang_c_so() {
  local base="${1##*/}"
  [[ "${base}" == libclang.so* || "${base}" == libclang-[0-9]*.so* ]]
}

detect_libclang() {
  local candidate
  if [[ -n "${LIBCLANG_PATH:-}" ]]; then
    if [[ -f "${LIBCLANG_PATH}" ]] && is_libclang_c_so "${LIBCLANG_PATH}"; then
      printf '%s\n' "${LIBCLANG_PATH}"
      return 0
    fi
    for candidate in "${LIBCLANG_PATH}"/libclang*.so*; do
      if [[ -e "${candidate}" ]] && is_libclang_c_so "${candidate}"; then
        printf '%s\n' "${candidate}"
        return 0
      fi
    done
    # clang-sys treats an explicit LIBCLANG_PATH as authoritative; do not mask an invalid override.
    return 1
  fi
  if command -v llvm-config >/dev/null 2>&1; then
    local libdir
    libdir="$(llvm-config --libdir 2>/dev/null || true)"
    if [[ -n "${libdir}" ]]; then
      for candidate in "${libdir}"/libclang*.so*; do
        if [[ -e "${candidate}" ]] && is_libclang_c_so "${candidate}"; then
          printf '%s\n' "${candidate}"
          return 0
        fi
      done
    fi
  fi
  if command -v ldconfig >/dev/null 2>&1; then
    local ld_match
    ld_match="$(ldconfig -p 2>/dev/null | awk '/^[[:space:]]*libclang(\.so|-[0-9]+\.so)/ { print $NF; exit }')"
    if [[ -n "${ld_match}" && -e "${ld_match}" ]]; then
      printf '%s\n' "${ld_match}"
      return 0
    fi
  fi
  for candidate in \
    /usr/lib/libclang*.so* \
    /usr/lib64/libclang*.so* \
    /usr/lib/*/libclang*.so* \
    /usr/lib/llvm*/lib/libclang*.so*; do
    if [[ -e "${candidate}" ]] && is_libclang_c_so "${candidate}"; then
      printf '%s\n' "${candidate}"
      return 0
    fi
  done
  return 1
}

check_prerequisites() {
  local missing=()
  local pkg_modules=(
    sdl3
    libavformat
    libavcodec
    libavutil
    libswscale
    libturbojpeg
    freetype2
  )

  printf 'Checking build prerequisites...\n'

  if command -v cargo >/dev/null 2>&1; then
    printf '  [ok] cargo: %s\n' "$(cargo --version)"
  else
    printf '  [missing] cargo (Rust toolchain)\n' >&2
    missing+=("cargo")
  fi

  local cc_found=""
  if cc_found="$(detect_c_compiler)"; then
    printf '  [ok] C compiler: %s\n' "${cc_found}"
  elif [[ -n "${CC:-}" ]]; then
    printf '  [missing] C compiler CC=%s not found in PATH\n' "${CC}" >&2
    missing+=("cc")
  else
    printf '  [missing] C compiler (cc, gcc, or clang)\n' >&2
    missing+=("cc")
  fi

  local have_pkg_config=0
  if command -v pkg-config >/dev/null 2>&1; then
    have_pkg_config=1
    printf '  [ok] pkg-config: %s\n' "$(pkg-config --version)"
  else
    printf '  [missing] pkg-config\n' >&2
    missing+=("pkg-config")
  fi

  local libclang_found=""
  if libclang_found="$(detect_libclang)"; then
    printf '  [ok] libclang: %s\n' "${libclang_found}"
  elif [[ -n "${LIBCLANG_PATH:-}" ]]; then
    printf '  [missing] libclang in LIBCLANG_PATH=%s (expected C libclang.so*, not libclang-cpp.so)\n' "${LIBCLANG_PATH}" >&2
    missing+=("libclang")
  else
    printf '  [missing] libclang (required by bindgen/ffmpeg-sys-next)\n' >&2
    missing+=("libclang")
  fi

  if [[ "${have_pkg_config}" -eq 1 ]]; then
    local mod ver
    for mod in "${pkg_modules[@]}"; do
      if pkg-config --exists "${mod}"; then
        ver="$(pkg-config --modversion "${mod}")"
        printf '  [ok] %s: %s\n' "${mod}" "${ver}"
      else
        printf '  [missing] pkg-config module: %s\n' "${mod}" >&2
        missing+=("${mod}")
      fi
    done
  fi

  # Informational runtime check (does not block headless build environments).
  local have_vulkan=0
  if [[ "${have_pkg_config}" -eq 1 ]] && pkg-config --exists vulkan 2>/dev/null; then
    have_vulkan=1
  elif command -v ldconfig >/dev/null 2>&1 && ldconfig -p 2>/dev/null | grep -q 'libvulkan\.so\.1'; then
    have_vulkan=1
  elif [[ -e /usr/lib/libvulkan.so.1 || -e /usr/lib64/libvulkan.so.1 ]]; then
    have_vulkan=1
  fi
  if [[ "${have_vulkan}" -eq 1 ]]; then
    printf '  [ok] Vulkan loader runtime detected\n'
  else
    printf '  [note] libvulkan.so.1 not detected; install a Vulkan 1.1 loader + GPU driver to run `play`\n'
  fi

  if [[ "${#missing[@]}" -gt 0 ]]; then
    cat >&2 <<EOF

Missing build prerequisites: ${missing[*]}

Install hints:
  Arch Linux:    sudo pacman -S rust clang pkgconf sdl3 ffmpeg libjpeg-turbo freetype2 vulkan-icd-loader
  Debian/Ubuntu: sudo apt install cargo gcc pkg-config libclang-dev libsdl3-dev libavformat-dev libavcodec-dev libavutil-dev libswscale-dev libturbojpeg0-dev libfreetype-dev libvulkan1
  Fedora:        sudo dnf install cargo gcc pkgconf-pkg-config clang-libs SDL3-devel ffmpeg-free-devel turbojpeg-devel freetype-devel vulkan-loader
  openSUSE:      sudo zypper install cargo gcc pkg-config libclang-devel SDL3-devel ffmpeg-devel libturbojpeg-devel freetype2-devel libvulkan1
EOF
    exit 1
  fi
}

desktop_escape_string() {
  local s="$1"
  # Freedesktop Desktop Entry Spec 1.5 string escape sequences: \\, \n, \t, \r, leading \s.
  s="${s//\\/\\\\}"
  s="${s//$'\n'/\\n}"
  s="${s//$'\t'/\\t}"
  s="${s//$'\r'/\\r}"
  if [[ "${s}" == " "* ]]; then
    s="\\s${s# }"
  fi
  printf '%s' "${s}"
}

desktop_escape_exec_arg() {
  local s="$1"
  # Escape desktop-entry field code markers first.
  s="${s//%/%%}"
  # Quote if the argument contains whitespace or Desktop Entry Spec reserved characters.
  if [[ "${s}" =~ [[:space:]\"\'\\\>\<\~\|\&\;\$\*\?\#\(\)\`] ]]; then
    s="${s//\\/\\\\}"
    s="${s//\"/\\\"}"
    s="${s//\`/\\\`}"
    s="${s//\$/\\\$}"
    s="\"${s}\""
  fi
  # Apply desktop-entry string-level escaping.
  desktop_escape_string "${s}"
}

DESKTOP_SRC_TO_INSTALL=""
prepare_desktop_file() {
  local src="${SCRIPT_DIR}/nss-emulator.desktop"

  if [[ "${PREFIX}" == "/usr" || "${PREFIX}" == "/usr/local" ]]; then
    DESKTOP_SRC_TO_INSTALL="${src}"
  else
    local bin_path="${PREFIX%/}/bin/nss-emulator"
    local try_exec exec_arg
    try_exec="$(desktop_escape_string "${bin_path}")"
    exec_arg="$(desktop_escape_exec_arg "${bin_path}")"
    TMP_DESKTOP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/nss-emulator.XXXXXX")"
    local tmp_desktop="${TMP_DESKTOP_DIR}/nss-emulator.desktop"
    while IFS= read -r line || [[ -n "${line}" ]]; do
      case "${line}" in
        TryExec=*)
          printf 'TryExec=%s\n' "${try_exec}"
          ;;
        Exec=*)
          printf 'Exec=%s play %%f\n' "${exec_arg}"
          ;;
        *)
          printf '%s\n' "${line}"
          ;;
      esac
    done < "${src}" > "${tmp_desktop}"
    DESKTOP_SRC_TO_INSTALL="${tmp_desktop}"
  fi

  if command -v desktop-file-validate >/dev/null 2>&1; then
    desktop-file-validate "${DESKTOP_SRC_TO_INSTALL}"
  fi
}

do_uninstall() {
  printf 'Uninstalling nss-emulator from %s...\n' "${STAGE_PREFIX}"
  rm -f -- \
    "${STAGE_PREFIX%/}/bin/nss-emulator" \
    "${STAGE_PREFIX%/}/share/applications/nss-emulator.desktop" \
    "${STAGE_PREFIX%/}/share/doc/nss-emulator/README.md" \
    "${STAGE_PREFIX%/}/share/doc/nss-emulator/SCRIPT_COMMANDS.md"
  rmdir -- "${STAGE_PREFIX%/}/share/doc/nss-emulator" 2>/dev/null || true

  if [[ -z "${DESTDIR}" && -d "${STAGE_PREFIX%/}/share/applications" ]] \
    && command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database -q "${STAGE_PREFIX%/}/share/applications" 2>/dev/null || true
  fi
  printf 'Uninstall complete.\n'
}

if [[ "${UNINSTALL}" -eq 1 ]]; then
  do_uninstall
  exit 0
fi

if [[ "${CHECK_DEPS_ONLY}" -eq 1 ]]; then
  check_prerequisites
  exit 0
fi

TARGET_DIR="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"
if [[ -n "${CARGO_BUILD_TARGET:-}" ]]; then
  BIN_PATH="${TARGET_DIR%/}/${CARGO_BUILD_TARGET}/release/nss-emulator"
else
  BIN_PATH="${TARGET_DIR%/}/release/nss-emulator"
fi

if [[ "${SKIP_BUILD}" -eq 0 ]]; then
  check_prerequisites
  printf 'Building nss-emulator (--release --locked)...\n'
  cargo build --manifest-path "${REPO_ROOT}/Cargo.toml" --release --locked
fi

if [[ ! -x "${BIN_PATH}" ]]; then
  die "release binary not found at '${BIN_PATH}' (re-run without --skip-build)"
fi

if [[ "${BUILD_ONLY}" -eq 1 ]]; then
  printf 'Build complete: %s\n' "${BIN_PATH}"
  exit 0
fi

# Render and validate the desktop entry before modifying STAGE_PREFIX.
prepare_desktop_file

printf 'Installing nss-emulator to %s...\n' "${STAGE_PREFIX}"
install -Dm755 "${BIN_PATH}" "${STAGE_PREFIX%/}/bin/nss-emulator"
install -Dm644 "${DESKTOP_SRC_TO_INSTALL}" "${STAGE_PREFIX%/}/share/applications/nss-emulator.desktop"
install -Dm644 "${REPO_ROOT}/README.md" "${STAGE_PREFIX%/}/share/doc/nss-emulator/README.md"
install -Dm644 "${REPO_ROOT}/SCRIPT_COMMANDS.md" "${STAGE_PREFIX%/}/share/doc/nss-emulator/SCRIPT_COMMANDS.md"

if [[ -z "${DESTDIR}" ]] && command -v update-desktop-database >/dev/null 2>&1; then
  update-desktop-database -q "${STAGE_PREFIX%/}/share/applications" 2>/dev/null || true
fi

cat <<EOF
Installed nss-emulator:
  Binary:  ${STAGE_PREFIX%/}/bin/nss-emulator
  Desktop: ${STAGE_PREFIX%/}/share/applications/nss-emulator.desktop
  Docs:    ${STAGE_PREFIX%/}/share/doc/nss-emulator/

Launch an existing game installation:
  ${PREFIX%/}/bin/nss-emulator --game-dir /path/to/game play
Or set NSS_GAME_DIR=/path/to/game and run:
  ${PREFIX%/}/bin/nss-emulator play
EOF
