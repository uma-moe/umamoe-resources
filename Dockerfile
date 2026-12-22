FROM rust:1-bookworm AS builder
WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY src ./src

# Only the changed parts of our own code compile again. 16 parts are Cargo's default for a release.
# An incremental build would otherwise use 256, and the program would be less optimized.
ENV CARGO_INCREMENTAL=1 CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
# The cache mounts keep the compiled dependencies while the build server stays the same. Cargo compares
# file times only, and after a revert Docker reuses files that are older than the cached program. The touch
# makes Cargo look at all of our code, otherwise the image would contain the reverted code.
# The lock keeps two builds side by side from swapping their programs.
RUN --mount=type=cache,id=umamoe-resources-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=umamoe-resources-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=umamoe-resources-target,target=/app/target,sharing=locked \
    find src -type f -exec touch {} + \
    && cargo build --release --locked \
    && install -D -t /app/bin target/release/umamoe-resources

FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl python3 python3-venv \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --create-home --uid 10001 appuser \
    && mkdir -p /data \
    && chown -R appuser:appuser /data

# The game art converter reads Unity bundles with UnityPy; its packages are pinned.
COPY scripts/requirements-game-art.txt /tmp/requirements-game-art.txt
RUN python3 -m venv /opt/game-art \
    && /opt/game-art/bin/pip install --no-cache-dir -r /tmp/requirements-game-art.txt \
    && rm /tmp/requirements-game-art.txt

WORKDIR /app
COPY --from=builder /app/bin/umamoe-resources /usr/local/bin/umamoe-resources
COPY scripts/game_art_convert.py /app/scripts/game_art_convert.py
COPY scripts/game_art_model.py /app/scripts/game_art_model.py
COPY scripts/game_art_face.py /app/scripts/game_art_face.py
COPY scripts/game_art_shader.py /app/scripts/game_art_shader.py
COPY scripts/game_art_uma.py /app/scripts/game_art_uma.py
COPY scripts/game_art_unity.py /app/scripts/game_art_unity.py
COPY scripts/timeline_art_convert.py /app/scripts/timeline_art_convert.py

USER appuser
EXPOSE 3000 3204
VOLUME ["/data"]

HEALTHCHECK --interval=30s --timeout=5s --start-period=120s --retries=5 \
    CMD curl -fsS "http://127.0.0.1:3000/healthz" >/dev/null || exit 1

ENTRYPOINT ["/usr/local/bin/umamoe-resources"]
CMD ["--bind", "0.0.0.0:3000", "--master", "/data/master.mdb", "--data-dir", "/data/generated-data"]
