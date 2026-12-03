#!/usr/bin/env bash
# Checks that every place naming the Rust toolchain agrees with rust-toolchain.toml's pinned
# channel:
#   - each CI workflow's dtolnay/rust-toolchain step, through its `toolchain:` input;
#   - each Dockerfile's `FROM rust:<version>` builder image;
#   - each such Dockerfile's `ENV RUSTUP_TOOLCHAIN`, which must be set, so the build uses the
#     image's toolchain rather than downloading what the toolchain file lists.
# Run from the repository root. Exits non-zero, listing each mismatch.
set -euo pipefail

channel=$(sed -n 's/^channel = "\(.*\)"$/\1/p' rust-toolchain.toml)
if [[ ! "$channel" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "rust-toolchain.toml must pin an exact version (e.g. \"1.100.0\"), found: \"${channel}\"" >&2
  exit 1
fi

status=0
fail() {
  echo "$1" >&2
  status=1
}

# Workflows: each dtolnay/rust-toolchain step must name the toolchain in its `toolchain:` input;
# the action's own refs exist only for some versions. The awk prints "<file>:<line> <toolchain>"
# per step, or "<file>:<line> -" when the step has no `toolchain:` input. Quotes are stripped.
mapfile -t workflows < <(git ls-files '.github/workflows/*.yml' '.github/workflows/*.yaml')
while IFS= read -r line; do
  location=${line%% *}
  toolchain=${line#* }
  if [[ "$toolchain" != "$channel" ]]; then
    fail "${location}: dtolnay/rust-toolchain step uses toolchain '${toolchain}', expected '${channel}'"
  fi
done < <(
  for workflow in "${workflows[@]}"; do
    awk -v file="$workflow" '
      function report() { if (step) print file ":" step " " (toolchain == "" ? "-" : toolchain) }
      /uses:[[:space:]]*dtolnay\/rust-toolchain@/ { report(); step = NR; toolchain = ""; next }
      step && /^[[:space:]]*- / { report(); step = 0 }
      step && /^[[:space:]]*toolchain:/ { t = $2; gsub(/["\047]/, "", t); toolchain = t }
      END { report() }
    ' "$workflow"
  done
)

# Dockerfiles: tracked files whose name contains "Dockerfile". A `FROM rust:<version>` image
# (with or without --platform flags, any case) must use the channel, and the file must then set
# `ENV RUSTUP_TOOLCHAIN=<channel>`.
mapfile -t dockerfiles < <(git ls-files '*Dockerfile*')
for dockerfile in "${dockerfiles[@]}"; do
  uses_rust_image=0
  while IFS= read -r image; do
    uses_rust_image=1
    version=${image%%[-[:space:]]*}
    if [[ "$version" != "$channel" ]]; then
      fail "${dockerfile}: FROM rust:${version}, expected rust:${channel}"
    fi
  done < <(grep -iE '^FROM[[:space:]]+(--[^[:space:]]+[[:space:]]+)*rust:' "$dockerfile" \
    | sed -E 's/^.*rust:([^[:space:]]+).*$/\1/')
  if [[ $uses_rust_image -eq 1 ]]; then
    pinned=$(sed -nE 's/^ENV[[:space:]]+RUSTUP_TOOLCHAIN[=[:space:]]+"?([^"[:space:]]+)"?.*$/\1/p' "$dockerfile")
    if [[ "$pinned" != "$channel" ]]; then
      fail "${dockerfile}: ENV RUSTUP_TOOLCHAIN is '${pinned:-unset}', expected '${channel}'"
    fi
  fi
done

if [[ $status -eq 0 ]]; then
  echo "Rust toolchain pinned to ${channel} everywhere"
fi
exit $status
