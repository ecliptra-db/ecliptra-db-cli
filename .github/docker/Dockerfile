# Release image: packages the static musl binaries built by the release workflow
# (dist/<arch>/ecliptra). Local builds: `cargo install --path crates/ecliptra-cli`.
FROM scratch
ARG TARGETARCH
COPY dist/${TARGETARCH}/ecliptra /usr/local/bin/ecliptra
USER 65532:65532
WORKDIR /work
ENTRYPOINT ["/usr/local/bin/ecliptra"]
