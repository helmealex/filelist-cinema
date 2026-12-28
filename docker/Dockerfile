# FileList Cinema: the prebuilt Linux binary (web UI included) plus ffmpeg.
FROM debian:trixie-slim
# i965-va-driver-shaders (in non-free) lets ffmpeg encode on older Intel graphics chips; without it, the CPU does it
RUN sed -i 's/^Components:.*/Components: main non-free/' /etc/apt/sources.list.d/debian.sources \
 && apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl ffmpeg openssl libssl3t64 \
 && { apt-get install -y --no-install-recommends i965-va-driver-shaders || echo 'WARNING: no graphics driver, video conversion will use the CPU'; } \
 && rm -rf /var/lib/apt/lists/*
COPY --chmod=755 filelist-cinema /usr/local/bin/filelist-cinema
# /config holds .env (the logins saved by the setup screen) and data/.
# /downloads must be the same path here and in the qBittorrent container.
ENV FLC_ROOT=/config DATA_DIR=/config/data DOWNLOAD_DIR=/downloads HOST=0.0.0.0 PORT=3000 OPEN_BROWSER=0
EXPOSE 3000
# The app shuts down cleanly on Ctrl+C (SIGINT) only
STOPSIGNAL SIGINT
HEALTHCHECK --interval=2m --timeout=5s --start-period=15s CMD curl -fsS -o /dev/null http://127.0.0.1:3000/icon.png
CMD ["filelist-cinema"]
