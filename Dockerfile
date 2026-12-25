# Platform image: the `agentsd` daemon only. Agent runs use the separate
# tool image (images/tools). See docs/deployment.md.
FROM rust:1.94-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p agentsd

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates tini git \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/agentsd /usr/local/bin/agentsd
ENV AGENTS_CONFIG=/etc/agents/agents.toml
ENTRYPOINT ["/usr/bin/tini", "--", "agentsd"]
CMD ["run"]
