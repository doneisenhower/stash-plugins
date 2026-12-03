FROM python:3.13-alpine

LABEL org.opencontainers.image.title="stash-exporter" \
      org.opencontainers.image.description="Prometheus exporter for Stash: library stats, tag counts, jobs, task durations and API latency"

RUN adduser -D -H -u 10001 exporter
COPY stash_exporter.py /app/stash_exporter.py

USER exporter
ENV PYTHONUNBUFFERED=1 \
    PYTHONDONTWRITEBYTECODE=1 \
    LISTEN_ADDRESS=:9877
EXPOSE 9877

# Checks the exporter's own HTTP server, on whatever port LISTEN_ADDRESS sets.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s \
    CMD ["python3", "/app/stash_exporter.py", "--healthcheck"]

ENTRYPOINT ["python3", "/app/stash_exporter.py"]
