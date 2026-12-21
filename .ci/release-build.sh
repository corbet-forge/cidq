#!/usr/bin/env bash
# The files of a cidq release, made by the release run (`cidr release build`; the tests ran on the commit):
#   cidq-v<version>-x86_64-unknown-linux-musl               the landing queue CLI (`cidq land|land-remote|run|waiting|regen`)
#   queue-break-glass-v<version>-x86_64-unknown-linux-musl  the one manual emergency path to main (`cidqglass`, standalone)
# Each file is one static x86_64 Linux binary (musl, linked by the toolchain's own rust-lld).
# The version and the output directory come from the release run; promotion adds SHA256SUMS.
set -euo pipefail
: "${CIDR_RELEASE_DIR:?run by cidr release build}"
: "${CIDR_RELEASE_VERSION:?run by cidr release build}"
if [ -n "${CIDR_RELEASE_PROGRAM:-}" ] && [ "$CIDR_RELEASE_PROGRAM" != "cidq" ]; then
  echo "CIDR_RELEASE_PROGRAM=$CIDR_RELEASE_PROGRAM names no released program" >&2
  exit 1
fi
target=x86_64-unknown-linux-musl
programs=(cidq:cidq cidqglass:queue-break-glass)
root=$(git rev-parse --show-toplevel)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
git -C "$root" archive HEAD | tar -x -C "$work"
export CARGO_TARGET_DIR="$work/target"
# No compiler cache, wrapper or incremental setting of the job's environment may touch the release's bytes:
# the same commit must give the same file on any machine (a rebuild by a reviewer compares the checksum).
export RUSTC_WRAPPER='' RUSTC_WORKSPACE_WRAPPER='' CARGO_BUILD_RUSTC_WRAPPER='' CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER=''
export CARGO_INCREMENTAL=0

# Fetch locked sources first so every source directory exists before path-prefix remapping.
(cd "$work" && cargo fetch --locked --target "$target")

sysroot=$(rustc --print sysroot)
host=$(rustc -vV | sed -n 's/^host: //p')
cargo_home=${CARGO_HOME:-$HOME/.cargo}
remap=(--remap-path-prefix="$work=/src" --remap-path-prefix="$sysroot=/rustc")
for src in "$cargo_home"/registry/src/*/ "$cargo_home"/git/checkouts/; do
  [ -d "$src" ] && remap+=(--remap-path-prefix="${src%/}=/cargo")
done
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$sysroot/lib/rustlib/$host/bin/rust-lld"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C linker-flavor=ld.lld -C target-feature=+crt-static -C strip=symbols ${remap[*]}"

# cidq links aws-lc-sys (via cidf) and ring (via ureq/rustls in cidqglass and cidqt), so the musl target
# needs a pinned C compiler for musl besides the toolchain's own linker. The job's environment may name one
# (CC_x86_64_unknown_linux_musl, the only override); otherwise it is the pinned nixpkgs cross compiler
# verified by narHash.
if [ -z "${CC_x86_64_unknown_linux_musl:-}" ]; then
  cc_out=$(nix build --no-link --print-out-paths 'github:NixOS/nixpkgs/a32edd7654519351e48e80372a928df336394670?narHash=sha256-RjR8AyvGlWuw16XRj7C1YDEw4E27ciuyPeB2nDMzgTU%3D#pkgsCross.musl64.stdenv.cc^out') \
    || { echo "no C compiler for x86_64-unknown-linux-musl: set CC_x86_64_unknown_linux_musl" >&2; exit 1; }
  CC_x86_64_unknown_linux_musl="$cc_out/bin/x86_64-unknown-linux-musl-gcc"
fi
export CC_x86_64_unknown_linux_musl
export CFLAGS_x86_64_unknown_linux_musl="-ffile-prefix-map=$work=/src -ffile-prefix-map=${cargo_home}=/cargo"

# The toolchain and package versions are part of what the checksum means.
rustc -vV >&2
"$CC_x86_64_unknown_linux_musl" --version | head -n 1 >&2
cd "$work"
for pkg in cidq cidqglass cidqt; do
  version=$(cargo pkgid --locked -p "$pkg"); version=${version##*[@#]}
  [ "$version" = "$CIDR_RELEASE_VERSION" ] || { echo "$pkg is version '$version', not $CIDR_RELEASE_VERSION" >&2; exit 1; }
done

# Build each release binary explicitly so testing-only driver binaries are never built.
for program in "${programs[@]}"; do
  pkg=${program%%:*}
  bin=${program##*:}
  cargo build --locked --release --target "$target" -p "$pkg" --bin "$bin"
  out="$CIDR_RELEASE_DIR/$bin-v${CIDR_RELEASE_VERSION}-$target"
  install -m 0755 "$CARGO_TARGET_DIR/$target/release/$bin" "$out"
  # Every release binary must be statically linked, carry no build paths, and answer --version and --help cleanly.
  file -b "$out" | grep -q 'static' || { echo "$out is not statically linked: $(file -b "$out")" >&2; exit 1; }
  if grep -a -q -E "$work|$cargo_home|$sysroot" "$out"; then echo "a build path is left in $out" >&2; exit 1; fi
  [ "$(env -i "$out" --version)" = "$bin $CIDR_RELEASE_VERSION" ] || { echo "$bin --version does not name $CIDR_RELEASE_VERSION" >&2; exit 1; }
  env -i "$out" --help >/dev/null || { echo "$out --help failed" >&2; exit 1; }
done
