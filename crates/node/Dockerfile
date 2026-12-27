# Build from the repository root: docker build -f crates/node/Dockerfile -t archaic/deploy-node:dev .
# Linked against glibc, not static: NVML is loaded at run time (dlopen), from the
# driver library the NVIDIA container toolkit mounts in.
FROM rust:1-slim-trixie@sha256:bdf548b9314415469f081d13981d641e7720fb716ca288af2006993cdf8fd819 AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY catalogue catalogue
COPY crates crates
RUN cargo build --release --locked -p archaic-deploy-node && strip target/release/archaic-deploy-node

FROM gcr.io/distroless/cc-debian13@sha256:d3060f1f46d2e4b2e11b5dfc1244df4402ec9f3e3cc2ecca5eae6bd1ee76890a
COPY --from=build /src/target/release/archaic-deploy-node /usr/local/bin/archaic-deploy-node
# What a node that updates itself asks of the image it is to follow with: that it knows how to follow another node (a lock, a token,
# an acceptance), and which version it is. Build with --build-arg NODE_VERSION=<the workspace version>.
ARG NODE_VERSION
LABEL archaic-deploy.node.follows="1" archaic-deploy.node.version="${NODE_VERSION}"
ENV ARCHAIC_NODE_STATE_DIR=/var/lib/archaic-deploy-node
ENTRYPOINT ["/usr/local/bin/archaic-deploy-node"]
