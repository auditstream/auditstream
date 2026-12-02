# E010's image (PostgreSQL 19 with its server headers and the C research extension) plus the same trigger
# functions written in Rust with pgrx 0.20.1, built against the same headers.
FROM auditstream-research-native:19-e010
RUN apt-get update && apt-get install -y --no-install-recommends curl ca-certificates pkg-config libclang-dev clang \
 && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.99.1
RUN cargo install cargo-pgrx --version 0.20.1 --locked
RUN cargo pgrx init --pg19 /usr/lib/postgresql/19/bin/pg_config
COPY . /src-rs
RUN cd /src-rs && cargo pgrx install --release --pg-config /usr/lib/postgresql/19/bin/pg_config
