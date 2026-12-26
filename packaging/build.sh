#!/bin/sh
# Purpose: Make the .deb and .rpm of a built image, each in a repository of its own.
# Caller: .github/workflows/packages.yml, or `sh packaging/build.sh <image> <version> <new-directory>`.
# Dependencies: Docker.
# Main functions: Copy the files out of the image, run nfpm, index both repositories.
# Side effects: Creates the output directory. Uses and removes a stopped container.
set -eu

image=${1:?usage: build.sh <image> <version> <new-directory>}
version=${2:?version}
mkdir "${3:?new directory}"
out=$(cd "$3" && pwd)
here=$(cd "$(dirname "$0")" && pwd)

work=$(mktemp -d)
cp "$here/nfpm.yaml" "$here/zenith.service" "$here/zenith.env" "$work/"
mkdir "$work/root" "$out/deb" "$out/rpm"
container=$(docker create "$image")
docker cp "$container:/usr/local/bin/zenith" "$work/root/zenith"
docker cp "$container:/usr/share/zenith/frontend" "$work/root/frontend"
docker cp "$container:/usr/share/zenith/fonts" "$work/root/fonts"
docker rm "$container" >/dev/null

for kind in deb rpm; do
  docker run --rm -e VERSION="$version" -v "$work:/work" -v "$out/$kind:/out" -w /work \
    goreleaser/nfpm:v2.41.0 package --packager "$kind" --target /out/
done
docker run --rm -v "$out/deb:/repo" -w /repo debian:12 sh -c \
  'apt-get update -qq && apt-get install -qq -y dpkg-dev >/dev/null && dpkg-scanpackages . >Packages'
docker run --rm -v "$out/rpm:/repo" fedora:41 sh -c \
  'dnf install -q -y createrepo_c >/dev/null && createrepo_c /repo'
