FROM python:3.13-slim-trixie
RUN apt-get update && apt-get install -y --no-install-recommends chromium fonts-liberation \
    && rm -rf /var/lib/apt/lists/* \
    && pip install --no-cache-dir --only-binary=:all: playwright==1.66.0 \
    && groupadd -g 10001 render && useradd -M -d /tmp -u 10001 -g render render \
    && install -d -o render -g render -m 0700 /run/sift-render
ENV HOME=/tmp XDG_CACHE_HOME=/tmp/cache XDG_CONFIG_HOME=/tmp/config
COPY worker.py /opt/render/worker.py
USER 10001:10001
WORKDIR /tmp
HEALTHCHECK --interval=10s --timeout=2s --start-period=10s --retries=3 \
    CMD test -S /run/sift-render/worker.sock
ENTRYPOINT ["python", "-I", "-B", "-u", "/opt/render/worker.py"]
