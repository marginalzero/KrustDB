FROM rust:1.91-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY engine engine
COPY capi capi
RUN cargo build --locked --release -p krustdb-engine --bin krustdb

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends libcurl4 ca-certificates && rm -rf /var/lib/apt/lists/*
RUN useradd --system --uid 10001 --home-dir /data --create-home krustdb
COPY --from=build /src/target/release/krustdb /usr/local/bin/krustdb
COPY LICENSE /usr/share/doc/krustdb/LICENSE
WORKDIR /data
USER 10001
VOLUME ["/data"]
ENTRYPOINT ["krustdb"]
CMD ["-L","store.log","-p","5010"]
