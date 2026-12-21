# syntax=docker/dockerfile:1.7
#
# Dyson — the managed-agent runtime image.
#
# Swarm runs it as the `runtime` container of a sandbox pod. The
# entrypoint runs `dyson swarm`, which reads SWARM_* env vars and brings
# up the HTTP controller on 0.0.0.0:80; the pod's probes hit /healthz
# there and Swarm's per-instance proxy forwards browser traffic to it.
#
# Build (uses the prebuilt host binary copied into the context as
# `dyson-bin`):
#   docker build -t dyson:swarm .

# ubuntu:24.04 (glibc 2.39) matches the build host. debian:bookworm-slim
# only ships glibc 2.36 and dies with `version GLIBC_2.39 not found` —
# would only be safe if dyson were built against the same older runtime
# (e.g. inside a bookworm builder container) or statically against musl.
FROM ubuntu:24.04

ARG DEBIAN_FRONTEND=noninteractive
ARG NUCLEI_VERSION=3.11.0
ARG NUCLEI_SHA256=dc238d6040813e14fc30514dac5a2eb1b430c694f3ca99eee2a5097e55076283
ARG HTTPX_VERSION=1.10.0
ARG HTTPX_SHA256=63eac4dcd6e5c9867c94765fdaaf66e7b4eeae3474a1f06e600e266a1c81a53e
ARG KATANA_VERSION=1.6.1
ARG KATANA_SHA256=503754f1bd370c3ef287df6998e317baed2dd75bdd13ea64034f09b80ca393f3
ARG FFUF_VERSION=2.2.1
ARG FFUF_SHA256=86307885810d3c36ba4a3e9ba5178c2d9027bba0dd7f4ea39e39e7c972b62396
ARG NUCLEI_TEMPLATES_VERSION=10.4.6
ARG NUCLEI_TEMPLATES_SHA256=ab24c96eccf4a9dc531c9054d54a820854c971269a8185deba57927015e208f9
ARG TESTSSL_VERSION=3.2.4
ARG TESTSSL_SHA256=98528f8a0ac07f1e226efaa8ead438247df8efcb8fee4e056a937ab82a305490
ARG PLAYWRIGHT_VERSION=1.61.0
# Pin the managed runtime so subscription and MCP behavior cannot change under
# an image that is already deployed. Upgrade only after the signed-in live MCP
# regression has passed against the candidate version.
ARG CODEX_CLI_VERSION=0.146.0
ARG CLAUDE_CODE_VERSION=2.1.177
ARG NODESOURCE_KEY_URL=https://deb.nodesource.com/gpgkey/nodesource-repo.gpg.key
ARG NODESOURCE_KEY_SHA256=b42e0321dabdc24e892115da705cf061167eac12a317f23d329862d0aa0a271d

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        gnupg \
        tini \
        git \
        curl \
        wget \
        openssh-client \
        build-essential \
        buildah \
        skopeo \
        uidmap \
        pkg-config \
        make \
        patch \
        python3 \
        python3-pip \
        python3-venv \
        rustc \
        cargo \
        jq \
        less \
        tree \
        unzip \
        zip \
        xz-utils \
        gzip \
        tar \
        file \
        procps \
        mount \
        htop \
        lsof \
        iputils-ping \
        iputils-tracepath \
        traceroute \
        mtr-tiny \
        dnsutils \
        iproute2 \
        net-tools \
        ncat \
        telnet \
        whois \
        openssl \
        tcpdump \
        iperf3 \
        sysstat \
        strace \
        nmap \
        nikto \
        sqlmap \
        gobuster \
        dirb \
        wfuzz \
        whatweb \
        wapiti \
        dnsrecon \
        smbclient \
        ldap-utils \
        snmp \
        redis-tools \
        postgresql-client \
        mariadb-client \
    && mkdir -p /etc/containers \
    && printf '[storage]\ndriver = "vfs"\nrunroot = "/run/containers/storage"\ngraphroot = "/var/lib/containers/storage"\n' > /etc/containers/storage.conf \
    && printf 'unqualified-search-registries = ["docker.io"]\n' > /etc/containers/registries.conf \
    && printf '{\n  "default": [\n    {\n      "type": "insecureAcceptAnything"\n    }\n  ]\n}\n' > /etc/containers/policy.json \
    && buildah --version && skopeo --version \
    && (grep -q '^root:' /etc/subuid 2>/dev/null || echo 'root:100000:65536' >> /etc/subuid) \
    && (grep -q '^root:' /etc/subgid 2>/dev/null || echo 'root:100000:65536' >> /etc/subgid) \
    && curl -fsSL -o /usr/share/keyrings/nodesource.asc "${NODESOURCE_KEY_URL}" \
    && echo "${NODESOURCE_KEY_SHA256}  /usr/share/keyrings/nodesource.asc" | sha256sum -c - \
    && chmod 0644 /usr/share/keyrings/nodesource.asc \
    && printf 'Types: deb\nURIs: https://deb.nodesource.com/node_22.x\nSuites: nodistro\nComponents: main\nArchitectures: %s\nSigned-By: /usr/share/keyrings/nodesource.asc\n' \
        "$(dpkg --print-architecture)" > /etc/apt/sources.list.d/nodesource.sources \
    && printf 'Package: nodejs\nPin: origin deb.nodesource.com\nPin-Priority: 600\n' > /etc/apt/preferences.d/nodejs \
    && apt-get update \
    && apt-get install -y --no-install-recommends nodejs \
    && npm cache clean --force \
    && rm -rf \
        /var/lib/apt/lists/* \
        /usr/share/doc \
        /usr/share/man \
        /usr/share/locale \
    && find /usr -type d -name __pycache__ -prune -exec rm -rf {} +

# Subscription-backed inference uses native Codex and Claude subprocesses.
# The image contains no account material: provider OAuth stays in Swarm and
# these CLIs receive only the source-bound proxy bearer. Claude publishes both
# glibc and musl native binaries as optional packages; Ubuntu only needs glibc,
# and dropping the extra ~245 MB keeps the image small.
RUN npm install -g \
        "@openai/codex@${CODEX_CLI_VERSION}" \
        "@anthropic-ai/claude-code@${CLAUDE_CODE_VERSION}" \
    && rm -rf "$(npm root -g)/@anthropic-ai/claude-code/node_modules/@anthropic-ai/claude-code-linux-x64-musl" \
    && npm cache clean --force

# Cloudflare Wrangler v4: pinned via deploy/agent-versions.env and verified
# with npm-install-verified.sh. Real binary lives at /usr/local/lib/dyson/wrangler-real
# behind the /usr/local/bin/wrangler wrapper copied below.
ARG WRANGLER_VERSION
ARG WRANGLER_INTEGRITY
RUN --mount=type=bind,source=npm-install-verified.sh,target=/run/npm-install-verified \
    test -n "${WRANGLER_VERSION}" \
        || { echo "Wrangler version is a required build arg (deploy/agent-versions.env)" >&2; exit 1; } \
    && sh /run/npm-install-verified \
        "wrangler@${WRANGLER_VERSION}" "${WRANGLER_INTEGRITY}" \
    && npm cache clean --force \
    && install -d /usr/local/lib/dyson \
    && ln -s "$(readlink -f "$(command -v wrangler)")" /usr/local/lib/dyson/wrangler-real \
    && rm -f /usr/local/bin/wrangler /usr/bin/wrangler

# Pinned, checksum-verified web discovery stack. These release binaries keep
# the runtime image free of a Go toolchain and make image rebuilds independent
# of upstream `latest` tags. The fleet is currently amd64-only: dyson-bin
# is copied from the amd64 deployment host, so matching scanner assets is
# intentional rather than an incomplete multi-arch claim.
RUN set -eux; \
    work=/tmp/dyson-pentest-tools; \
    mkdir -p "${work}"; \
    curl -fsSL --retry 3 \
        "https://github.com/projectdiscovery/nuclei/releases/download/v${NUCLEI_VERSION}/nuclei_${NUCLEI_VERSION}_linux_amd64.zip" \
        -o "${work}/nuclei.zip"; \
    echo "${NUCLEI_SHA256}  ${work}/nuclei.zip" | sha256sum -c -; \
    unzip -q "${work}/nuclei.zip" -d "${work}/nuclei"; \
    install -m 0755 "${work}/nuclei/nuclei" /usr/local/bin/nuclei; \
    curl -fsSL --retry 3 \
        "https://github.com/projectdiscovery/httpx/releases/download/v${HTTPX_VERSION}/httpx_${HTTPX_VERSION}_linux_amd64.zip" \
        -o "${work}/httpx.zip"; \
    echo "${HTTPX_SHA256}  ${work}/httpx.zip" | sha256sum -c -; \
    unzip -q "${work}/httpx.zip" -d "${work}/httpx"; \
    install -m 0755 "${work}/httpx/httpx" /usr/local/bin/httpx; \
    curl -fsSL --retry 3 \
        "https://github.com/projectdiscovery/katana/releases/download/v${KATANA_VERSION}/katana_${KATANA_VERSION}_linux_amd64.zip" \
        -o "${work}/katana.zip"; \
    echo "${KATANA_SHA256}  ${work}/katana.zip" | sha256sum -c -; \
    unzip -q "${work}/katana.zip" -d "${work}/katana"; \
    install -m 0755 "${work}/katana/katana" /usr/local/bin/katana; \
    curl -fsSL --retry 3 \
        "https://github.com/ffuf/ffuf/releases/download/v${FFUF_VERSION}/ffuf_${FFUF_VERSION}_linux_amd64.tar.gz" \
        -o "${work}/ffuf.tar.gz"; \
    echo "${FFUF_SHA256}  ${work}/ffuf.tar.gz" | sha256sum -c -; \
    tar -xzf "${work}/ffuf.tar.gz" -C "${work}"; \
    install -m 0755 "${work}/ffuf" /usr/local/bin/ffuf; \
    find "${work}" -delete

# Keep the vulnerability knowledge shipped with the image immutable and
# reviewable. Nuclei discovers ~/nuclei-templates by default; the symlink makes
# the pinned tree the default while `-t /opt/nuclei-templates` stays explicit.
# dirb's compact packaged wordlists live under /usr/share/dirb/wordlists.
RUN set -eux; \
    work=/tmp/dyson-pentest-data; \
    mkdir -p "${work}" /opt/nuclei-templates /opt/testssl; \
    curl -fsSL --retry 3 \
        "https://github.com/projectdiscovery/nuclei-templates/archive/refs/tags/v${NUCLEI_TEMPLATES_VERSION}.tar.gz" \
        -o "${work}/nuclei-templates.tar.gz"; \
    echo "${NUCLEI_TEMPLATES_SHA256}  ${work}/nuclei-templates.tar.gz" | sha256sum -c -; \
    tar -xzf "${work}/nuclei-templates.tar.gz" \
        --strip-components=1 -C /opt/nuclei-templates; \
    curl -fsSL --retry 3 \
        "https://github.com/testssl/testssl.sh/archive/refs/tags/v${TESTSSL_VERSION}.tar.gz" \
        -o "${work}/testssl.tar.gz"; \
    echo "${TESTSSL_SHA256}  ${work}/testssl.tar.gz" | sha256sum -c -; \
    tar -xzf "${work}/testssl.tar.gz" --strip-components=1 -C /opt/testssl; \
    ln -s /opt/nuclei-templates /root/nuclei-templates; \
    ln -s /opt/testssl/testssl.sh /usr/local/bin/testssl; \
    find "${work}" -delete

# Headless browser automation is isolated in a venv so Ubuntu's system Python
# remains untouched. PENTEST_PYTHON is the stable entry point for scripts
# importing playwright; installing only Chromium's headless shell avoids
# carrying a second, unused headed browser in the image.
ENV PLAYWRIGHT_BROWSERS_PATH=/opt/ms-playwright
ENV PENTEST_PYTHON=/opt/pentest-venv/bin/python
RUN python3 -m venv /opt/pentest-venv \
    && /opt/pentest-venv/bin/pip install --no-cache-dir \
        "playwright==${PLAYWRIGHT_VERSION}" \
    && /opt/pentest-venv/bin/playwright install --with-deps chromium-headless-shell \
    && ln -s /opt/pentest-venv/bin/playwright /usr/local/bin/playwright \
    && rm -rf /var/lib/apt/lists/*

# Fail the image build if any promised capability disappears because an
# archive layout or package name changed. Version output is intentionally
# suppressed; existence and executable linkage are the contract here.
RUN set -eux; \
    for tool in \
        codex mount curl ncat nmap nikto sqlmap gobuster dirb wfuzz whatweb wapiti \
        dnsrecon smbclient ldapsearch snmpwalk redis-cli psql mariadb \
        nuclei httpx katana ffuf testssl playwright buildah skopeo; \
    do \
        command -v "${tool}" >/dev/null; \
    done; \
    test -x /usr/local/lib/dyson/wrangler-real; \
    test -d /opt/nuclei-templates/http; \
    test -d /usr/share/dirb/wordlists; \
    "${PENTEST_PYTHON}" -c \
        'from playwright.sync_api import sync_playwright; p = sync_playwright().start(); b = p.chromium.launch(headless=True); b.close(); p.stop()'

# `--chmod=0755` folds the COPY + chmod into one layer.  Without it
# the chmod RUN copies the 48 MB binary again into a fresh layer, so
# the image carries two 48 MB copies of the same bytes — Docker
# dedupes within a local image but not across registry pulls, so
# every `docker push` ate the duplicate over the wire.
# Fleet egress CA (IronProxy). The build context always carries this
# file; it is EMPTY on a host that has not generated a CA, and the RUN
# below then does nothing. That is why this is a plain COPY rather than
# a conditional — Docker has no conditional COPY, and an empty file is a
# cheaper way to express "optional" than two Dockerfiles.
#
# Baking the anchor here rather than composing a bundle at boot is what
# makes enabling credential injection safe: this image ships no sidecar,
# so there is no boot-time hook that could have done it, and the swarm's
# CA-bundle env vars point at the system store this updates.
COPY dyson-egress-ca.crt /usr/local/share/ca-certificates/dyson-egress.crt
RUN if [ -s /usr/local/share/ca-certificates/dyson-egress.crt ]; then \
        update-ca-certificates; \
    else \
        rm -f /usr/local/share/ca-certificates/dyson-egress.crt; \
    fi

COPY --chmod=0755 dyson-bin /usr/local/bin/dyson
COPY --chmod=0755 swarm-entrypoint.sh /usr/local/bin/dyson-swarm-entrypoint
# Cloudflare tooling + S3 helper + cloudflare skill (staged by build-dyson-image.sh).
COPY --chmod=0755 dyson_cloudflare.py /usr/local/bin/dyson-cf
COPY --chmod=0755 dyson-cf-container.sh /usr/local/bin/dyson-cf-container
COPY --chmod=0755 wrangler-wrapper.sh /usr/local/bin/wrangler
COPY --chmod=0755 dyson-s3.py /usr/local/bin/dyson-s3
COPY --chmod=0644 cloudflare.md /usr/local/share/dyson/cloudflare.md
# First process of the container, built from dyson-swarm (crates/warm-hold)
# and staged in the build context by the image build script. It execs the
# entrypoint at once unless the sandbox is a held warm one
# (SWARM_WARM_HOLD=1), in which case it waits for Swarm's bind first. A
# context without the binary fails here, on purpose.
COPY --chmod=0755 dyson-warm-hold /usr/local/bin/dyson-warm-hold

# Workspace lives at /var/lib/dyson; the swarm subcommand creates it on
# first boot. Pre-create with the right perms so the agent can write
# IDENTITY.md without elevating. Also ensure /usr/local/share/dyson is 0755
# (COPY --chmod=0644 creates missing parent dirs with that mode).
RUN mkdir -p /var/lib/dyson /usr/local/share/dyson \
    && chmod 0755 /var/lib/dyson /usr/local/share/dyson

# jemalloc decay tuning recommended by the dyson README for memory-budgeted
# deployments — sandboxes are small so we want freed pages returned fast.
ENV MALLOC_CONF=dirty_decay_ms:1000,muzzy_decay_ms:1000

# Operator bootstrap trust contains only an Argon2 hash, never the bearer.
COPY dyson-bootstrap-auth.hash /etc/dyson/bootstrap-auth.hash

EXPOSE 80

# tini reaps zombies and forwards signals to dyson.
#
# The `dyson swarm` subcommand hardcodes dangerous-no-sandbox internally
# (the pod's Kata VM already provides the sandbox boundary; nesting
# another sandbox inside it is paranoia + a debug nightmare), so no
# sandbox flag is passed here.
ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/dyson-warm-hold", "--", "/usr/local/bin/dyson-swarm-entrypoint"]
CMD ["swarm"]
