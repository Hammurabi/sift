#!/usr/bin/env bash
set -euo pipefail
# Keep the download outside all measured phases. The runner forbids implicit pulls.
image=$(python3 -I benchmarks/suite/vespa.py)
docker pull "$image"
docker image inspect --format '{{index .RepoDigests 0}}' "$image"
