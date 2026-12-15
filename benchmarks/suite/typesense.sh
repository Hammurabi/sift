#!/usr/bin/env bash
set -euo pipefail
image=typesense/typesense:30.2
docker pull "$image"
docker image inspect --format '{{index .RepoDigests 0}}' "$image"
