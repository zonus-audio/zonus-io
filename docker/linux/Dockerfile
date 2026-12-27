# The Linux check of zonus-io (P3 brief, steps 4 and 5): Ubuntu, Rust, a JACK server that runs on
# its dummy driver (no sound card in a container), JACK's and ALSA's development files (jack-sys
# asks pkg-config even when it loads libjack at run time). The ALSA sequencer is the host
# kernel's, passed in as /dev/snd/seq (run-from-mac.sh does).
FROM ubuntu:24.04
ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update -qq && apt-get install -y -qq --no-install-recommends \
        ca-certificates curl build-essential pkg-config git \
        jackd2 libjack-jackd2-dev libasound2-dev alsa-utils \
    && rm -rf /var/lib/apt/lists/*
# The toolchain the Mac uses.
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y -q --profile minimal --default-toolchain 1.93.1 \
    && /root/.cargo/bin/rustup component add clippy
ENV PATH=/root/.cargo/bin:$PATH
