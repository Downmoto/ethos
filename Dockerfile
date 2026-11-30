FROM rust:1.100.0-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates/ ./crates/
RUN cargo build --workspace --release --locked

FROM debian:bookworm-slim
COPY --from=build /src/target/release/ethos /usr/local/bin/ethos
ENV ETHOS_HOME=/data
ENTRYPOINT ["/usr/local/bin/ethos"]
CMD ["run"]
