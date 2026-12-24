#!/usr/bin/env bash
# Prints the kiln_image::artifacts::PINS entries for released kiln-init binaries.
# Usage: scripts/init-pins.sh VERSION DIR   (DIR holds kiln-init-VERSION-{aarch64,x86_64})
set -euo pipefail
version=$1 dir=$2
echo '```rust'
for pair in aarch64:arm64 x86_64:amd64; do
    bin=$dir/kiln-init-$version-${pair%:*}
    cat <<EOF
    Pin {
        kind: ArtifactKind::Init,
        name: "kiln-init",
        version: "$version",
        arch: "${pair#*:}",
        repository: INIT_REPOSITORY,
        digest: "sha256:$(sha256sum "$bin" | cut -d' ' -f1)",
        size: $(wc -c <"$bin" | tr -d ' '),
    },
EOF
done
echo '```'
