set -eu
# Install one version of the GitHub runner package and make it the current one. Safe to repeat.
# The supervisor runs this again with RUNNER_V / RUNNER_SHA when GitHub asks for a newer runner.
V=${RUNNER_V:-2.339.0}
SHA=${RUNNER_SHA:-f0838d46be1acab720e7d01fdb60ff7b3b5b6c763c3de9d045aadfcbbb4a1599}
PKG=/opt/ci/runner-pkg/actions-runner-linux-x64-$V.tar.gz
for p in tar gzip curl; do command -v $p >/dev/null || dnf -y -q install $p; done
R=/opt/ci/runner/$V
if [ ! -x "$R/bin/Runner.Listener" ]; then
  if [ ! -f "$PKG" ]; then
    mkdir -p /opt/ci/runner-pkg
    curl -fsSL -o "$PKG.part" "https://github.com/actions/runner/releases/download/v$V/actions-runner-linux-x64-$V.tar.gz"
    echo "$SHA  $PKG.part" | sha256sum -c - >/dev/null || { echo "runner package checksum mismatch" >&2; rm -f "$PKG.part"; exit 1; }
    mv "$PKG.part" "$PKG"
  fi
  rm -rf "$R.part" && mkdir -p "$R.part"
  tar xzf "$PKG" -C "$R.part"
  mv "$R.part" "$R"
fi
ln -sfn "$V" /opt/ci/runner/current
chown -R root:root "$(readlink -f /opt/ci/runner)"
# Keep the current version and the one before it; older ones and their archives go.
ls -1 /opt/ci/runner | grep -E '^[0-9]+\.[0-9]+\.[0-9]+$' | sort -V | head -n -2 | while read -r old; do
  rm -rf "/opt/ci/runner/$old" "/opt/ci/runner-pkg/actions-runner-linux-x64-$old.tar.gz"
done
echo "runner $V is current"
