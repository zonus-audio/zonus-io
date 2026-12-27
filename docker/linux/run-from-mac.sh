#!/bin/sh
# The Linux check from a Mac: builds the image, stages a fresh copy of the workspace under $HOME,
# and runs run.sh on it with the kernel's sequencer passed in. Logs and `status` land in
# $HOME/.cache/zonus-io-docker-log.
#
# Why a copy: Docker on macOS showed a stale view of files changed in a mounted folder (a file
# cut short, an old test binary run), and it mounts nothing from outside $HOME (the session
# scratchpad mounts empty).
set -eu
here=$(cd "$(dirname "$0")/../.." && pwd)
stage="$HOME/.cache/zonus-io-docker-src"
log="$HOME/.cache/zonus-io-docker-log"
mkdir -p "$stage" "$log"
docker build -q -t zonus-io-linux "$here/docker/linux" > /dev/null
rsync -a --delete --exclude target --exclude .git "$here"/ "$stage"/
test -f "$stage/Cargo.toml" || { echo "the staged copy is empty" >&2; exit 1; }
docker run --rm --device /dev/snd/seq -v "$stage":/src:ro -v zonus-io-target:/target \
    -v zonus-io-cargo:/root/.cargo/registry -v "$log":/log zonus-io-linux bash /src/docker/linux/run.sh
cat "$log/status"
! grep -qv '=0$' "$log/status"
