# syntax=docker/dockerfile:1
# crate-vault image: the Rust binary + ffmpeg (video thumbnails).

FROM rust:1-bookworm AS build
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
# Cache mounts keep dependency downloads and incremental builds between runs.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target \
    cargo build --release --locked \
 && cp target/release/crate-vault /crate-vault

# Ubuntu 24.04 ships ffmpeg 6.1, the version whose input-whitelist behaviour is tested (docs/ARCHITECTURE.md).
FROM ubuntu:24.04
# Video thumbnails need ffmpeg, which adds ~700 MB. Build without it:
#   docker compose build --build-arg WITH_FFMPEG=false   (and set thumbnail.video = false)
ARG WITH_FFMPEG=true
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && if [ "$WITH_FFMPEG" = "true" ]; then apt-get install -y --no-install-recommends ffmpeg; fi \
 && rm -rf /var/lib/apt/lists/* \
 # uid/gid 10001 is shared with the nginx container (see docker-compose.yml)
 && groupadd --gid 10001 crate \
 && useradd --uid 10001 --gid 10001 --no-create-home --shell /usr/sbin/nologin crate \
 && install -d -o crate -g crate -m 0750 /srv/crate-vault
COPY --from=build /crate-vault /usr/local/bin/crate-vault

USER 10001:10001
ENV CRATE_STORAGE_ROOT=/srv/crate-vault \
    CRATE_LISTEN=0.0.0.0:8088 \
    RUST_LOG=info
# Files 0640 / dirs 0750 are set explicitly by the app; umask keeps anything else private too.
VOLUME ["/srv/crate-vault"]
EXPOSE 8088
ENTRYPOINT ["crate-vault"]
CMD ["serve"]
