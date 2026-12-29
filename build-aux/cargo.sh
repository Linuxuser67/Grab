#!/usr/bin/env sh
# Build the Cargo project and copy the binary to the Meson output path.
# Usage: cargo.sh <source-root> <output-bin> <profile>
# NOTE: cds to the source root first so cargo picks up .cargo/config.toml
# (vendored crates for offline Flatpak builds); Meson invokes this with CWD
# set to its own (out-of-tree) build dir, where the config is invisible.
set -eu
src="$1"; out1="$2"; profile="${3:-release}"
case "$out1" in
  /*) ;;
  *) out1="$PWD/$out1" ;;
esac
cd "$src"
# Meson passes its translated AppStream output so the embedded About dialog
# and the installed metainfo use the same localized catalog.
if [ "$#" -ge 4 ]; then
  export GRAB_METAINFO_FILE="$4"
else
  unset GRAB_METAINFO_FILE
fi
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
export PATH="$CARGO_HOME/bin:$PATH"
# NOTE: cargo has no "--profile debug"; the dev profile is the default.
if [ "$profile" = "release" ]; then
  profile_flag="--release"
else
  profile_flag=""
  profile="debug"
fi
# Positional parameters keep a CARGO_TARGET_DIR containing spaces as a
# single --target-dir value instead of splitting it into extra cargo args.
set -- --offline --locked
if [ -n "$profile_flag" ]; then
  set -- "$@" "$profile_flag"
fi
if [ -n "${CARGO_TARGET_DIR:-}" ]; then
  set -- "$@" --target-dir "$CARGO_TARGET_DIR"
fi
cargo build "$@"
target_dir="${CARGO_TARGET_DIR:-$src/target}/$profile"
cp "$target_dir/grab" "$out1"
