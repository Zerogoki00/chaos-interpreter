#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
REPO_ROOT="$(cd -- "${SCRIPT_DIR}/.." && pwd -P)"

CHECK_DEPS_ONLY=0
OUT_PATH=""

usage() {
  cat <<'EOF'
Usage: build.sh [OPTIONS]

Verify Linux build prerequisites and build the release chaos-interpreter executable.

Options:
  --check-deps       Verify build prerequisites and exit
  -o, --out PATH     Copy the built executable to PATH (file path or existing directory)
  -h, --help         Show this help text and exit

Environment:
  CC                 Optional C compiler override
  LIBCLANG_PATH      Optional path to C libclang.so (authoritative when set)
  CARGO_TARGET_DIR   Optional Cargo target directory
  CARGO_BUILD_TARGET Optional Cargo target triple (uses <target-dir>/<triple>/release/)
EOF
}

die() {
  printf 'error: %s\n' "$*" >&2
  exit 1
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --check-deps)
      CHECK_DEPS_ONLY=1
      shift
      ;;
    -o|--out)
      [[ $# -ge 2 ]] || { printf 'error: %s requires a path argument\n' "$1" >&2; exit 2; }
      OUT_PATH="$2"
      shift 2
      ;;
    --out=*)
      OUT_PATH="${1#*=}"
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

if [[ "${CHECK_DEPS_ONLY}" -eq 1 && -n "${OUT_PATH}" ]]; then
  die "--check-deps cannot be combined with --out"
fi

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

check_prerequisites
if [[ "${CHECK_DEPS_ONLY}" -eq 1 ]]; then
  exit 0
fi

TARGET_DIR="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"
if [[ -n "${CARGO_BUILD_TARGET:-}" ]]; then
  BIN_PATH="${TARGET_DIR%/}/${CARGO_BUILD_TARGET}/release/chaos-interpreter"
else
  BIN_PATH="${TARGET_DIR%/}/release/chaos-interpreter"
fi

printf 'Building chaos-interpreter (--release --locked)...\n'
cargo build --manifest-path "${REPO_ROOT}/Cargo.toml" --release --locked

if [[ ! -x "${BIN_PATH}" ]]; then
  die "release binary not found at '${BIN_PATH}'"
fi

FINAL_BIN="${BIN_PATH}"
if [[ -n "${OUT_PATH}" ]]; then
  if [[ -d "${OUT_PATH}" || "${OUT_PATH}" == */ ]]; then
    mkdir -p -- "${OUT_PATH}"
    FINAL_BIN="${OUT_PATH%/}/chaos-interpreter"
  else
    FINAL_BIN="${OUT_PATH}"
  fi
  install -Dm755 -- "${BIN_PATH}" "${FINAL_BIN}"
fi

cat <<EOF
Built chaos-interpreter:
  Binary: ${FINAL_BIN}

Launch an existing game installation:
  ${FINAL_BIN} --game-dir /path/to/game play
Or set NSS_GAME_DIR=/path/to/game and run:
  ${FINAL_BIN} play
EOF
