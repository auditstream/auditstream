# ClusterFuzzLite build image for the fuzz targets in fuzz/ (#155), used by .github/workflows/fuzz.yml.
FROM gcr.io/oss-fuzz-base/base-builder-rust@sha256:f60111916a200cfa7ec392ffbb2ae38aabbfa56128882ca3963188e1fae98da3

# The image's nightly (nightly-2025-09-05) predates Rust 1.96, the MSRV of auditstream-core.
ENV RUSTUP_TOOLCHAIN=nightly-2026-12-08
RUN rustup toolchain install "$RUSTUP_TOOLCHAIN" --profile minimal --component rust-src

# ClusterFuzzLite copies its checkout to $SRC/auditstream before it runs $SRC/build.sh, so the
# image holds no copy of the source: the root .dockerignore leaves the build context empty.
WORKDIR $SRC/auditstream
RUN ln -s "$SRC/auditstream/.clusterfuzzlite/build.sh" "$SRC/build.sh"
