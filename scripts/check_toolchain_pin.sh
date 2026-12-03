#!/usr/bin/env bash
# Checks that every place naming the Rust toolchain agrees with rust-toolchain.toml's pinned
# channel: the CI workflows' dtolnay/rust-toolchain refs and the Dockerfiles' rust:<version>
# builder images. Run from the repository root. Exits non-zero, listing each mismatch.
set -euo pipefail

channel=$(sed -n 's/^channel = "\(.*\)"$/\1/p' rust-toolchain.toml)
if [[ ! "$channel" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "rust-toolchain.toml must pin an exact version (e.g. \"1.100.0\"), found: \"${channel}\"" >&2
  exit 1
fi

status=0
while IFS= read -r line; do
  ref=${line##*dtolnay/rust-toolchain@}
  if [[ "$ref" != "$channel" ]]; then
    echo "${line%%:*}: dtolnay/rust-toolchain@${ref}, expected @${channel}" >&2
    status=1
  fi
done < <(grep -rHo 'dtolnay/rust-toolchain@[^[:space:]]*' .github/workflows)

while IFS= read -r line; do
  image=${line#*FROM rust:}
  version=${image%%-*}
  if [[ "$version" != "$channel" ]]; then
    echo "${line%%:*}: rust:${image%% *}, expected rust:${channel}-..." >&2
    status=1
  fi
done < <(grep -rH '^FROM rust:' --include=Dockerfile .)

if [[ $status -eq 0 ]]; then
  echo "Rust toolchain pinned to ${channel} everywhere"
fi
exit $status
