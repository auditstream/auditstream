# ClusterFuzzLite build image for the fuzz targets in fuzz/ (#155), used by .github/workflows/fuzz.yml.
FROM gcr.io/oss-fuzz-base/base-builder-rust@sha256:f60111916a200cfa7ec392ffbb2ae38aabbfa56128882ca3963188e1fae98da3

# The image's nightly (nightly-2025-09-05) predates Rust 1.96, the MSRV of auditstream-core.
ENV RUSTUP_TOOLCHAIN=nightly-2026-12-08
RUN rustup toolchain install "$RUSTUP_TOOLCHAIN" --profile minimal --component rust-src

# Only what the fuzz targets build from: auditstream-core and the workspace manifest it inherits
# from, the CLI's sanitizer, fuzz/ and the conformance fixtures of the seed corpora.
# Dockerfile.dockerignore, next to this file, replaces the root .dockerignore (which keeps only
# dist-bin/ for the release image) and admits the same paths.
COPY Cargo.toml $SRC/auditstream/
COPY crates/auditstream-core $SRC/auditstream/crates/auditstream-core
COPY crates/auditstream/src/commands/sanitize.rs $SRC/auditstream/crates/auditstream/src/commands/
COPY fuzz $SRC/auditstream/fuzz
COPY spec/conformance $SRC/auditstream/spec/conformance
COPY .clusterfuzzlite/build.sh $SRC/
WORKDIR $SRC/auditstream
