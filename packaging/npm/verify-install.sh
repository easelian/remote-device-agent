#!/usr/bin/env bash
set -euo pipefail

# Exercise the public entry points with isolated prefixes and empty caches.
channel=${1:?expected latest, next or both}
version=${2:?expected launcher version}
case "$channel" in latest|next|both) ;; *) echo "Invalid channel: $channel" >&2; exit 2 ;; esac
workspace=$(mktemp -d)
trap 'rm -rf -- "$workspace"' EXIT
package=@easelian/remote-device-agent
failed=0
for tag in latest next; do
  spec=$package
  if [[ $tag == next ]]; then spec="$package@next"; fi
  prefix=$workspace/$tag
  npm install --global --prefix "$prefix" --cache "$prefix/cache" \
    --userconfig /dev/null --registry https://registry.npmjs.org/ \
    --prefer-online --no-audit --no-fund --ignore-scripts "$spec"
  command_path="$prefix/bin/rdh-agent"
  # The other tag may still point to a release from before the rename.
  if [[ $channel != both && $channel != "$tag" && ! -x $command_path ]]; then
    command_path="$prefix/bin/rdh"
  fi
  actual=$("$command_path" --version)
  echo "npm install -g $spec -> $actual"
  if [[ -n ${GITHUB_STEP_SUMMARY:-} ]]; then
    printf -- '- `npm install -g %s` → `%s`\n' "$spec" "$actual" >> "$GITHUB_STEP_SUMMARY"
  fi
  if [[ ( $channel == both || $channel == "$tag" ) && $actual != "$version" ]]; then
    echo "Expected $tag to install $version, got $actual" >&2
    failed=1
  fi
  if [[ $tag == latest ]]; then default=$actual; fi
done
if [[ $default != "$actual" ]]; then
  echo "::notice::Default npm install resolves to $default. @next resolves to $actual."
fi
exit "$failed"
