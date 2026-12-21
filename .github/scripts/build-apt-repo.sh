#!/usr/bin/env bash
# Turns a directory of .deb files into a signed flat apt repository: build-apt-repo.sh <dir>
#
# The files are uploaded as release assets, so .../releases/latest/download/ is the repository.
# Needs apt-ftparchive (apt-utils) and APT_SIGNING_KEY, an armored private key without a
# passphrase.
set -euo pipefail

: "${APT_SIGNING_KEY:?is not set}"
cd "$1"

GNUPGHOME=$(mktemp -d)
export GNUPGHOME
release=$(mktemp)
trap 'gpgconf --kill gpg-agent; rm -rf "$GNUPGHOME" "$release"' EXIT
gpg --batch --quiet --import <<< "$APT_SIGNING_KEY"

apt-ftparchive packages . | sed 's|^Filename: \./|Filename: |' > Packages
gzip -9nk Packages
# Written outside the directory first, so that Release doesn't list itself.
apt-ftparchive \
  -o APT::FTPArchive::Release::Origin=ecliptra \
  -o APT::FTPArchive::Release::Label=ecliptra \
  -o APT::FTPArchive::Release::Architectures="amd64 arm64" \
  release . > "$release"
install -m644 "$release" Release

gpg --batch --yes --clearsign --output InRelease Release
gpg --batch --yes --armor --detach-sign --output Release.gpg Release
gpg --batch --yes --armor --export --output ecliptra.asc
