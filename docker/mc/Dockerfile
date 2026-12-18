# syntax=docker/dockerfile:1
# The Minecraft server the backend controls over SSH. It reproduces the
# /opt/minecraft layout the backend expects (server dir, console.fifo, scripts).
FROM eclipse-temurin:21-jre-jammy

# Tools the backend and its scripts invoke over SSH on this host: rsync and
# python3 for the world and player-data scripts, zstd and xz so tar can restore
# archived backups, procps and iproute2 for the status readout (ps, vmstat, ss),
# and util-linux for the supervisor (setpriv, setsid, flock).
RUN apt-get update && apt-get install -y --no-install-recommends \
      openssh-server rsync curl python3 python3-venv ca-certificates \
      gcc make libc6-dev zstd xz-utils procps iproute2 util-linux \
    && rm -rf /var/lib/apt/lists/*

# The server runs as this user, the same account a systemd host uses. The
# backend's remote commands hand files back to it with chown.
RUN groupadd --system minecraft \
    && useradd --system --gid minecraft --home-dir /opt/minecraft \
         --shell /usr/sbin/nologin minecraft

# The Python environment the player-data scripts run in. The backend calls it
# as /opt/minecraft/venv/bin/python3; the entrypoint links that path here.
RUN python3 -m venv /usr/local/share/minecraft/venv \
    && /usr/local/share/minecraft/venv/bin/pip install --no-cache-dir nbtlib==2.0.4

# Harden sshd: key-only root login, no password or interactive auth. The backend
# authenticates with the control key the entrypoint installs at runtime, so
# passwords are never needed and are refused outright.
RUN mkdir -p /etc/ssh/sshd_config.d \
    && printf '%s\n' \
        'PermitRootLogin prohibit-password' \
        'PasswordAuthentication no' \
        'KbdInteractiveAuthentication no' \
        'PubkeyAuthentication yes' \
        'PermitEmptyPasswords no' \
      > /etc/ssh/sshd_config.d/10-redstonecipher.conf

# mcrcon: the backup and world-switch scripts use it to flush the world safely.
RUN curl -fsSL https://github.com/Tiiffi/mcrcon/archive/refs/tags/v0.7.2.tar.gz -o /tmp/mcrcon.tgz \
    && tar -xzf /tmp/mcrcon.tgz -C /tmp \
    && make -C /tmp/mcrcon-0.7.2 \
    && cp /tmp/mcrcon-0.7.2/mcrcon /usr/local/bin/ \
    && rm -rf /tmp/mcrcon*

# The exact layout the backend addresses over SSH. The scripts are kept outside
# /opt/minecraft, which the data volume covers, and the entrypoint copies them
# in on every start.
RUN mkdir -p /opt/minecraft/server /opt/minecraft/scripts /opt/minecraft/worlds /opt/minecraft/backups
COPY scripts/ /usr/local/share/minecraft/scripts/

# Service control. The backend starts, stops and restarts a "minecraft" service
# with systemctl, as on a systemd host. mc-supervisor is that service here,
# mcctl controls it, and the systemctl and sudo stand-ins map the backend's
# commands onto it.
COPY docker/mc/common.sh /usr/local/lib/minecraft/common.sh
COPY docker/mc/mc-supervisor docker/mc/mcctl docker/mc/systemctl docker/mc/sudo /usr/local/bin/
COPY docker/mc/entrypoint.sh /usr/local/bin/entrypoint.sh
RUN chmod +x /usr/local/bin/entrypoint.sh /usr/local/bin/mc-supervisor \
      /usr/local/bin/mcctl /usr/local/bin/systemctl /usr/local/bin/sudo \
    && find /usr/local/share/minecraft/scripts -name '*.sh' -exec chmod +x {} +

# 22 is internal (backend control); 25565 is the game port.
EXPOSE 22 25565
ENTRYPOINT ["/usr/local/bin/entrypoint.sh"]
