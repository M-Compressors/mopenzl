FROM gcr.io/oss-fuzz-base/base-builder-rust:v1
# An Ubuntu mirror mid-sync serves index files whose size does not match the
# Release file, and apt-get update fails; Acquire::Retries re-fetches within
# seconds from the same mirror, so retry the whole update with pauses long
# enough for the sync to finish (cron run 49824549311).
RUN for attempt in 1 2 3 4 5; do \
        apt-get update -o Acquire::Retries=3 && break; \
        if [ "$attempt" = 5 ]; then exit 1; fi; \
        sleep $((attempt * 30)); \
    done \
    && apt-get install -y --no-install-recommends -o Acquire::Retries=3 zip \
    && rm -rf /var/lib/apt/lists/*
COPY . $SRC/mopenzl
WORKDIR $SRC/mopenzl
COPY .clusterfuzzlite/build.sh $SRC/
