#!/usr/bin/env bash
# Run the service-control smoke test against a stand-in server.
#
# Starts a plain Ubuntu container, installs the supervisor, mcctl and the
# systemctl and sudo stand-ins where the real image puts them, swaps in
# test/fake-java for the JVM, and runs test/smoke.sh. No Java, no PaperMC and
# no image build, so it takes seconds and very little memory.
#
#   docker/mc/test/run-local.sh
#
# The same smoke test runs against the real image in the bundled-server workflow.
set -euo pipefail

readonly IMAGE="${TEST_IMAGE:-ubuntu:24.04}"
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
mc_dir="$(dirname "$here")"

# The part that runs inside the container. /src is docker/mc, read-only.
# shellcheck disable=SC2016  # expanded inside the container, not here
inner='
set -euo pipefail

install -D -m 0644 /src/common.sh /usr/local/lib/minecraft/common.sh
install -m 0755 /src/mc-supervisor /src/mcctl /src/systemctl /src/sudo /usr/local/bin/
install -m 0755 /src/test/fake-java /usr/local/bin/java

groupadd --system minecraft
useradd --system --gid minecraft --home-dir /opt/minecraft --shell /usr/sbin/nologin minecraft
mkdir -p /opt/minecraft/server
chown -R minecraft:minecraft /opt/minecraft/server

export MC_RESTART_DELAY_SECS=2
/usr/local/bin/mc-supervisor &
supervisor=$!

status=0
BOOT_TIMEOUT=30 RESTART_DELAY_SECS=2 IMAGE_CHECKS=0 bash /src/test/smoke.sh || status=$?

# The supervisor must shut the server down and exit cleanly when told to stop,
# which is what `docker stop` asks of it.
kill -TERM "$supervisor"
exit_code=0
wait "$supervisor" || exit_code=$?
if [ "$exit_code" -ne 0 ]; then
  echo "FAIL - supervisor exited with $exit_code on SIGTERM" >&2
  status=1
elif [ -e /run/minecraft/server.pid ]; then
  echo "FAIL - supervisor left a server running on SIGTERM" >&2
  status=1
elif ! grep -q "Stopping server (signal)" /opt/minecraft/server/logs/latest.log; then
  echo "FAIL - the server was not signalled to stop on SIGTERM" >&2
  status=1
else
  echo "ok   - supervisor stops the server and exits cleanly on SIGTERM"
fi
exit "$status"
'

exec docker run --rm -v "$mc_dir:/src:ro" "$IMAGE" bash -c "$inner"
