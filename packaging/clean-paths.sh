# Sourced by the build scripts. Rewrites local folder paths (home, cargo
# registry, project folder) in the compiled binaries, so release files
# don't reveal the builder's user name or directory layout.
# RUSTFLAGS replaces config.toml rustflags, so extra flags are passed in $EXTRA_RUSTFLAGS.
_ch=${CARGO_HOME:-$HOME/.cargo}
RUSTFLAGS="--remap-path-prefix=$HOME=~ --remap-path-prefix=$_ch=/cargo --remap-path-prefix=$(pwd)=. ${EXTRA_RUSTFLAGS:-}"
export RUSTFLAGS

# Pro build when the proprietary sources are present and EDITION is not
# "free". The public source release has no src/pro and always builds free.
if [ -d src/pro ] && [ "${EDITION:-pro}" != free ]; then
    FEATURES="--features pro"
else
    FEATURES=""
fi
# License files shipped in every package.
license_files() {
    python3 -I packaging/third-party-licenses.py target/THIRD-PARTY-LICENSES.txt $FEATURES >/dev/null
    LICENSE_FILES="LICENSE target/THIRD-PARTY-LICENSES.txt"
    [ -n "$FEATURES" ] && LICENSE_FILES="$LICENSE_FILES LICENSE-PRO.txt"
    :
}
