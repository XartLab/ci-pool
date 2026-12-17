set -eu
cd /
# Run deploy/volume.sh first: it creates the XFS volume this script fills.
[ "$(findmnt -no FSTYPE /var/ci)" = xfs ] || { echo "run deploy/volume.sh first" >&2; exit 1; }
# deploy/runner.sh has installed the runner package before this runs.
for p in git jq tar gzip curl; do command -v $p >/dev/null || dnf -y -q install $p; done
id runner >/dev/null 2>&1 || useradd -m runner
mkdir -p /var/ci/slots /var/ci/cache/target
for d in uv npm pnpm-store playwright; do mkdir -p /var/ci/cache/$d; done
chown runner:runner /var/ci/cache /var/ci/cache/uv /var/ci/cache/npm /var/ci/cache/pnpm-store /var/ci/cache/playwright
if [ -d /home/runner/bench/uv-arch-cache ] && [ -z "$(ls -A /var/ci/cache/uv)" ]; then
  rmdir /var/ci/cache/uv
  mv /home/runner/bench/uv-arch-cache /var/ci/cache/uv
  chown -R runner:runner /var/ci/cache/uv
fi
git config --file /etc/gitconfig --get-all safe.directory | grep -qx '\*' || git config --file /etc/gitconfig --add safe.directory '*'
[ -e /usr/bin/python ] || [ -e /usr/local/bin/python ] || ln -s /usr/bin/python3 /usr/local/bin/python
cat > /etc/wsl.conf <<'EOF'
[boot]
systemd=true

[user]
default=runner

[automount]
enabled=false
mountFsTab=false

[interop]
enabled=false
appendWindowsPath=false
EOF
# All jobs together may use 85% of this VM's memory: the rest keeps systemd, Docker and the
# pool itself alive when jobs run wild. Derived from the VM, so it is right on any machine.
SLICE_MB=$(awk '/^MemTotal:/ {print int($2 / 1024 * 0.85)}' /proc/meminfo)
cat > /etc/systemd/system/ci.slice <<EOF
[Unit]
Description=CI jobs

[Slice]
MemoryAccounting=yes
CPUAccounting=yes
IOAccounting=yes
TasksAccounting=yes
MemoryMax=${SLICE_MB}M
MemorySwapMax=0
EOF
if command -v dockerd >/dev/null; then
mkdir -p /etc/docker; [ -s /etc/docker/daemon.json ] || echo '{}' > /etc/docker/daemon.json
jq '. + {"features": {"containerd-snapshotter": false}, "builder": {"gc": {"enabled": true, "defaultKeepStorage": "10GB"}}}' /etc/docker/daemon.json > /etc/docker/daemon.json.new
mv /etc/docker/daemon.json.new /etc/docker/daemon.json
fi
cat > /etc/systemd/system/ci-pool-gc.service <<'EOF'
[Unit]
Description=ci-pool gc

[Service]
Type=oneshot
ExecStart=/opt/ci/bin/ci-pool gc --config /etc/ci-pool/ci-pool.toml
Nice=10
IOSchedulingClass=idle
EOF
cat > /etc/systemd/system/ci-pool-gc.timer <<'EOF'
[Unit]
Description=ci-pool gc every 10 minutes

[Timer]
OnBootSec=3min
OnUnitActiveSec=10min
AccuracySec=1min

[Install]
WantedBy=timers.target
EOF
systemctl daemon-reload
systemctl disable --now ci-gc.timer 2>&1 || true
systemctl enable ci-pool-gc.timer
if command -v dockerd >/dev/null; then
  systemctl restart docker
  sleep 3
  docker info --format 'driver={{.Driver}} root={{.DockerRootDir}} ver={{.ServerVersion}}'
else
  echo "docker is not installed: jobs that use containers will fail"
fi
echo "== state"
ls -la /opt/ci/runner /var/ci /var/ci/cache
du -sh /var/ci/cache/uv
sudo -u runner /opt/ci/runner/current/bin/Runner.Listener --version 2>&1 | head -3
