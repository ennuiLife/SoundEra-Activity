# Build: a program that needs nothing from the system it runs on (statically linked against musl).
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release --locked -p activity-server
# The folders the program writes to (the image below has no shell to make them).
RUN mkdir -p /out/data /out/tmp

# Run: an empty image with nothing but the program, as an unprivileged user. There are no system packages in it, so none that can
# have security holes; the certificates it trusts for HTTPS are built into the program.
FROM scratch
COPY --from=build --chown=10001:10001 /out/data /data
COPY --from=build --chown=10001:10001 /out/tmp /tmp
COPY --from=build /src/target/release/soundera-activity /usr/local/bin/soundera-activity
USER 10001:10001
ENV PATH=/usr/local/bin BIND=0.0.0.0:4540 DATA_DIR=/data
VOLUME /data
EXPOSE 4540
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s CMD ["/usr/local/bin/soundera-activity", "--health"]
ENTRYPOINT ["/usr/local/bin/soundera-activity"]
