# syntax=docker/dockerfile:1
FROM rust:1.100.1-trixie@sha256:197e079cca950a0a98a9f397bc58ba4a2f5880904437a92cd43c02bf42245401 AS build
WORKDIR /src
RUN apt-get update && apt-get install -y --no-install-recommends cmake \
    && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock build.rs ./
COPY crates/ crates/
COPY migrations/ migrations/
COPY src/ src/
ENV CARGO_PROFILE_RELEASE_STRIP=symbols
ARG TARGETARCH
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=metadata-${TARGETARCH},target=/src/target,sharing=locked \
    cargo build --locked --release --bin heya-metadata \
    && install -m 0755 target/release/heya-metadata /usr/local/bin/heya-metadata

FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates gpgv liblzma5 \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 heya \
    && useradd --uid 10001 --gid heya --create-home --shell /usr/sbin/nologin heya
COPY --from=build /usr/local/bin/heya-metadata /usr/local/bin/
LABEL org.opencontainers.image.title="Heya Metadata" \
      org.opencontainers.image.source="https://github.com/HeyaMedia/HeyaMetadata"
USER 10001:10001
WORKDIR /home/heya
ENV HEYA_METADATA_LISTEN=0.0.0.0:3071
EXPOSE 3071
ENTRYPOINT ["/usr/local/bin/heya-metadata"]
CMD ["serve"]
