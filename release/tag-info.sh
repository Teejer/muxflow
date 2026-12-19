#!/usr/bin/env bash
# Parse the release tag. iOS uploads are opt-in; only RC tags are prereleases.
# The iOS suffix only switches the upload on; it is never part of the release name.
# A bare -N suffix is the fork's own revision on top of an upstream version
# (v0.1.46-1): the tree keeps the upstream X.Y.Z, the release is named
# X.Y.Z-N, and it is not a prerelease.
set -euo pipefail

tag=${1:?usage: tag-info.sh vX.Y.Z[-N][-rc.N][-ios[-internal]]}
if [[ ! "$tag" =~ ^v([0-9]+\.[0-9]+\.[0-9]+)(-([0-9]+))?(-rc\.[0-9]+)?(-ios(-internal)?)?$ ]]; then
  printf 'Unsupported release tag: %s\n' "$tag" >&2
  exit 1
fi
version=${BASH_REMATCH[1]}
fork_revision=${BASH_REMATCH[3]}
rc=${BASH_REMATCH[4]}
ios_suffix=${BASH_REMATCH[5]}
name=$version${fork_revision:+-$fork_revision}$rc
prerelease=false
[[ -z "$rc" ]] || prerelease=true
audience=none
if [[ -n "$ios_suffix" ]]; then
  audience=external
  [[ -z "${BASH_REMATCH[6]}" ]] || audience=internal
fi
printf 'version=%s\nname=%s\nprerelease=%s\nios_audience=%s\n' "$version" "$name" "$prerelease" "$audience"
