#!/usr/bin/env bash
set -euo pipefail
# docker.elastic.co/elasticsearch/elasticsearch:8.17.6
image=docker.elastic.co/elasticsearch/elasticsearch@sha256:d954ee9958a1c5ff4098820fefdaca32c0cf19c573662ec89ba04bd122c19901
docker pull "$image"
docker image inspect --format '{{index .RepoDigests 0}}' "$image"
