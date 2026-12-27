#!/bin/bash
# Runs inside the container. /src is the workspace (read-only), /log collects one log per step and
# `status` with each step's exit code. From a Mac, run `docker/linux/run-from-mac.sh`, which builds
# the image and mounts a fresh copy of the workspace.
set -u
export CARGO_TARGET_DIR=/target
cd /src
: > /log/status

step() {
    local name=$1
    shift
    "$@" > "/log/$name.log" 2>&1
    local code=$?
    echo "$name=$code" >> /log/status
    echo "step $name: exit $code"
    return $code
}

step build cargo build --locked --workspace --all-targets || exit 1
step clippy cargo clippy --locked --workspace --all-targets -- -D warnings
# A JACK server on the dummy driver: 48 kHz, 256 frames, two capture and two playback ports.
jackd --no-realtime -d dummy -r 48000 -p 256 -C 2 -P 2 > /log/jackd.log 2>&1 &
step jack-up jack_wait -w -t 10
step test cargo test --locked --workspace -- --include-ignored --test-threads=1
# A9 on Linux: the JACK process callback as a RealtimeSanitizer real-time region (the runtime is
# fetched by rtsan-standalone-sys's build script). Every JACK test runs under it but the one that
# allocates on purpose; that one must then abort with `unsafe-library-call`.
export RTSAN_ENABLE=1
step rtsan cargo test --locked -p zonus-audio-io --features rtsan --test jack -- --include-ignored \
    --test-threads=1 --skip an_allocating_callback_is_what_rtsan_catches
# The same on the ALSA stream's callback (its own thread, through the file plug-ins).
step rtsan-alsa cargo test --locked -p zonus-audio-io --features rtsan --test alsa_pcm -- \
    --test-threads=1
step rtsan-live bash -c 'cargo test --locked -p zonus-audio-io --features rtsan --test jack \
    -- --ignored an_allocating_callback_is_what_rtsan_catches 2>&1 \
    | grep -m1 "RealtimeSanitizer: unsafe-library-call"'
