#!/usr/bin/env bash
set -euo pipefail
# typesense/typesense:30.2
image=typesense/typesense@sha256:610f2d34b1f93d00762869da2c67736775e5798d19a2c8b91b014b8a0cc1e110
docker pull "$image"
docker image inspect --format '{{index .RepoDigests 0}}' "$image"
