#!/usr/bin/env bash
set -euo pipefail
image=getmeili/meilisearch:v1.15.2
docker pull "$image"
docker image inspect --format '{{index .RepoDigests 0}}' "$image"
