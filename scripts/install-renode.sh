#!/usr/bin/env bash
#
# Install Renode (portable) + the Python dependencies for `renode-test` into the
# current user's home — no root required. Linux / WSL2 only. Idempotent: re-runs
# skip work that's already done.
#
# This automates the Layer-3 (on-target simulation) toolchain. After running it,
# `renode` and `renode-test` are on PATH (via ~/.local/bin) and you can:
#
#   mask sim-build && mask sim        # GUI
#   mask sim-build && mask sim-test   # headless / CI
#
# Override the version or install location with env vars. The archive's SHA-256
# is checked before extraction; another version needs its digest too:
#   RENODE_VERSION=1.16.1 RENODE_SHA256=<digest> RENODE_DIR=$HOME/.local/share/renode \
#     ./scripts/install-renode.sh
#
set -euo pipefail

RENODE_VERSION="${RENODE_VERSION:-1.16.1}"
if [ -z "${RENODE_SHA256:-}" ]; then
    if [ "${RENODE_VERSION}" != "1.16.1" ]; then
        echo "ERROR: set RENODE_SHA256 to the digest of Renode ${RENODE_VERSION}'s portable archive." >&2
        exit 1
    fi
    RENODE_SHA256="00e113cdbd0f5354cf2f64bbe3f5a070d8958409542fca66e45ac97d982938c0"
fi
RENODE_DIR="${RENODE_DIR:-$HOME/.local/share/renode}"
BIN_DIR="${BIN_DIR:-$HOME/.local/bin}"

PORTABLE="renode-${RENODE_VERSION}.linux-portable-dotnet.tar.gz"
URL="https://github.com/renode/renode/releases/download/v${RENODE_VERSION}/${PORTABLE}"
EXTRACT_DIR="${RENODE_DIR}/renode_${RENODE_VERSION}-dotnet_portable"

if [ "$(uname -s)" != "Linux" ]; then
    echo "ERROR: this installer targets Linux/WSL2." >&2
    echo "On Windows, run it inside WSL:  wsl -d Ubuntu -- ./scripts/install-renode.sh" >&2
    exit 1
fi

echo "==> Renode ${RENODE_VERSION} -> ${RENODE_DIR}"
mkdir -p "${RENODE_DIR}" "${BIN_DIR}"

if [ -x "${EXTRACT_DIR}/renode" ]; then
    echo "    already extracted, skipping download"
else
    echo "    downloading ${PORTABLE} ..."
    curl --proto '=https' --tlsv1.2 -fsSL --retry 3 -o "${RENODE_DIR}/${PORTABLE}" "${URL}"
    if ! echo "${RENODE_SHA256}  ${RENODE_DIR}/${PORTABLE}" | sha256sum --check --strict --quiet; then
        rm -f "${RENODE_DIR}/${PORTABLE}"
        echo "ERROR: ${PORTABLE} does not match SHA-256 ${RENODE_SHA256}; not installed." >&2
        exit 1
    fi
    echo "    extracting ..."
    tar xzf "${RENODE_DIR}/${PORTABLE}" -C "${RENODE_DIR}"
    rm -f "${RENODE_DIR}/${PORTABLE}"
fi

# Thin wrappers on PATH that exec the real launchers by absolute path (so their
# own root-detection works regardless of how they're invoked).
echo "==> wrappers in ${BIN_DIR} (renode, renode-test)"
for tool in renode renode-test; do
    cat > "${BIN_DIR}/${tool}" <<EOF
#!/usr/bin/env bash
exec "${EXTRACT_DIR}/${tool}" "\$@"
EOF
    chmod +x "${BIN_DIR}/${tool}"
done

# `renode-test` is a Robot Framework harness needing Python deps. Debian/Ubuntu
# ship a stripped python3 (no pip), so bootstrap a user pip first when needed.
echo "==> Python deps for renode-test"
if python3 -c "import psutil, robot, yaml, RetryFailed, telnetlib3" >/dev/null 2>&1; then
    echo "    Python deps already installed, skipping pip"
else
    if ! python3 -m pip --version >/dev/null 2>&1; then
        echo "    bootstrapping pip (get-pip.py, user) ..."
        get_pip="$(mktemp)"
        trap 'rm -f "${get_pip}"' EXIT
        curl --proto '=https' --tlsv1.2 -fsSL --retry 3 https://bootstrap.pypa.io/get-pip.py -o "${get_pip}"
        python3 "${get_pip}" --user --break-system-packages 2>/dev/null || python3 "${get_pip}" --user
    fi

    pip_flags=(--user)
    if python3 -m pip help install 2>/dev/null | grep -q -- "--break-system-packages"; then
        pip_flags+=(--break-system-packages)
    fi

    # psutil from a prebuilt wheel (avoids needing a C toolchain); rest are pure-Python.
    python3 -m pip install "${pip_flags[@]}" --only-binary=:all: "psutil>=5.9.8"
    python3 -m pip install "${pip_flags[@]}" \
        "robotframework==6.1" "pyyaml==6.0.*" "robotframework-retryfailed==0.2.0" "telnetlib3==2.0.*"
fi

echo ""
echo "==> done. Installed: ${EXTRACT_DIR}"
if ! command -v renode >/dev/null 2>&1; then
    echo ""
    echo "NOTE: ${BIN_DIR} is not on your PATH. Add it, e.g.:"
    echo "      echo 'export PATH=\"${BIN_DIR}:\$PATH\"' >> ~/.bashrc && source ~/.bashrc"
fi
echo ""
echo "Verify:  renode --version"
echo "Run:     mask sim-build && mask sim-test"
