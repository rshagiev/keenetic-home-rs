#!/bin/sh
set -eu
source_dir=$(CDPATH='' cd "$(dirname "$0")" && pwd)
export HAP_BUILD_MANIFEST="$source_dir/Cargo.toml"
export HAP_BUILD_BINARY=kn1012-home
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$source_dir/target}
exec sh "$source_dir/../support/hap-build/build.sh" "$@"
