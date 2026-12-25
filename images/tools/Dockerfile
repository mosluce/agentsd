# Tool image for agent runs (agent-tool-loop).
#
# One long-lived container per run is created from this image; every tool
# call the model makes (bash, file edits) is a `docker exec` into it. The
# model itself is called from the platform process, so this image contains
# no agent CLI, no model SDK and no credentials. See README.md.
FROM debian:bookworm-20261027-slim

# General-purpose tools the model commonly uses inside the workspace.
# fonts-noto-cjk lets charts and documents rendered in the sandbox (e.g.
# matplotlib) show Chinese/Japanese/Korean text; fontconfig provides fc-list
# and builds the font cache at image build time (the root filesystem is
# read-only at run time).
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        bash \
        ca-certificates \
        coreutils \
        curl \
        file \
        findutils \
        fontconfig \
        fonts-noto-cjk \
        git \
        python3 \
        python3-docx \
        python3-openpyxl \
        python3-pip \
        unzip \
    && rm -rf /var/lib/apt/lists/*

# matplotlib and its dependencies, pinned in requirements.txt (see there why
# from PyPI). Installed at build time as root into the system site-packages;
# matplotlibrc makes Agg the backend and Noto Sans CJK the default font so
# Chinese labels render without per-script setup.
COPY requirements.txt matplotlibrc /etc/agents-tools/
RUN pip install --no-cache-dir --no-deps --break-system-packages \
        -r /etc/agents-tools/requirements.txt \
    && pip check \
    && python3 -c "import matplotlib, numpy"
ENV MATPLOTLIBRC=/etc/agents-tools/matplotlibrc

# The root filesystem is read-only at run time, so packages can only be
# installed with `pip install --user` into $HOME (a per-run tmpfs). Debian
# marks the system Python as externally managed (PEP 668), which makes pip
# refuse even `--user` installs without this override; nothing can be
# written to the system site-packages anyway.
ENV PIP_BREAK_SYSTEM_PACKAGES=1

# The platform runs containers as its own uid:gid (or, when it runs as root,
# as agents_sandbox::DEFAULT_USER 1000:1000), so the container uid usually
# has no entry in /etc/passwd. The tools here do not need one: HOME is set
# by the platform, git takes its identity from `git config`, and pip
# installs with `--user` into $HOME (tested in
# crates/sandbox/tests/workspace_permissions.rs). The `agent` user only
# serves `docker run` without `--user`.
RUN groupadd --gid 1000 agent \
    && useradd --uid 1000 --gid 1000 --create-home --home-dir /home/agent --shell /bin/bash agent \
    && mkdir -p /workspace \
    && chown agent:agent /workspace

USER agent
WORKDIR /workspace
CMD ["sleep", "infinity"]
