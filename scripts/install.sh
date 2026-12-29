#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
PREFIX="${PREFIX:-${HOME}/.local}"
DESTDIR="${DESTDIR:-}"
FEATURES=""
ALL_FEATURES=0
NO_BUILD=0
UNINSTALL=0

usage() {
    cat <<'EOF'
Usage: scripts/install.sh [OPTIONS]

Build and install deltaflens and its freedesktop .desktop entry.

Options:
  --prefix DIR       Install prefix (default: $PREFIX or ~/.local)
  --features LIST    Comma- or space-separated Cargo features (repeatable)
  --all-features     Build with all Cargo features (avif, heif, video)
  --no-build         Skip cargo build --release and install existing binary
  --uninstall        Remove installed binary and .desktop file
  -h, --help         Show this help message

Environment variables:
  PREFIX             Default install prefix (overridden by --prefix)
  DESTDIR            Staging directory prepended to PREFIX for packaging
EOF
}

die() {
    printf 'error: %s\n' "$1" >&2
    exit 1
}

normalize_prefix() {
    local path="$1"
    if [[ -z "$path" ]]; then
        die "PREFIX must not be empty"
    fi

    if command -v realpath >/dev/null 2>&1; then
        path="$(realpath -m -- "$path")"
    elif [[ "$path" != /* ]]; then
        path="${PWD}/${path}"
    fi

    # Strip trailing slashes while keeping root "/" intact.
    while [[ "$path" != "/" && "$path" == */ ]]; do
        path="${path%/}"
    done
    printf '%s' "$path"
}

escape_desktop_exec_arg() {
    local arg="$1"
    # Escape desktop entry field-code percent signs first.
    arg="${arg//%/%%}"
    if [[ "$arg" =~ [[:space:]\"\'\`\$\\\>\<\~\|\&\;\*\?\#\(\)] ]]; then
        # Exec-level escaping inside double quotes.
        arg="${arg//\\/\\\\}"
        arg="${arg//\"/\\\"}"
        arg="${arg//\`/\\\`}"
        arg="${arg//\$/\\\$}"
        # Desktop-entry string-level escaping (before Exec unquoting).
        arg="${arg//\\/\\\\}"
        printf '"%s"' "$arg"
    else
        printf '%s' "$arg"
    fi
}

append_features() {
    local added="$1"
    if [[ -z "$FEATURES" ]]; then
        FEATURES="$added"
    else
        FEATURES="${FEATURES},${added}"
    fi
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --prefix)
            [[ $# -ge 2 ]] || die "missing value for --prefix"
            PREFIX="$2"
            shift 2
            ;;
        --prefix=*)
            PREFIX="${1#--prefix=}"
            shift
            ;;
        --features)
            [[ $# -ge 2 ]] || die "missing value for --features"
            append_features "$2"
            shift 2
            ;;
        --features=*)
            append_features "${1#--features=}"
            shift
            ;;
        --all-features)
            ALL_FEATURES=1
            shift
            ;;
        --no-build)
            NO_BUILD=1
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
            die "unknown option: $1 (try --help)"
            ;;
    esac
done

PREFIX="$(normalize_prefix "$PREFIX")"

BIN_PATH="${PREFIX}/bin/deltaflens"
DESKTOP_PATH="${PREFIX}/share/applications/deltaflens.desktop"
DEST_BIN="${DESTDIR}${BIN_PATH}"
DEST_DESKTOP="${DESTDIR}${DESKTOP_PATH}"

update_database() {
    if [[ -z "$DESTDIR" ]] && command -v update-desktop-database >/dev/null 2>&1; then
        if [[ -d "${PREFIX}/share/applications" ]]; then
            update-desktop-database -q "${PREFIX}/share/applications" || true
        fi
    fi
}

if [[ "$UNINSTALL" -eq 1 ]]; then
    rm -f -- "$DEST_BIN" "$DEST_DESKTOP"
    update_database
    printf 'Uninstalled:\n  %s\n  %s\n' "$DEST_BIN" "$DEST_DESKTOP"
    exit 0
fi

RELEASE_BIN="${REPO_ROOT}/target/release/deltaflens"
if [[ "$NO_BUILD" -eq 0 ]]; then
    build_args=(build --release)
    if [[ "$ALL_FEATURES" -eq 1 ]]; then
        build_args+=(--all-features)
    elif [[ -n "$FEATURES" ]]; then
        build_args+=(--features "$FEATURES")
    fi
    (cd -- "$REPO_ROOT" && cargo "${build_args[@]}")
fi

if [[ ! -f "$RELEASE_BIN" ]]; then
    die "binary not found: ${RELEASE_BIN} (run without --no-build first)"
fi

EXTRA_MIMES=""
if [[ "$ALL_FEATURES" -eq 1 ]]; then
    HAS_AVIF=1
    HAS_HEIF=1
    HAS_VIDEO=1
else
    HAS_AVIF=0
    HAS_HEIF=0
    HAS_VIDEO=0
    if [[ -n "$FEATURES" ]]; then
        normalized_features="${FEATURES//,/ }"
        for token in $normalized_features; do
            case "$token" in
                avif) HAS_AVIF=1 ;;
                heif) HAS_HEIF=1 ;;
                video) HAS_VIDEO=1 ;;
            esac
        done
    fi
fi

if [[ "$HAS_AVIF" -eq 1 ]]; then
    EXTRA_MIMES="${EXTRA_MIMES}image/avif;"
fi
if [[ "$HAS_HEIF" -eq 1 ]]; then
    EXTRA_MIMES="${EXTRA_MIMES}image/heif;image/heic;"
fi
if [[ "$HAS_VIDEO" -eq 1 ]]; then
    EXTRA_MIMES="${EXTRA_MIMES}video/mp4;video/x-m4v;video/webm;video/matroska;video/x-matroska;video/quicktime;video/vnd.avi;video/x-msvideo;video/ogg;"
fi

SOURCE_DESKTOP="${REPO_ROOT}/assets/deltaflens.desktop"
[[ -f "$SOURCE_DESKTOP" ]] || die "desktop template not found: ${SOURCE_DESKTOP}"

tmp_desktop="$(mktemp)"
cleanup() {
    rm -f -- "$tmp_desktop"
}
trap cleanup EXIT

ESCAPED_BIN="$(escape_desktop_exec_arg "$BIN_PATH")"
while IFS= read -r line || [[ -n "$line" ]]; do
    if [[ "$line" == Exec=* ]]; then
        printf 'Exec=%s -- %%F\n' "$ESCAPED_BIN"
    elif [[ "$line" == MimeType=* ]]; then
        printf '%s%s\n' "$line" "$EXTRA_MIMES"
    else
        printf '%s\n' "$line"
    fi
done < "$SOURCE_DESKTOP" > "$tmp_desktop"

install -Dm755 -- "$RELEASE_BIN" "$DEST_BIN"
install -Dm644 -- "$tmp_desktop" "$DEST_DESKTOP"
update_database

printf 'Installed:\n  %s\n  %s\n' "$DEST_BIN" "$DEST_DESKTOP"
if [[ -z "$DESTDIR" && ":${PATH}:" != *":${PREFIX}/bin:"* ]]; then
    printf 'Note: %s/bin is not in PATH (the .desktop entry uses the full path).\n' "$PREFIX"
fi
