#!/usr/bin/env bash
# The files of a cida release, made by the release run (`cidr release build`; the tests ran on the commit):
#   cida-v<version>-x86_64-unknown-linux-musl       the push queue client (`cida push|main-push|wait`), one static executable (musl, linked by the
#                                                   toolchain's own rust-lld)
#   fleet-wait-v<version>-x86_64-unknown-linux-musl the wait-for-a-fact program (`cida wait` under its released name), static the same way
#   cida-executors-v<version>.tar.gz                the directory executors/ (engine.toml and its scripts)
# The version and the output directory come from the release run; promotion adds SHA256SUMS.
set -euo pipefail
: "${CIDR_RELEASE_DIR:?run by cidr release build}"
: "${CIDR_RELEASE_VERSION:?run by cidr release build}"
target=x86_64-unknown-linux-musl
root=$(git rev-parse --show-toplevel)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
git -C "$root" archive HEAD | tar -x -C "$work"
export CARGO_TARGET_DIR="$work/target"
# No compiler cache or wrapper of the job's environment may touch the release's bytes: the same commit must give the same file on any
# machine (a rebuild by a reviewer compares the checksum).
export RUSTC_WRAPPER='' RUSTC_WORKSPACE_WRAPPER='' CARGO_BUILD_RUSTC_WRAPPER='' CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER=''
# The runner slot's cache profile sets CARGO_INCREMENTAL=1, which lays the code out differently: the release is never incremental.
export CARGO_INCREMENTAL=0

# The locked sources are fetched first, so that every directory the build reads from exists when the path prefixes are listed below
# (a cargo home that has never built this tree holds none of them yet, and its paths would stay in the binary).
(cd "$work" && cargo fetch --locked --target "$target")

sysroot=$(rustc --print sysroot)
host=$(rustc -vV | sed -n 's/^host: //p')
cargo_home=${CARGO_HOME:-$HOME/.cargo}
# Build paths end up in panic messages and C objects: map every local prefix to a neutral one, so the binaries name no machine.
remap=(--remap-path-prefix="$work=/src" --remap-path-prefix="$sysroot=/rustc")
for src in "$cargo_home"/registry/src/*/ "$cargo_home"/git/checkouts/; do
  [ -d "$src" ] && remap+=(--remap-path-prefix="${src%/}=/cargo")
done
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$sysroot/lib/rustlib/$host/bin/rust-lld"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C linker-flavor=ld.lld -C target-feature=+crt-static -C strip=symbols ${remap[*]}"
export CC_x86_64_unknown_linux_musl="${CC_x86_64_unknown_linux_musl:-cc}"
export CFLAGS_x86_64_unknown_linux_musl="-ffile-prefix-map=$work=/src -ffile-prefix-map=${cargo_home}=/cargo"

# The package version is part of what the checksum means: say which one made these files.
grep -q "^version = \"$CIDR_RELEASE_VERSION\"$" "$work/cida/Cargo.toml" || { echo "cida/Cargo.toml does not say version $CIDR_RELEASE_VERSION" >&2; exit 1; }
# The toolchain is part of what the checksum means: say which one made these files.
rustc -vV >&2
cd "$work"
cargo build --locked --release --target "$target" -p cida --bin cida --bin fleet-wait

for name in cida fleet-wait; do
  out="$CIDR_RELEASE_DIR/$name-v${CIDR_RELEASE_VERSION}-$target"
  install -m 0755 "$CARGO_TARGET_DIR/$target/release/$name" "$out"
  # The release must be static binaries that run anywhere, and they must answer with the released version.
  file -b "$out" | grep -q 'static' || { echo "$out is not statically linked: $(file -b "$out")" >&2; exit 1; }
  [ "$(env -i "$out" --version)" = "$name $CIDR_RELEASE_VERSION" ] || { echo "$name --version does not name $CIDR_RELEASE_VERSION" >&2; exit 1; }
  if grep -a -q -E "$work|$cargo_home|$sysroot" "$out"; then echo "a build path is left in $out" >&2; exit 1; fi
done

# The executors `cida run --executors` reads, of the same commit as the program. Order, owner, mode and time are fixed, so that the
# same commit gives the same bytes.
tar -C "$work/cida" --sort=name --owner=0 --group=0 --numeric-owner --mode=u=rwX,go=rX --mtime="@$(git -C "$root" log -1 --format=%ct)" \
  -cf - executors | gzip -n -9 > "$CIDR_RELEASE_DIR/cida-executors-v${CIDR_RELEASE_VERSION}.tar.gz"
