# virtx-server-tcp from a release's archive, which ADD unpacks. Build it in the directory the
# archive was downloaded to: docker build --build-arg ARCHIVE=<archive> -t virtx-server-tcp .
FROM ubuntu:24.04
# The system's CA certificates, which the server checks registries' and the provider's TLS against.
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates \
 && rm -rf /var/lib/apt/lists/*
ARG ARCHIVE
ADD ${ARCHIVE} /opt/virtx/
# The home is the user's, as a new volume mounted on it is.
RUN mkdir -p /var/lib/virtx && chown 1000:1000 /var/lib/virtx
USER 1000:1000
WORKDIR /opt/virtx
EXPOSE 8470
ENTRYPOINT ["/opt/virtx/virtx-server-tcp", "serve", "--config", "/etc/virtx/server.json"]
