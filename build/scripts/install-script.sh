#!/usr/bin/env bash
# Writes an install script for Linux machines without a wrath system: it fetches one wrath and
# what it needs from a cache, checks each archive against the sha256 written here, unpacks them
# into /wrath/store and runs `wrath setup` with the cache it came from.
#
#   scripts/install-script.sh STORE_PATH CACHE_DIR CACHE_URL CACHE_KEY GRAPES > install.sh
#
# STORE_PATH is wrath's path in work/store, such as `wrath build wrath` prints. CACHE_DIR is the
# cache `wrath cache push` filled, which CACHE_URL serves and CACHE_KEY signs. GRAPES is the
# grapes the cache was built from, as URL/COMMIT, which packages named alone come from.
set -euo pipefail

if [ $# -ne 5 ]; then
  echo "usage: $0 STORE_PATH CACHE_DIR CACHE_URL CACHE_KEY GRAPES" >&2
  exit 2
fi
wrath=$(basename "$1")
cache=$2
url=${3%/}
key=$4
grapes=$5
work=$(cd "$(dirname "$0")/.." && pwd)/work

case $wrath in
  *-wrath) ;;
  *) echo "$1 is not a wrath build" >&2; exit 1 ;;
esac

# wrath's closure, from what the store recorded each path refers to. A name the scan read past
# its end isn't in the store, and is skipped: the store reads it as the path with its hash.
closure=()
declare -A seen
queue=("$wrath")
while [ ${#queue[@]} -gt 0 ]; do
  path=${queue[0]}
  queue=("${queue[@]:1}")
  [ -z "${seen[$path]:-}" ] || continue
  seen[$path]=1
  closure+=("$path")
  if [ -f "$work/refs/$path" ]; then
    while read -r ref; do
      if [ -n "$ref" ] && [ -e "$work/store/$ref" ]; then
        queue+=("$ref")
      fi
    done < "$work/refs/$path"
  elif [ "$path" = "$wrath" ]; then
    echo "the store has no references recorded for $wrath" >&2
    exit 1
  fi
done

archives=""
for path in "${closure[@]}"; do
  archive=$cache/paths/$path.tar.zst
  if [ ! -f "$archive" ]; then
    echo "$cache has no $path; push it first" >&2
    exit 1
  fi
  sum=$(sha256sum "$archive" | cut -d' ' -f1)
  archives+="$sum $path"$'\n'
done

cat <<EOF
#!/bin/sh
# Installs wrath on a Linux machine without a wrath system, for homes of your own:
#
#   curl -fsSL $url/install.sh | sh
#
# Arguments go to \`wrath setup\`, such as \`sh -s -- --allow ada\` or \`sh -s -- --single-user\`.
# It asks for sudo to write /wrath and /etc.
set -eu

cache="$url"
key="$key"
grapes="$grapes"
wrath="$wrath"
archives="$archives"
EOF
cat <<'EOF'
say() { printf '%s\n' "$*" >&2; }
fail() { say "error: $*"; exit 1; }

[ "$(uname -s)" = Linux ] || fail "wrath runs on Linux"
[ "$(uname -m)" = x86_64 ] || fail "there are builds for x86_64 only, and this is $(uname -m)"
[ ! -e /run/system ] || fail "this machine runs a wrath system already, which has wrath"
for tool in curl tar zstd sha256sum; do
  command -v "$tool" >/dev/null || fail "$tool is missing; install it and run this again"
done
if [ "$(id -u)" -eq 0 ]; then
  sudo=""
else
  command -v sudo >/dev/null || fail "run this as root, or install sudo"
  sudo=sudo
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
$sudo mkdir -p /wrath/store
printf '%s' "$archives" | while read -r sum path; do
  [ -n "$path" ] || continue
  [ ! -e "/wrath/store/$path" ] || continue
  say "fetching $path"
  file="$tmp/$path.tar.zst"
  partial="/wrath/store/$path.partial"
  curl -fsSL -o "$file" "$cache/paths/$path.tar.zst"
  echo "$sum  $file" | sha256sum -c --quiet - \
    || fail "$path from $cache isn't what this script expects"
  $sudo rm -rf "$partial"
  $sudo mkdir "$partial"
  # Owners and setuid bits stay out, as when wrath fetches it.
  zstd -dcq "$file" | $sudo tar --no-same-owner --no-same-permissions -xf - -C "$partial"
  $sudo mv "$partial" "/wrath/store/$path"
  rm -f "$file"
done

case " $* " in
  *" --grapes "*|*" --grapes="*|*" --remove "*) ;;
  *) set -- --grapes "$grapes" "$@" ;;
esac
$sudo "/wrath/store/$wrath/bin/wrath" setup --cache "$cache" --cache-key "$key" "$@"
say ""
say "Next: describe your home in ~/.config/wrath/home.toml, for example"
say '  packages = ["jq"]'
say "then run \`wrath apply\` (from a new login, or as /wrath/bin/wrath apply now)."
EOF
