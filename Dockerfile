# syntax=docker/dockerfile:1@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183

# Two ways to the same image: a plain `docker build .` compiles volamos in
# the `builder` stage; the published image is `--target release`, at the end,
# which copies in binaries built already and never runs `builder`.
#
# Multi-arch static build (issue #19). `rust:alpine`'s default target is
# already `*-unknown-linux-musl` for whatever platform buildx selects (via
# `--platform linux/amd64,linux/arm64`) -- musl targets link libc
# statically by default, so no `--target`/cross-linker setup is needed:
# each platform's build stage just compiles natively for itself, under
# QEMU emulation when that platform isn't the host's own.
FROM rust:alpine@sha256:1906bb6dd3d6de828a5b0707f06fb35c1f1de4e79c3bceb0193df54e7caa6d32 AS builder

ARG TARGETPLATFORM

RUN apk add --no-cache musl-dev

WORKDIR /src
COPY . .

# BuildKit cache mounts for the cargo registry and target dir -- these
# aren't part of the final image layer (only /volamos, copied out below,
# is), but persist across builds via CI's `cache-from`/`cache-to:
# type=gha`, so a source change no longer forces refetching every crate
# and recompiling from a clean target dir. IDs are keyed by
# $TARGETPLATFORM so amd64/arm64 (built concurrently in the multi-arch
# job) don't lock-contend on the same cache.
RUN --mount=type=cache,target=/usr/local/cargo/registry,id=cargo-registry-${TARGETPLATFORM} \
    --mount=type=cache,target=/src/target,id=cargo-target-${TARGETPLATFORM} \
    cargo build --release -p volamos && \
    cp target/release/volamos /volamos

# distroless static + nonroot: no libc at all (matching the fully static
# musl binary above), no shell, runs as an unprivileged user by default --
# see docs/plan.md's Phase 6 section for why this over plain `scratch`.
FROM gcr.io/distroless/static-debian12:nonroot@sha256:afa5c872c891853ca7fcf1f12c3edb23f7eeef36189728842dd51042ff57f7ab AS runtime

# The project's own fixture corpus (small, hand-assembled AmigaOS test
# programs) -- lets `docker run volamos /fixtures/echoargs ...` work out
# of the box without a volume mount, and is what CI's behavioral
# validation step below runs against. Real (licensed) Amiga toolchains
# like SAS/C are never bundled here -- see fixtures/README.md.
COPY fixtures/ /fixtures/

ENTRYPOINT ["/usr/local/bin/volamos"]

# The published image (`--target release`): the release's own tested
# binaries, which .github/workflows/release-please.yml puts in
# dist/<arch>/, instead of a second build of them.
FROM runtime AS release
ARG TARGETARCH
COPY dist/${TARGETARCH}/volamos /usr/local/bin/volamos

# The default, for a plain `docker build .`: built from this source tree.
FROM runtime
COPY --from=builder /volamos /usr/local/bin/volamos
