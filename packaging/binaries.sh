#!/bin/bash
# Builds the binary files of a published release: the Arch Linux package,
# an archive of the programs for other distributions, and their checksums.
#
#     packaging/binaries.sh [--plain] URL [DIRECTORY] [VERSION]
#
#   URL        the public git repository, as for packaging/aur.sh
#   DIRECTORY  where to write; default: packaging/binaries (not tracked)
#   VERSION    the release; default: the version of the checked-out Cargo.toml
#   --plain    for a disposable build environment (packaging/ci.sh), which
#              has nothing to hide: build without the sandbox
#
# The release is the tag v<version>, built from the public repository with
# the toolchain of this machine and with the package definition of the tag
# itself, so that an earlier release is built as it was. What the package
# would say about this machine is kept out of it: makepkg records the build
# directory and every installed package in .BUILDINFO, so the build runs
# under a fixed path and without sight of the package database (bubblewrap).
# Published releases are built by .github/workflows/release.yml, which also
# signs them; this script alone gives the same kind of files unsigned.
set -euo pipefail
plain=
[[ ${1:-} != --plain ]] || { plain=1; shift; }
[[ $# -ge 1 ]] || { sed -n '2,11s/^# \{0,1\}//p' "$0" >&2; exit 2; }
here=$(dirname "$(realpath "$0")")
url=$1
out=$(realpath -m "${2:-$here/binaries}")
version=${3:-$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' "$here/../Cargo.toml")}
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || { echo "not a version: $version" >&2; exit 2; }
arch=$(uname -m)
[[ ! -e $out ]] || { echo "$out exists already" >&2; exit 1; }
mkdir -p "$out/build"

git clone --quiet --depth 1 --branch "v$version" "$url" "$out/tag"
"$out/tag/packaging/aur.sh" "$url" "tag=v$version" "$out/build"
export PACKAGER='athelion release build'
# The package says it was built when the tag's commit was made, whoever
# builds it and when: makepkg takes its build date and the dates of its
# files from here.
SOURCE_DATE_EPOCH=$(git -C "$out/tag" log -1 --format=%ct)
export SOURCE_DATE_EPOCH
if [[ -n $plain ]]; then
    (cd "$out/build" && makepkg -d -f)
else
    (cd "$out/build" && bwrap --dev-bind / / --tmpfs /srv --bind "$out/build" /srv/athelion \
        --tmpfs /var/lib/pacman/local --chdir /srv/athelion makepkg -d -f)
fi
package=athelion-$version-1-$arch.pkg.tar.zst
mv "$out/build/$package" "$out/"

# For other distributions: the programs as the package has them, and the
# files of the repository a manual installation uses.
source=$out/build/src/athelion
name=athelion-$version-$arch-linux-gnu
mkdir "$out/$name"
for program in athelion athelion-daemon; do
    bsdtar -xOf "$out/$package" "usr/bin/$program" >"$out/$name/$program"
    chmod 0755 "$out/$name/$program"
done
cp "$source"/packaging/systemd/{athelion.service,sysusers.conf,tmpfiles.conf} "$source"/packaging/config.toml \
    "$source"/{README.md,CHANGELOG.md,LICENSE} "$out/$name/"
cp "$source"/packaging/README.md "$out/$name/INSTALL.md"
# The date of the files is that of the tag's commit, whoever builds the
# archive and when. (Read from makepkg's copy of the repository.)
date=$(git -C "$out/build/athelion" log -1 --format=%cI "v$version")
tar --create --directory "$out" --sort=name --owner=0 --group=0 --numeric-owner \
    --mtime="$date" "$name" | gzip -9 -n >"$out/$name.tar.gz"

(cd "$out" && sha256sum "$package" "$name.tar.gz" >SHA256SUMS && cat SHA256SUMS)
if [[ -z $plain ]] && bsdtar -xOf "$out/$package" .BUILDINFO | grep -q -e '^installed' -e "$HOME"; then
    echo "the package describes this machine" >&2
    exit 1
fi
rm -rf "$out/build" "$out/tag" "$out/$name"
