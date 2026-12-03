#!/usr/bin/env bash
# Checks that every place naming the Rust toolchain agrees with rust-toolchain.toml's pinned
# channel: the CI workflows' dtolnay/rust-toolchain `toolchain:` inputs and the Dockerfiles'
# rust:<version> builder images. Run from the repository root. Exits non-zero, listing each mismatch.
set -euo pipefail

channel=$(sed -n 's/^channel = "\(.*\)"$/\1/p' rust-toolchain.toml)
if [[ ! "$channel" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "rust-toolchain.toml must pin an exact version (e.g. \"1.100.0\"), found: \"${channel}\"" >&2
  exit 1
fi

status=0
# Each dtolnay/rust-toolchain step must name the toolchain in its `toolchain:` input; the action's
# own refs exist only for some versions, so the ref is @master. Reports "<file>:<line> <toolchain>"
# per step, or "<file>:<line> -" when the step has no `toolchain:` input.
while IFS= read -r line; do
  location=${line%% *}
  toolchain=${line#* }
  if [[ "$toolchain" != "$channel" ]]; then
    echo "${location}: dtolnay/rust-toolchain step uses toolchain '${toolchain}', expected '${channel}'" >&2
    status=1
  fi
done < <(
  for workflow in .github/workflows/*.yml; do
    awk -v file="$workflow" '
      function report() { if (step) print file ":" step " " (toolchain == "" ? "-" : toolchain) }
      /uses: dtolnay\/rust-toolchain@/ { report(); step = NR; toolchain = ""; next }
      step && /^[[:space:]]*- / { report(); step = 0 }
      step && /^[[:space:]]*toolchain:/ { toolchain = $2 }
      END { report() }
    ' "$workflow"
  done
)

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
