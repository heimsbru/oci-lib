#!/usr/bin/env bash
# Build (optional) a Linux oci-cri agent and wire ryd-kernel Image/runsc into
# crates/oci-cri/guest/out for the existing macOS embed path.
#
# Artifact sources (first match wins):
#   1. RYD_KERNEL/artifacts/{Image,runsc} when RYD_KERNEL points at a checkout
#   2. GitHub release heimsbru/ryd-kernel (RYD_KERNEL_RELEASE=vX.Y.Z or latest)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${OUT:-$ROOT/crates/oci-cri/guest/out}"
BUILD_AGENT="${BUILD_AGENT:-1}"
IMAGE="${IMAGE:-docker.io/library/rust:bookworm}"
GO_IMAGE="${GO_IMAGE:-docker.io/library/golang:1.27-bookworm}"
RYD_KERNEL="${RYD_KERNEL:-}"
RYD_KERNEL_RELEASE="${RYD_KERNEL_RELEASE:-}"
RYD_KERNEL_REPO="${RYD_KERNEL_REPO:-heimsbru/ryd-kernel}"

# Podman machine on macOS only mounts $HOME by default. Stage under ~/Library
# when the checkout lives on an external volume.
STAGE="${STAGE:-$HOME/Library/Caches/oci-lib-wire}"
mkdir -p "$STAGE"
FEED="$STAGE/ryd-kernel-artifacts"
mkdir -p "$FEED"

resolve_ryd_kernel_feed() {
  if [[ -n "${RYD_KERNEL:-}" ]]; then
    if [[ -f "$RYD_KERNEL/artifacts/Image" && -f "$RYD_KERNEL/artifacts/runsc" ]]; then
      echo "using local ryd-kernel artifacts from $RYD_KERNEL/artifacts"
      cp -f "$RYD_KERNEL/artifacts/Image" "$FEED/Image"
      cp -f "$RYD_KERNEL/artifacts/runsc" "$FEED/runsc"
      if [[ -f "$RYD_KERNEL/artifacts/SHA256SUMS" ]]; then
        cp -f "$RYD_KERNEL/artifacts/SHA256SUMS" "$FEED/SHA256SUMS"
      fi
      return 0
    fi
    echo "RYD_KERNEL=$RYD_KERNEL set but artifacts/Image or artifacts/runsc missing" >&2
    echo "Build them with: make -C \"$RYD_KERNEL\" kernel runsc" >&2
    exit 1
  fi

  local tag="${RYD_KERNEL_RELEASE:-}"
  if [[ -z "$tag" || "$tag" == "latest" ]]; then
    tag="$(curl -fsSL "https://api.github.com/repos/${RYD_KERNEL_REPO}/releases/latest" \
      | python3 -c 'import json,sys; print(json.load(sys.stdin)["tag_name"])')"
  fi
  local base="https://github.com/${RYD_KERNEL_REPO}/releases/download/${tag}"
  echo "downloading ryd-kernel ${tag} feed from ${RYD_KERNEL_REPO} ..."
  curl -fsSL -o "$FEED/Image" "${base}/Image"
  curl -fsSL -o "$FEED/runsc" "${base}/runsc"
  curl -fsSL -o "$FEED/SHA256SUMS" "${base}/SHA256SUMS"
  (
    cd "$FEED"
    # SHA256SUMS may list extra files; only verify the blobs we need.
    awk '/ (Image|runsc)$/ {print}' SHA256SUMS | sha256sum -c -
  )
  chmod +x "$FEED/runsc"
  echo "$tag" >"$FEED/RELEASE"
}

resolve_ryd_kernel_feed

if [[ ! -f "$OUT/initramfs" || ! -f "$OUT/attestation.json" ]]; then
  echo "base oci-cri guest missing under $OUT (need initramfs + attestation.json)" >&2
  echo "Produce it with: cargo xtask guest oci-cri  (on Linux)" >&2
  exit 1
fi

echo "staging oci-lib sources into $STAGE ..."
rsync -a --delete \
  --exclude target \
  --exclude .git \
  --exclude 'crates/*/guest/out/*.zst' \
  "$ROOT/" "$STAGE/oci-lib/"
mkdir -p "$STAGE/oci-lib/target/linux-guest"
# Keep the current guest/out as the repack base.
mkdir -p "$STAGE/oci-lib/crates/oci-cri/guest/out"
cp -f "$OUT/initramfs" "$OUT/attestation.json" "$OUT/vmlinuz" \
  "$STAGE/oci-lib/crates/oci-cri/guest/out/" 2>/dev/null || \
  cp -f "$OUT/initramfs" "$OUT/attestation.json" "$STAGE/oci-lib/crates/oci-cri/guest/out/"

AGENT_OUT="$STAGE/oci-lib/target/linux-guest/oci-cri"
AGENT_ARGS=()
if [[ "$BUILD_AGENT" == "1" ]]; then
  echo "building Linux oci-cri agent in podman ($IMAGE + $GO_IMAGE)..."
  GO_CACHE="$STAGE/go"
  if [[ ! -x "$GO_CACHE/bin/go" ]]; then
    mkdir -p "$GO_CACHE"
    cid="$(podman create --arch arm64 "$GO_IMAGE")"
    podman cp "$cid:/usr/local/go/." "$GO_CACHE/"
    podman rm "$cid" >/dev/null
  fi
  podman run --rm \
    --arch arm64 \
    -v "$STAGE/oci-lib:/src:z" \
    -v "$GO_CACHE:/usr/local/go:ro" \
    -w /src \
    -e CARGO_HOME=/src/target/podman-cargo \
    -e CARGO_TARGET_DIR=/src/target/podman-target \
    -e ROK_DISABLE_OPTIONAL_LIBS=1 \
    "$IMAGE" \
    bash -c '
      set -euo pipefail
      export PATH="/usr/local/go/bin:/usr/local/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
      export ROK_DISABLE_OPTIONAL_LIBS=1
      apt-get update -qq
      DEBIAN_FRONTEND=noninteractive apt-get install -y -qq \
        pkg-config protobuf-compiler gcc g++ git make
      go version
      # Skip libseccomp so the guest agent does not need libseccomp.so.2 in the
      # initramfs (ryd-kernel kernels also omit it). runsc remains the runtime.
      cargo build -p oci-cri --release
      install -D /src/target/podman-target/release/oci-cri /src/target/linux-guest/oci-cri
      # Ensure we did not pick up a dynamic seccomp dependency.
      if ldd /src/target/linux-guest/oci-cri 2>/dev/null | grep -q libseccomp; then
        echo "oci-cri still links libseccomp; aborting" >&2
        exit 1
      fi
    '
  AGENT_ARGS=(--agent "$AGENT_OUT")
elif [[ -f "$AGENT_OUT" ]]; then
  AGENT_ARGS=(--agent "$AGENT_OUT")
  echo "reusing existing agent at $AGENT_OUT"
else
  echo "BUILD_AGENT=0 and no agent at $AGENT_OUT; wiring kernel/runsc/init only" >&2
  echo "(external runtime shim will be inactive until the agent is rebuilt)" >&2
fi

python3 "$STAGE/oci-lib/scripts/wire-ryd-kernel-guest.py" \
  --source-dir "$STAGE/oci-lib/crates/oci-cri/guest/out" \
  --output-dir "$STAGE/oci-lib/crates/oci-cri/guest/out" \
  --ryd-kernel "$STAGE" \
  --kernel "$FEED/Image" \
  --runsc "$FEED/runsc" \
  "${AGENT_ARGS[@]}"

mkdir -p "$OUT"
cp -f \
  "$STAGE/oci-lib/crates/oci-cri/guest/out/vmlinuz" \
  "$STAGE/oci-lib/crates/oci-cri/guest/out/initramfs" \
  "$STAGE/oci-lib/crates/oci-cri/guest/out/attestation.json" \
  "$OUT/"
if [[ -f "$AGENT_OUT" ]]; then
  mkdir -p "$ROOT/target/linux-guest"
  cp -f "$AGENT_OUT" "$ROOT/target/linux-guest/oci-cri"
fi

echo "guest ready at $OUT:"
ls -lh "$OUT/vmlinuz" "$OUT/initramfs" "$OUT/attestation.json"
