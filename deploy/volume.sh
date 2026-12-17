# One XFS volume for everything jobs write and everything they share: slots, caches and the runner
# package. XFS can clone files (reflink), so a job gets a private copy of a cache entry or a build
# tree without using more disk; ext4 cannot. Slots hard-link the runner package, which needs the
# package on the same filesystem. The volume is an image file inside this distro: nothing is
# created on the Windows side. Safe to run again.
set -eu
IMG=/var/lib/ci-pool/ci.xfs
SIZE=${CI_VOLUME_SIZE:-60G}
command -v mkfs.xfs >/dev/null || dnf -y -q install xfsprogs
if [ "$(findmnt -no FSTYPE /var/ci 2>/dev/null)" != xfs ]; then
  if systemctl list-units --no-legend 'cp-*.service' | grep -q .; then
    echo "jobs are running: stop the supervisor first" >&2
    exit 1
  fi
  mkdir -p /var/lib/ci-pool
  if [ ! -e "$IMG" ]; then
    truncate -s "$SIZE" "$IMG"
    mkfs.xfs -q -m reflink=1 -L ci "$IMG"
  fi
  cat > /etc/systemd/system/var-ci.mount <<UNIT
[Unit]
Description=CI volume (XFS, reflink)

[Mount]
What=$IMG
Where=/var/ci
Type=xfs
Options=loop,discard,noatime

[Install]
WantedBy=local-fs.target
UNIT
  systemctl daemon-reload
  OLD=
  if [ -d /var/ci ] && [ -n "$(ls -A /var/ci)" ]; then
    OLD=/var/ci.ext4
    rm -rf "$OLD"
    mv /var/ci "$OLD"
  fi
  mkdir -p /var/ci
  systemctl enable -q --now var-ci.mount
  [ "$(findmnt -no FSTYPE /var/ci)" = xfs ] || { echo "/var/ci did not mount as xfs" >&2; exit 1; }
  # Slots are rebuilt on demand; only the caches are worth carrying over.
  if [ -n "$OLD" ]; then
    [ -d "$OLD/cache" ] && cp -a "$OLD/cache" /var/ci/cache
    rm -rf "$OLD"
  fi
fi
mkdir -p /var/ci/slots /var/ci/cache /var/ci/runner
# The runner package moves onto the volume; /opt/ci/runner stays as the configured path.
if [ ! -L /opt/ci/runner ]; then
  if [ -d /opt/ci/runner ]; then
    cp -a /opt/ci/runner/. /var/ci/runner/
    rm -rf /opt/ci/runner
  fi
  ln -s /var/ci/runner /opt/ci/runner
fi
chown root:root /var/ci /var/ci/runner /var/ci/slots
# Prove the two properties the pool relies on, instead of assuming them.
T=/var/ci/.probe.$$
mkdir "$T"
echo x > "$T/a"
cp --reflink=always "$T/a" "$T/b"
ln "$T/a" "$T/c"
rm -rf "$T"
echo "volume ok: $(findmnt -no SOURCE,FSTYPE,OPTIONS /var/ci)"
df -h /var/ci | tail -1
