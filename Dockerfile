# syntax=docker/dockerfile:1
FROM rust:1.100.1-trixie@sha256:d8efef4176c256ac3b3a94cb964ce570e37906df5a818b4e8a0993a886b5932f AS build
WORKDIR /src
RUN apt-get update && apt-get install -y --no-install-recommends cmake \
    && rm -rf /var/lib/apt/lists/*
# Preserve compiled dependencies as an exportable layer across version tags.
ARG TARGETARCH
RUN case "$TARGETARCH" in \
        amd64) arch=x86_64; checksum=70ef940ef90d04d122f0176fdb8d6c39069191b484a1eaa29b327370c2e1c3c0 ;; \
        arm64) arch=aarch64; checksum=a47e13fba89c2895f5a5c3d0844acd2a5fd416eceb3a6f9dfb26e28155099f4e ;; \
        *) exit 1 ;; \
    esac \
    && archive="cargo-chef-$arch-unknown-linux-gnu" \
    && curl --retry 3 -fsSL "https://github.com/LukeMathWalker/cargo-chef/releases/download/v0.1.78/$archive.tar.xz" -o /tmp/chef.tar.xz \
    && echo "$checksum  /tmp/chef.tar.xz" | sha256sum --check \
    && tar -xJf /tmp/chef.tar.xz -C /usr/local/cargo/bin --strip-components=1 "$archive/cargo-chef" \
    && rm /tmp/chef.tar.xz
ENV CARGO_PROFILE_RELEASE_STRIP=symbols

FROM build AS planner
COPY Cargo.toml Cargo.lock build.rs ./
COPY crates/ crates/
COPY src/ src/
RUN cargo chef prepare --recipe-path recipe.json

FROM build AS server
COPY --from=planner /src/recipe.json ./
RUN cargo chef cook --release --locked --bin heya-metadata --recipe-path recipe.json
COPY --from=planner /src/ ./
COPY migrations/ migrations/
COPY viewing-orders/ viewing-orders/
RUN cargo build --locked --release --bin heya-metadata \
    && install -m 0755 target/release/heya-metadata /usr/local/bin/heya-metadata

FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979
# The fonts are for names in other scripts on the preview pictures of shared links.
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates gpgv liblzma5 \
        fonts-noto-cjk fonts-noto-ui-core fonts-dejavu-core \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 heya \
    && useradd --uid 10001 --gid heya --create-home --shell /usr/sbin/nologin heya
COPY --from=server /usr/local/bin/heya-metadata /usr/local/bin/
COPY LICENSE /usr/share/doc/heya/
LABEL org.opencontainers.image.title="Heya Metadata" \
      org.opencontainers.image.source="https://github.com/HeyaMedia/HeyaMetadata"
USER 10001:10001
WORKDIR /home/heya
ENV HEYA_METADATA_LISTEN=0.0.0.0:3071
EXPOSE 3071
ENTRYPOINT ["/usr/local/bin/heya-metadata"]
CMD ["serve"]
