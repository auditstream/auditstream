#!/bin/bash -eu
# Builds the fuzz targets of fuzz/ into $OUT, each with its seed corpus from spec/conformance
# (fuzz/seed-corpora.py). Run by ClusterFuzzLite in the image of .clusterfuzzlite/Dockerfile.
cd "$SRC/auditstream"
cargo fuzz build -O --debug-assertions
python3 fuzz/seed-corpora.py "$WORK/seeds"
for target in $(cargo fuzz list); do
  cp "fuzz/target/x86_64-unknown-linux-gnu/release/$target" "$OUT/"
  (cd "$WORK/seeds/$target" && zip -q -r "$OUT/${target}_seed_corpus.zip" .)
done
