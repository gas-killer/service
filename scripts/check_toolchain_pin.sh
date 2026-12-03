#!/usr/bin/env bash
# Checks that every place naming the Rust toolchain agrees with rust-toolchain.toml's pinned
# channel:
#   - each CI workflow's dtolnay/rust-toolchain step, through its `toolchain:` input;
#   - each Dockerfile stage built `FROM rust:<version>`;
#   - each such stage's `ENV RUSTUP_TOOLCHAIN`, which must be set, so the build uses the image's
#     toolchain rather than downloading what the toolchain file lists.
# Runs from any directory in the repository, under bash 3.2 or later and any POSIX awk. Exits
# non-zero, listing each mismatch.
set -euo pipefail

cd "$(git rev-parse --show-toplevel)"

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
# the action's own refs exist only for some versions. Prints "<file>:<line> <toolchain>" per
# step, or "<file>:<line> -" when the step has no `toolchain:` input.
#
# A step's keys sit at the column of its `uses:`. The step ends at the first line indented less
# than that (the next step's `- `, or the next job), so a `toolchain:` key elsewhere in the file
# is never taken for the step's. Comment lines are skipped. Quotes around the value are stripped.
scan_workflow() {
  awk -v file="$1" '
    function indent(line) { match(line, /^ */); return RLENGTH }
    function report() {
      if (step) print file ":" step " " (toolchain == "" ? "-" : toolchain)
      step = 0
    }
    /^[[:space:]]*#/ || /^[[:space:]]*$/ { next }
    step && indent($0) < keys { report() }
    /^[[:space:]]*(-[[:space:]]+)?uses:[[:space:]]*["\047]?dtolnay\/rust-toolchain@/ {
      report()
      step = NR
      toolchain = ""
      keys = index($0, "uses:") - 1
      next
    }
    step && indent($0) > keys && /^[[:space:]]*toolchain:/ {
      t = $0
      sub(/^[[:space:]]*toolchain:[[:space:]]*/, "", t)
      sub(/[[:space:]]+#.*$/, "", t)
      gsub(/["\047[:space:]]/, "", t)
      toolchain = t
    }
    END { report() }
  ' "$1"
}

# Dockerfiles: per stage. Prints "<file>:<line> <version> <rustup_toolchain>" for each stage
# whose image is Docker Hub's rust (with or without a docker.io/ or library/ prefix), where
# <version> is the tag cut at its first "-" or "@" ("untagged" when there is none) and
# <rustup_toolchain> is the stage's own ENV RUSTUP_TOOLCHAIN value ("-" when unset). Keywords
# are matched in any case; --platform and other FROM flags are skipped.
scan_dockerfile() {
  awk -v file="$1" '
    function report() {
      if (rust) print file ":" from " " version " " (toolchain == "" ? "-" : toolchain)
      rust = 0
    }
    {
      line = $0
      sub(/^[[:space:]]+/, "", line)
      split(line, word, /[[:space:]]+/)
      keyword = toupper(word[1])
    }
    keyword == "FROM" {
      report()
      image = ""
      for (i = 2; word[i] != ""; i++) {
        if (word[i] !~ /^--/) { image = tolower(word[i]); break }
      }
      sub(/^docker\.io\//, "", image)
      sub(/^library\//, "", image)
      if (image == "rust" || image ~ /^rust[:@]/) {
        rust = 1
        from = NR
        toolchain = ""
        version = "untagged"
        if (image ~ /^rust:/) {
          version = substr(image, 6)
          sub(/[-@].*$/, "", version)
        }
      }
      next
    }
    rust && keyword == "ENV" {
      rest = substr(line, 4)
      if (match(rest, /RUSTUP_TOOLCHAIN[=[:space:]]+["\047]?[^"\047[:space:]]+/)) {
        value = substr(rest, RSTART, RLENGTH)
        sub(/^RUSTUP_TOOLCHAIN[=[:space:]]+["\047]?/, "", value)
        toolchain = value
      }
    }
    END { report() }
  ' "$1"
}

while IFS= read -r workflow; do
  while read -r location toolchain; do
    if [[ "$toolchain" != "$channel" ]]; then
      fail "${location}: dtolnay/rust-toolchain step uses toolchain '${toolchain}', expected '${channel}'"
    fi
  done < <(scan_workflow "$workflow")
done < <(git ls-files '.github/workflows/*.yml' '.github/workflows/*.yaml')

while IFS= read -r dockerfile; do
  while read -r location version toolchain; do
    if [[ "$version" != "$channel" ]]; then
      fail "${location}: FROM rust:${version}, expected rust:${channel}"
    fi
    if [[ "$toolchain" != "$channel" ]]; then
      fail "${location}: this stage's ENV RUSTUP_TOOLCHAIN is '${toolchain/#-/unset}', expected '${channel}'"
    fi
  done < <(scan_dockerfile "$dockerfile")
done < <(git ls-files '*Dockerfile*')

if [[ $status -eq 0 ]]; then
  echo "Rust toolchain pinned to ${channel} everywhere"
fi
exit $status
