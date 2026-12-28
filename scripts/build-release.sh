#!/bin/sh
# Builds the package for a release: scripts/build-release.sh deb|rpm
#
# Compilers write the paths of source files into the program (for panic
# messages). They are replaced here, so packages do not carry the home
# directory of whoever built them (ADR-058).
set -eu

cd "$(dirname "$0")/.."
root=$(pwd)
cargo_home=${CARGO_HOME:-$HOME/.cargo}
rustup_home=${RUSTUP_HOME:-$HOME/.rustup}
kind=${1:-}

case "$kind" in
    deb | rpm) ;;
    *)
        echo "usage: $0 deb|rpm" >&2
        exit 2
        ;;
esac

# The last matching prefix wins, so the general one comes first.
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$HOME=/build \
--remap-path-prefix=$rustup_home=/rustup \
--remap-path-prefix=$cargo_home=/cargo \
--remap-path-prefix=$root=/atlas"
export CFLAGS="${CFLAGS:-} -ffile-prefix-map=$HOME=/build -ffile-prefix-map=$cargo_home=/cargo"

cargo build --release -p atlas-gtk
if grep -aqF "$HOME/" target/release/atlas; then
    echo "error: target/release/atlas still contains $HOME" >&2
    exit 1
fi

scripts/third-party-licenses.py target/release/third-party-licenses.txt

case "$kind" in
    deb) cargo deb --no-build -p atlas-gtk ;;
    # The file is named like the Debian one; the package stays `atlas-store`.
    rpm)
        cargo generate-rpm -p crates/atlas-gtk \
            -o "target/generate-rpm/atlas_$(cat VERSION)-1_$(uname -m).rpm"
        ;;
esac
