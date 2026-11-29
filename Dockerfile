# The plugctl CLI in a small image, published as ghcr.io/zompinc/plugctl.
#
# It wraps the static musl binaries the release workflow builds, rather than compiling here:
# the workflow puts them in bin/<arch>/plugctl, with <arch> as Docker names it (amd64, arm64).
#
#   docker run --rm --network host -v ~/.config/plugctl:/config \
#     -e KASA_USERNAME -e KASA_PASSWORD ghcr.io/zompinc/plugctl:<version> state bench
#
# See the README for SSH routes and Docker secrets.

FROM alpine:3.23

# openssh-client: for SSH routes. /config is created here so the non-root user can write the
# off-time log even when no volume is mounted.
RUN apk add --no-cache openssh-client \
  && adduser -D -u 1000 plugctl \
  && install -d -o plugctl -g plugctl /config

ARG TARGETARCH
COPY --chmod=755 bin/${TARGETARCH}/plugctl /usr/local/bin/plugctl

# One volume for the config, the off-time log and the plug locks, so an `on` after a
# separate `off` still waits out min_off, and containers sharing it share the locks. The
# keyring is not available here; logins come from the environment.
ENV PLUGCTL_CONFIG=/config/config.toml \
  PLUGCTL_OFF_LOG=/config/off-times.json \
  PLUGCTL_LOCK_DIR=/config/locks
VOLUME /config

# uid 1000 matches the usual first user on a Linux host, so a bind-mounted ~/.ssh and
# ~/.config/plugctl have the right owner. ssh needs a passwd entry for its uid, so pass a
# different --user only together with a matching entry.
USER plugctl
WORKDIR /home/plugctl

ENTRYPOINT ["plugctl"]
CMD ["--help"]
