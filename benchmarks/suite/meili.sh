#!/usr/bin/env bash
set -euo pipefail
# getmeili/meilisearch:v1.15.2
image=getmeili/meilisearch@sha256:fe500cf9cca05cb9f027981583f28eccf17d35d94499c1f8b7b844e7418152fc
docker pull "$image"
docker image inspect --format '{{index .RepoDigests 0}}' "$image"
