FROM ubuntu:24.04

RUN apt-get update \
    && apt-get install -y --no-install-recommends bash coreutils procps util-linux \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
ENTRYPOINT ["bash", "scripts/first-run-smoke.sh"]
