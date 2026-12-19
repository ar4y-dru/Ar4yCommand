#!/bin/sh
# Use only public images. Ignore runner-specific Docker Hub credentials.
set -eu
image=$1
export DOCKER_CONFIG
DOCKER_CONFIG=$(mktemp -d)
trap 'rm -rf -- "$DOCKER_CONFIG"' EXIT
if docker pull "$image"; then exit 0; fi
case "$image" in
    opensuse/leap:*) mirror="registry.opensuse.org/$image" ;;
    registry.opensuse.org/*) mirror="${image#registry.opensuse.org/}" ;;
    *) mirror="mirror.gcr.io/library/$image" ;;
esac
docker pull "$mirror"
if [ "$image" != "$mirror" ]; then docker tag "$mirror" "$image"; fi
