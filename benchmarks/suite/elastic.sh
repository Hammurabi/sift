#!/usr/bin/env bash
set -euo pipefail
image=docker.elastic.co/elasticsearch/elasticsearch:8.17.6
docker pull "$image"
docker image inspect --format '{{index .RepoDigests 0}}' "$image"
