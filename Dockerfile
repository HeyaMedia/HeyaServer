# syntax=docker/dockerfile:1
FROM rust:1.100.1-trixie@sha256:197e079cca950a0a98a9f397bc58ba4a2f5880904437a92cd43c02bf42245401 AS build
ARG TARGETARCH
RUN test "$TARGETARCH" = amd64 \
    && rm -f /etc/apt/sources.list.d/debian.sources \
    && echo 'deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/20261215T000000Z/ trixie main' > /etc/apt/sources.list \
    && apt-get update && apt-get install -y --no-install-recommends cmake \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY Cargo.toml Cargo.lock build.rs ./
COPY vendor/metadata/ vendor/metadata/
RUN sha256sum --check vendor/metadata/SHA256SUMS \
    && mkdir src && touch src/main.rs \
    && cargo fetch --locked --target x86_64-unknown-linux-gnu
COPY src/ src/
COPY migrations/ migrations/
ENV CARGO_PROFILE_RELEASE_STRIP=symbols CARGO_INCREMENTAL=0
RUN --mount=type=cache,target=/src/target,id=heya-amd64-1.100.1,sharing=locked \
    cargo build --locked --release --bin heya \
    && install -Dm755 target/release/heya /out/bin/heya \
    && mkdir -p /out/lib \
    && find target/release -maxdepth 1 -name 'libonnxruntime*.so*' -exec cp -L '{}' /out/lib/ \;

FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0
COPY --from=build /etc/apt/sources.list /etc/apt/sources.list
RUN rm -f /etc/apt/sources.list.d/debian.sources \
    && apt-get update && apt-get install -y --no-install-recommends ca-certificates ffmpeg libarchive-tools libgomp1 libvulkan1 curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 heya \
    && useradd --uid 10001 --gid heya --create-home --shell /usr/sbin/nologin heya \
    && install -d -o heya -g heya -m 0700 /var/lib/heya
COPY --from=build /out/ /usr/local/
RUN ldconfig
LABEL org.opencontainers.image.title="Heya Server" \
      org.opencontainers.image.source="https://github.com/HeyaMedia/HeyaServer"
USER 10001:10001
WORKDIR /home/heya
ENV HEYA_LISTEN=0.0.0.0:3070 HEYA_DATA_DIR=/var/lib/heya HEYA_MIN_FREE_MIB=1024
EXPOSE 3070
HEALTHCHECK --interval=30s --timeout=6s --start-period=20s CMD curl --fail --silent --max-time 4 http://127.0.0.1:3070/health/ready || exit 1
ENTRYPOINT ["/usr/local/bin/heya"]
CMD ["serve"]
