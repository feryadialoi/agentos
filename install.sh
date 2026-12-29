#!/bin/sh
# Installs the latest release of agentos. The words are in usage() below.
set -eu

usage() {
    cat <<'USAGE'
Install AgentOS, the program `agentos`.

  curl -fsSL https://raw.githubusercontent.com/feryadialoi/agentos/main/install.sh | sh
  curl -fsSL .../install.sh | sh -s -- --dir /usr/local/bin
  curl -fsSL .../install.sh | sh -s -- --version v0.1.43

  --dir FOLDER       where to put it. Without it: where agentos is now, else ~/.local/bin
  --version VERSION  this release instead of the latest one

The download is compared with its published SHA-256 and started once before it
takes the place of an agentos that is already there. Settings are not touched.
Later: `agentos update`, `agentos uninstall`.
USAGE
}

die() {
    printf 'agentos install: %s\n' "$*" >&2
    exit 1
}

# The archive for this machine, as .github/workflows/release.yml names it.
asset() {
    case "$(uname -s)-$(uname -m)" in
        Darwin-arm64) echo agentos-macos-aarch64.tar.gz ;;
        Linux-x86_64) echo agentos-linux-x86_64.tar.gz ;;
        *) return 1 ;;
    esac
}

sha256() {
    if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1
}

# In a function, so that a script cut off on its way here does nothing.
main() {
    releases="${AGENTOS_RELEASES:-https://github.com/feryadialoi/agentos/releases}"
    dir=""
    from="latest/download"
    while [ $# -gt 0 ]; do
        case "$1" in
            --dir) dir="${2:?--dir needs a folder}"; shift ;;
            --version) version="${2:?--version needs one, such as v0.1.43}"; from="download/v${version#v}"; shift ;;
            -h | --help) usage; exit 0 ;;
            *) die "unknown option $1 (see --help)" ;;
        esac
        shift
    done

    asset=$(asset) || die "there is no release for $(uname -s) on $(uname -m).
Build it with Rust: cargo install --locked --git https://github.com/feryadialoi/agentos agentos-cli"
    command -v curl >/dev/null 2>&1 || die "curl is needed"
    command -v tar >/dev/null 2>&1 || die "tar is needed"

    if [ -z "$dir" ]; then
        now=$(command -v agentos || true)
        case "$now" in
            /*) dir=$(dirname "$now") ;;
            *) dir="$HOME/.local/bin" ;;
        esac
    fi
    mkdir -p "$dir" 2>/dev/null || die "cannot make the folder $dir"
    [ -w "$dir" ] || die "no permission to write in $dir; choose another folder with --dir"

    # In the folder itself, so that the last move is one step on one disk.
    work=$(mktemp -d "$dir/.agentos-install.XXXXXX")
    trap 'rm -rf "$work"' EXIT
    trap 'exit 130' INT TERM

    url="$releases/$from/$asset"
    echo "Downloading $url"
    if ! { curl -fsSL "$url" -o "$work/$asset" && curl -fsSL "$url.sha256" -o "$work/sum"; }; then
        die "the download failed. A release that is minutes old may not have the archive for this machine yet; try again later. Nothing changed."
    fi
    [ "$(sha256 "$work/$asset")" = "$(cut -d' ' -f1 <"$work/sum")" ] ||
        die "the download does not match its checksum. Nothing changed."
    tar -xzf "$work/$asset" -C "$work" agentos || die "the archive could not be unpacked. Nothing changed."
    said=$("$work/agentos" --version) || die "the new agentos does not start on this machine. Nothing changed."
    mv -f "$work/agentos" "$dir/agentos"

    echo "Installed $said at $dir/agentos"
    first=$(command -v agentos || true)
    if [ -z "$first" ]; then
        echo "$dir is not on your PATH. Add this line to your shell's startup file:"
        echo "  export PATH=\"$dir:\$PATH\""
    elif [ "$first" != "$dir/agentos" ]; then
        echo "Note: \`agentos\` starts $first, which comes earlier on your PATH."
    fi
    echo "Start it in a project with: agentos code"
}

main "$@"
