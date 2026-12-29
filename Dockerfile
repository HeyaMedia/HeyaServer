# syntax=docker/dockerfile:1
#
# One file for every Heya Server image, on amd64 and arm64.
#   HEYA_ORT=          CPU and WebGPU inference, VAAPI and QSV conversion (default)
#   HEYA_ORT=cuda      NVIDIA CUDA inference and NVENC (amd64)
#   HEYA_ORT=openvino  Intel OpenVINO inference (amd64)
# The release workflow adds the browser client with `--build-context web=DIR` and
# `--build-arg WEB_DIR=/usr/share/heya/web`.
ARG HEYA_ORT=""
ARG WEB_DIR=""

# Stands in for the browser client when the build supplies none.
FROM scratch AS web
COPY LICENSES.md /

FROM rust:1.100.1-trixie@sha256:197e079cca950a0a98a9f397bc58ba4a2f5880904437a92cd43c02bf42245401 AS base
ARG TARGETARCH
ARG HEYA_ORT
RUN case "$TARGETARCH:$HEYA_ORT" in amd64:|arm64:|amd64:cuda|amd64:openvino) ;; \
        *) echo "no $HEYA_ORT image for $TARGETARCH" >&2; exit 1 ;; esac \
    && rm -f /etc/apt/sources.list.d/debian.sources \
    && echo 'deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/20261215T000000Z/ trixie main' > /etc/apt/sources.list \
    && apt-get update && apt-get install -y --no-install-recommends cmake \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
# The ONNX Runtime download stays beside the build output that links to it.
ENV CARGO_PROFILE_RELEASE_STRIP=symbols CARGO_INCREMENTAL=0 ORT_CACHE_DIR=/src/target/ort-cache

# The checked inputs of the dependencies, without what only a new version of
# Heya changes: its number, and the checksum of Cargo.lock.
FROM base AS manifests
COPY Cargo.toml Cargo.lock ./
COPY crates/base/Cargo.toml crates/base/
COPY crates/assistant/Cargo.toml crates/assistant/
COPY crates/personal/Cargo.toml crates/personal/
COPY crates/play/Cargo.toml crates/play/
COPY crates/browse/Cargo.toml crates/browse/
COPY crates/admin/Cargo.toml crates/admin/
COPY crates/compat/Cargo.toml crates/compat/
COPY crates/engine/Cargo.toml crates/engine/
COPY crates/analysis/Cargo.toml crates/analysis/
COPY crates/imports/Cargo.toml crates/imports/
COPY crates/media/Cargo.toml crates/media/
COPY crates/names/Cargo.toml crates/names/
COPY crates/library/Cargo.toml crates/library/
COPY crates/matching/Cargo.toml crates/matching/
COPY vendor/ vendor/
RUN sha256sum --check vendor/metadata/SHA256SUMS \
    && rm vendor/metadata/SHA256SUMS \
    && sed -i '0,/^version = /s/^version = .*/version = "0.0.0"/' Cargo.toml \
    && sed -i '/^name = "heya"$/{n;s/.*/version = "0.0.0"/}' Cargo.lock

# Every dependency, compiled for an empty program. The release workflow keeps
# this layer in the registry, so it is built again only when one of them changes.
FROM base AS dependencies
ARG TARGETARCH
ARG HEYA_ORT
COPY --from=manifests /src/ ./
RUN mkdir src && touch src/engine.rs && echo 'fn main() {}' > src/main.rs \
    && for crate in crates/*; do mkdir "$crate/src" && touch "$crate/src/lib.rs"; done \
    && if [ -n "$HEYA_ORT" ]; then export RUSTFLAGS="--cfg heya_ort=\"$HEYA_ORT\""; fi \
    && cargo build --locked --release --bin heya \
    && cargo clean --locked --release -p heya -p heya-base -p heya-assistant -p heya-personal -p heya-play -p heya-browse -p heya-admin -p heya-compat -p heya-engine -p heya-analysis -p heya-imports -p heya-server-media -p heya-server-names -p heya-library -p heya-matching \
    && rm -rf src crates Cargo.toml Cargo.lock

FROM dependencies AS build
ARG TARGETARCH
ARG HEYA_ORT
COPY Cargo.toml Cargo.lock ./
COPY src/ src/
COPY crates/ crates/
COPY migrations/ migrations/
# WebGPU's library is linked at start. ONNX Runtime looks for its CUDA and
# OpenVINO providers beside the executable.
RUN if [ -n "$HEYA_ORT" ]; then export RUSTFLAGS="--cfg heya_ort=\"$HEYA_ORT\""; fi \
    && cargo build --locked --release --bin heya \
    && install -Dm755 target/release/heya /out/bin/heya \
    && mkdir -p /out/lib \
    && case "$TARGETARCH:$HEYA_ORT" in \
        amd64:) cp -L target/release/libwebgpu_dawn.so /out/lib/ ;; \
        amd64:*) cp -L target/release/libonnxruntime_providers_shared.so \
                       "target/release/libonnxruntime_providers_$HEYA_ORT.so" /out/bin/ ;; \
    esac

# The compiled program alone. The release workflow compiles it in a job of its
# own and hands it to the image with `--build-context program=DIR`.
FROM scratch AS program
COPY --from=build /out/ /

# jellyfin-ffmpeg (GPL 3) carries its own VA-API, Quick Sync and Vulkan drivers.
FROM scratch AS ffmpeg-amd64
ADD --checksum=sha256:0843ff56bfde8a446d3fbd9c27d547e6324efe475d49b548485a95e91f408a5d \
    https://github.com/jellyfin/jellyfin-ffmpeg/releases/download/v8.1.4-1/jellyfin-ffmpeg8_8.1.4-1-trixie_amd64.deb /ffmpeg.deb
FROM scratch AS ffmpeg-arm64
ADD --checksum=sha256:ef50bbd6160a069fc07db508d78b3e49e773eeffad1e85687429af71714faba6 \
    https://github.com/jellyfin/jellyfin-ffmpeg/releases/download/v8.1.4-1/jellyfin-ffmpeg8_8.1.4-1-trixie_arm64.deb /ffmpeg.deb
FROM ffmpeg-${TARGETARCH} AS ffmpeg

# mesa-vulkan-drivers gives WebGPU inference its Intel and AMD devices.
FROM debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0 AS runtime
# Packages are mounted, not copied: a copied one stays in the image for ever.
RUN --mount=type=bind,from=ffmpeg,source=/ffmpeg.deb,target=/tmp/ffmpeg.deb \
    rm -f /etc/apt/sources.list.d/debian.sources \
    && echo 'deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/20261215T000000Z/ trixie main' > /etc/apt/sources.list \
    && apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl libarchive-tools libgomp1 libvulkan1 mesa-vulkan-drivers /tmp/ffmpeg.deb \
    && ln -s /usr/lib/jellyfin-ffmpeg/ffmpeg /usr/lib/jellyfin-ffmpeg/ffprobe /usr/local/bin/ \
    && rm -rf /var/lib/apt/lists/*

FROM runtime AS libs-cpu

# NVIDIA's CUDA 13 libraries, from their Python packages. The driver libraries
# come from the host through the NVIDIA Container Toolkit.
FROM runtime AS wheels-cuda
ADD --checksum=sha256:9b23c3a1cfd00e47ab730c5f74c5ae75521feb803bf4e65b7870e8b6bbff5f13 \
    https://files.pythonhosted.org/packages/88/50/3e587a53bc63b696945a9d40b61c30d4bf96d811883fd84f0b745a3981ce/nvidia_cuda_runtime-13.5.76-py3-none-manylinux2014_x86_64.manylinux_2_17_x86_64.whl /tmp/wheels/runtime.whl
ADD --checksum=sha256:f174229685d908a1c98313d1ac6c9acb7e5072d6c8c3830c237deb8ea3789ad8 \
    https://files.pythonhosted.org/packages/04/00/2e4c5fea10635a4c722f5d6e6b854ab6846ece521c0f78c6fe873a84e937/nvidia_cublas-13.11.0.59-py3-none-manylinux1_x86_64.manylinux_2_5_x86_64.whl /tmp/wheels/cublas.whl
ADD --checksum=sha256:7a1dc0a6779b2a2f16822b420f36b2c6b1e67efb9f498af913cd21a8acfda16b \
    https://files.pythonhosted.org/packages/ba/87/2019ee052c035e2e7d41bfd2c9eee424972b547113d6f2583d5ffb52dd95/nvidia_curand-10.4.5.76-py3-none-manylinux_2_27_x86_64.whl /tmp/wheels/curand.whl
ADD --checksum=sha256:281e8733cf5fa4b43c062d39b4286a053567ac21f786de87a7c1794bd5e92c82 \
    https://files.pythonhosted.org/packages/b7/93/026d80a7faa58a6df3e2fbefb68f8951362d62d91ef9a7f2cea3d586612f/nvidia_cudnn_cu13-9.29.0.40-py3-none-manylinux_2_27_x86_64.whl /tmp/wheels/cudnn.whl
ADD --checksum=sha256:6aa9dc4ff34175ec50027965859672e10adeab03aecf8b1cf67ca37b2764b313 \
    https://files.pythonhosted.org/packages/8e/1d/dcba3aded6bd4a14f9dea04e701681969a2fdfe59e8e5eeb3c5559dcc294/nvidia_cuda_nvrtc-13.5.79-py3-none-manylinux2010_x86_64.manylinux_2_12_x86_64.whl /tmp/wheels/nvrtc.whl
ADD --checksum=sha256:a5921ccc7a3b110952e60bfac6b4886d296f526d51c07beeef7e51113651dcf0 \
    https://files.pythonhosted.org/packages/b6/09/fe593f429d7ebd80c48f62c2f15b8d73020dff8323e7894aa6daec09653a/nvidia_nvjitlink-13.5.79-py3-none-manylinux2010_x86_64.manylinux_2_12_x86_64.whl /tmp/wheels/nvjitlink.whl
RUN mkdir /out && for wheel in /tmp/wheels/*.whl; do bsdtar -xf "$wheel" -C /out 'nvidia/*' '*.dist-info/*' || exit 1; done

FROM runtime AS libs-cuda
COPY --from=wheels-cuda /out/ /usr/local/lib/cuda/
RUN find /usr/local/lib/cuda/nvidia -type d -name lib > /etc/ld.so.conf.d/cuda.conf && ldconfig
ENV NVIDIA_VISIBLE_DEVICES=all NVIDIA_DRIVER_CAPABILITIES=compute,utility,video

# The OpenVINO release that the linked provider was built against, and Intel's
# OpenCL driver for its GPU plugin. Debian trixie packages no such driver.
FROM runtime AS wheels-openvino
ADD --checksum=sha256:a9b637846c579d7b81b17b6585e0c7b1947574e8d13cf83d7307ce50cd2c352e \
    https://files.pythonhosted.org/packages/7f/8b/d2fb2611cd8160cb4c0e5401b9d87312961d77891eade431381e396a8d83/openvino-2026.4.1-22982-cp313-cp313-manylinux_2_28_x86_64.whl /tmp/openvino.whl
RUN mkdir /out && bsdtar -xf /tmp/openvino.whl -C /out 'openvino/libs/*' 'openvino-*.dist-info/*'

FROM scratch AS intel
ADD --checksum=sha256:552916f771d8ec69a04e88f7c5a760f29c9cb2302dbf721ebde2144eae94817f \
    https://github.com/intel/intel-graphics-compiler/releases/download/v2.43.9/intel-igc-core-2_2.43.9+23453_amd64.deb /igc-core.deb
ADD --checksum=sha256:aec09bf2e1f30f6bfb79597a42b3f7d9935c5835c5cfbf863f28ceff48fc88d6 \
    https://github.com/intel/intel-graphics-compiler/releases/download/v2.43.9/intel-igc-opencl-2_2.43.9+23453_amd64.deb /igc-opencl.deb
ADD --checksum=sha256:9d54a23957cb695a9602d389e70d124b3734331a732e7e20074bb6894e221d22 \
    https://github.com/intel/compute-runtime/releases/download/26.44.40734.8/intel-opencl-icd_26.44.40734.8-0_amd64.deb /opencl.deb
ADD --checksum=sha256:053fceadb84a1d2f9a30a0d1bc9b16424b3f1a90cc49900fcd80aadcf25c8a4d \
    https://github.com/intel/compute-runtime/releases/download/26.44.40734.8/libigdgmm12_22.10.2_amd64.deb /gmm.deb

FROM runtime AS libs-openvino
COPY --from=wheels-openvino /out/ /usr/local/lib/openvino-package/
RUN --mount=type=bind,from=intel,target=/tmp/intel \
    apt-get update && apt-get install -y --no-install-recommends /tmp/intel/*.deb \
    && rm -rf /var/lib/apt/lists/* \
    && echo /usr/local/lib/openvino-package/openvino/libs > /etc/ld.so.conf.d/openvino.conf && ldconfig

FROM libs-${HEYA_ORT:-cpu}
ARG WEB_DIR
COPY --from=program / /usr/local/
COPY --from=web / /usr/share/heya/web/
COPY LICENSE LICENSES.md /usr/share/doc/heya/
# Fail the build on a missing library. The NVIDIA driver supplies libcuda.
RUN ldconfig \
    && for file in /usr/local/bin/heya /usr/local/bin/libonnxruntime_providers_*.so /usr/lib/jellyfin-ffmpeg/ffmpeg \
                   /usr/local/lib/openvino-package/openvino/libs/libopenvino_intel_gpu_plugin.so; do \
        [ -e "$file" ] || continue; \
        if ldd "$file" | grep -v 'libcuda\.so' | grep 'not found'; then echo "$file lacks libraries" >&2; exit 1; fi; \
    done \
    && groupadd --gid 10001 heya \
    && useradd --uid 10001 --gid heya --create-home --shell /usr/sbin/nologin heya \
    && install -d -o heya -g heya -m 0700 /var/lib/heya
LABEL org.opencontainers.image.title="Heya Server" \
      org.opencontainers.image.description="Heya media server" \
      org.opencontainers.image.source="https://github.com/HeyaMedia/HeyaServer"
USER 10001:10001
WORKDIR /home/heya
# glibc keeps freed memory in an area per thread, up to eight per core. With the
# threads for pictures and sound that came to several gigabytes.
ENV MALLOC_ARENA_MAX=4
ENV HEYA_LISTEN=0.0.0.0:3070 HEYA_DATA_DIR=/var/lib/heya HEYA_MIN_FREE_MIB=1024 HEYA_WEB_DIR=${WEB_DIR}
EXPOSE 3070 7359/udp
HEALTHCHECK --interval=30s --timeout=6s --start-period=20s CMD curl --fail --silent --max-time 4 http://127.0.0.1:3070/health/ready || exit 1
ENTRYPOINT ["/usr/local/bin/heya"]
CMD ["serve"]
