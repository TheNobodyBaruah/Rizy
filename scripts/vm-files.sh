#!/bin/sh
# Downloads what Rizy's virtual machines are made of, about 160 MB. A file whose checksum is not the
# one in crates/harness-sandbox/machine-files.txt is thrown away, and nothing uses it.
#
# Usage: scripts/vm-files.sh [folder]      (by default ~/.cache/rizy-vm)
set -eu
list=$(dirname "$0")/../crates/harness-sandbox/machine-files.txt
folder=${1:-$HOME/.cache/rizy-vm}
if [ "$(uname -sm)" != "Linux x86_64" ]; then
  echo "There are only files for Linux on x86-64 processors." >&2
  exit 1
fi
mkdir -p "$folder"
work=$(mktemp -d "$folder/.new-XXXXXX")
trap 'rm -rf "$work"' EXIT
is_right() {
  [ -f "$1" ] && echo "$2  $1" | sha256sum --check --status 2>/dev/null
}
while read -r name sum url; do
  if is_right "$folder/$name" "$sum"; then
    echo "$name: already there"
    continue
  fi
  echo "$name: downloading $url"
  curl --fail --silent --show-error --location --retry 3 --output "$work/$name" "$url"
  case $url in
    *.tgz)
      mkdir "$work/open"
      tar --extract --gzip --file "$work/$name" --directory "$work/open"
      mv "$work"/open/release-*/firecracker-v*-x86_64 "$work/$name"
      ;;
  esac
  if ! is_right "$work/$name" "$sum"; then
    echo "$name: the checksum is wrong, so it is not used" >&2
    exit 1
  fi
  chmod 755 "$work/$name"
  mv "$work/$name" "$folder/$name"
  echo "$name: ok"
done < "$list"
echo "Everything is in $folder"
