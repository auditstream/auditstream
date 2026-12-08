# Fuzz targets

[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) targets for the code that reads untrusted input. This crate is its own workspace, outside the root one, so `cargo xtask ci` and the MSRV check do not build it. [ClusterFuzzLite](https://google.github.io/clusterfuzzlite/) runs the targets in CI ([`fuzz.yml`](../.github/workflows/fuzz.yml)): for 5 minutes on pull requests that change what they fuzz, and for 30 minutes every week.

| Target | Input | Checks |
| --- | --- | --- |
| `transport_decode` | SQL text | `decode` of the trailing comment never panics; a valid actor deserializes or fails with an error |
| `resolve_precedence` | SQL, `auditstream.actor` setting and JWT claims, separated by `0xFF` | An actor comes with a source that carries one; a resolved actor and context, sent back as the setting, resolve to the same values |
| `actor` | Actor payload JSON | A payload that deserializes and encodes is decoded back from the tagged SQL to the same actor and context, and encodes to the same text again |
| `json` | Any text | `RawJson` accepts what `to_value` accepts and keeps its own output; without `serde_json`'s reserved keys, `to_value` agrees with `serde_json` |
| `diff` | Two JSON values, separated by `0xFF` | `diff::changed` is empty for a value against itself, symmetric, and in `jsonb` key order without repeats |
| `redact` | `before` and `after` JSON, separated by `0xFF` | Masked keys hold `"[redacted]"`, removed keys are gone from both and from `changed`, and a failed redaction leaves the event unchanged |
| `sanitize_terminal` | Any text | The CLI's output sanitizer leaves no control, bidirectional or separator character, never lengthens the text, and is idempotent |

Each target starts from a seed corpus that [`seed-corpora.py`](seed-corpora.py) derives from [`spec/conformance/`](../spec/conformance), plus a few edge cases.

## Running locally

cargo-fuzz needs a nightly toolchain:

```sh
rustup toolchain install nightly --profile minimal
cargo install cargo-fuzz --locked
python3 fuzz/seed-corpora.py fuzz/corpus
cargo +nightly fuzz run json fuzz/corpus/json -- -max_total_time=60
```

`cargo +nightly fuzz list` lists the targets. A crash leaves its input in `fuzz/artifacts/<target>/`; `cargo +nightly fuzz run <target> <file>` replays it. `fuzz/corpus` and `fuzz/artifacts` are ignored by git.

To build the targets as ClusterFuzzLite does, with AddressSanitizer in the image of [`.clusterfuzzlite/Dockerfile`](../.clusterfuzzlite/Dockerfile), run the image's `compile` with the checkout copied to `/src/auditstream`, and `FUZZING_ENGINE=libfuzzer`, `SANITIZER=address` and `FUZZING_LANGUAGE=rust` set. The fuzzers and seed corpora appear in `/out`.
