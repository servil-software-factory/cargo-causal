#!/bin/sh
# Build a reproducible cargo-causal crate archive from a fresh clone of HEAD,
# using the exact rustc/cargo pinned in tools/release.toolchain and the
# committed Cargo.lock (--frozen). Writes dist/cargo-causal-VERSION.crate along
# with a .sha256 digest sidecar.
#
#     sh tools/crates-release.sh [--no-verify]
#
# HEAD must be a release version commit whose Cargo.toml version is
# X.Y.Z+<40-hex-parent-commit>, unless RELEASE_ANY_COMMIT=1 is set for a
# pre-release dry-run.
set -eu
cd "$(git rev-parse --show-toplevel)"
root=$PWD
verify=""
case "${1:-}" in
--no-verify) verify="--no-verify" ;;
"") ;;
*) echo "crates-release: unknown option $1 (supported: --no-verify)" >&2; exit 2 ;;
esac

commit=$(git rev-parse HEAD)
parent=$(git rev-parse --verify --quiet HEAD^ || true)
stage=$(mktemp -d "${TMPDIR:-/tmp}/cargo-causal-crates-release.XXXXXX")
trap 'rm -rf "$stage"' EXIT INT TERM
chmod 700 "$stage"

git clone --quiet --no-checkout . "$stage/checkout"
git -C "$stage/checkout" checkout --quiet --detach "$commit"

version=$(python3 -c 'import sys, tomllib; print(tomllib.load(open(sys.argv[1], "rb"))["package"]["version"])' "$stage/checkout/Cargo.toml")
if [ -n "$parent" ] && [ "${version#*+}" = "$parent" ]; then
	:
elif [ "${RELEASE_ANY_COMMIT:-}" != 1 ]; then
	echo "crates-release: HEAD is not a release commit (expected Cargo.toml version X.Y.Z+<parent-sha>, got $version)" >&2
	exit 1
fi

have=$(cd "$stage/checkout" && echo "rustc $(rustc -V | cut -d' ' -f2)")
want=$(grep '^rustc ' "$stage/checkout/tools/release.toolchain")
if [ "$have" != "$want" ]; then
	echo "crates-release: host has $have, but tools/release.toolchain pins $want" >&2
	exit 1
fi

sysroot=$(cd "$stage/checkout" && rustc --print sysroot)
cargo_bin="$sysroot/bin/cargo"
rustc_bin="$sysroot/bin/rustc"
if [ ! -x "$cargo_bin" ] || [ ! -x "$rustc_bin" ]; then
	echo "crates-release: expected executable cargo and rustc in $sysroot/bin" >&2
	exit 1
fi

cp "$stage/checkout/Cargo.lock" "$stage/Cargo.lock.orig"
(
	cd "$stage/checkout"
	RUSTC="$rustc_bin" "$cargo_bin" fetch --quiet --locked
	# shellcheck disable=SC2086
	RUSTC="$rustc_bin" "$cargo_bin" package --frozen $verify --target-dir "$stage/target"
)
cmp -s "$stage/Cargo.lock.orig" "$stage/checkout/Cargo.lock" || {
	echo "crates-release: packaging mutated Cargo.lock" >&2
	exit 1
}

mkdir -p "$stage/out"
cp "$stage"/target/package/*.crate "$stage/out/"
(
	cd "$stage/out"
	for crate in "$stage"/out/*.crate; do
		base=$(basename "$crate")
		{ sha256sum "$base" 2>/dev/null || shasum -a 256 "$base"; } > "$base.sha256"
		cat "$base.sha256"
	done
)

mkdir -p "$root/dist"
rm -f "$root/dist/"*.crate "$root/dist/"*.crate.sha256
cp "$stage"/out/* "$root/dist/"
echo "crates-release: wrote $root/dist (commit $commit, $have)"
