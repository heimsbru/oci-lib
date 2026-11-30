# oci-lib

[![License: Apache-2.0](https://img.shields.io/badge/License-Apache--2.0-blue.svg)](LICENSE)
[![oci-lib on crates.io](https://img.shields.io/crates/v/oci-lib.svg)](https://crates.io/crates/oci-lib)
[![docs.rs](https://docs.rs/oci-lib/badge.svg)](https://docs.rs/oci-lib)

A Rust monorepo for daemonless OCI image building and container execution.

`oci-lib` provides pure in-process libraries and standalone CLIs for building OCI images and running containers without requiring external daemons (`dockerd`, `containerd`, `podman`) or external runtime binaries (`buildah`, `runc`, `crun`) on `$PATH`.

---

## Crates Overview

Only [`oci-lib`](https://crates.io/crates/oci-lib) is published to crates.io. It is one feature-gated crate generated from the workspace crates below by `cargo xtask coalesce`; each workspace crate becomes a module behind a feature of the same name.

| `oci-lib` feature / module | Workspace crate | Binary | Engine | Capability | Linux Architecture | macOS Architecture |
|---|---|---|---|---|---|---|
| `builder` / `oci_lib::builder` | [`oci-builder`](crates/oci-builder) | `oci-builder` | [Buildah](https://github.com/containers/buildah) | Build & push OCI container images | In-process Go c-archive (`startup()`) | Apple Virtualization Linux guest (vsock; `vm` feature) |
| `runner` / `oci_lib::runner` | [`oci-runner`](crates/oci-runner) | `oci-runner` | [libcontainer](https://github.com/opencontainers/runc/tree/main/libcontainer) | Execute foreground containers from a rootfs | In-process Go c-archive (`startup()`) | Apple Virtualization Linux guest (vsock; `vm` feature) |
| `cri` / `oci_lib::cri` | [`oci-cri`](crates/oci-cri) | `oci-cri` | libcontainer + containers/image & storage | Vendor-agnostic CRI v1 runtime for any kubelet | In-process Go c-archive (`startup()`) | Apple Virtualization Linux guest (vsock proxy; `vm` feature) |
| `util` / `oci_lib::util` | [`oci-util`](crates/oci-util) | — | Pure Rust | Notary Project signature helpers; macOS guest packaging shared by the engines | — | — |

[`oci-util`](crates/oci-util) provides the shared utility library: Notary Project
signature helpers and (behind the `vm` / `guest-embed` features) the macOS
guest packaging shared by builder, runner, and cri — entitlement self-sign,
attestation check, virtiofs shares, and Virtualization boot/vsock. Product
crates keep separate Go engines.

The engines share a unified architectural pattern:
- **Zero Daemons**: Everything executes synchronously in-process.
- **Linux**: Statically links Go c-archives with early constructors (priority 101) to handle Linux user and mount namespaces without separate helper executables.
- **macOS** (`vm` feature): Transparently manages a tiny Apple Virtualization Linux guest over virtio-vsock (ports 5252 builder, 5253 runner, 5254 cri). The guest kernel and initramfs are zstd-compressed into the binary.
- **Self-Contained**: Can be embedded directly into orchestrators, test harnesses, or Kubernetes node runtimes (such as `rubix-kube`).

---

## Installation

### Add to `Cargo.toml`

`oci-lib` has no default features. Opt in to the modules you need:

```toml
[dependencies]
oci-lib = { version = "0.1", features = ["builder", "runner"] }
```

```toml
[dependencies]
# macOS: add "vm" to run the engine in the embedded Linux guest.
oci-lib = { version = "0.1", features = ["builder", "vm", "default-policy"] }
```

| Feature | Effect |
|---|---|
| `builder`, `runner`, `cri`, `util` | Expose `oci_lib::builder`, `oci_lib::runner`, `oci_lib::cri`, `oci_lib::util`. `builder` also enables `util`. |
| `all` | All four modules. |
| `vm` | On macOS, run the enabled engines in an Apple Virtualization Linux guest embedded in the binary. Its dependencies are macOS-only. Without it, the engine modules compile on macOS but every call returns `ErrorCode::Unsupported`. Also enables `util`. |
| `default-policy` | `builder`: use the containers-common signature policy when `Config::signature_policy` is unset. Without it an unset policy fails closed. |
| `test-support` | `cri`: the in-process fake engine used by tests. Not for production. |

The workspace crates turn `vm` on by default (`oci-builder` and `oci-runner`; `oci-builder` also `default-policy`). In `oci-lib` these are opt-in, so a dependency on `oci-lib` never downloads a guest unless `vm` is requested.

> [!NOTE]
> `oci-lib` 0.1.18 was published without its build script and engine sources. In that version only `util` is usable: `builder` and `cri` do not compile, and `runner` has no engine behind it. Use a later version for the engine modules.

#### Build requirements

`util` is pure Rust. The engine modules run a build script:

- **Linux**: Go ≥ 1.26 and a C compiler (`gcc` or `clang`); optional `pkg-config` and `libseccomp-dev` for seccomp filtering. Go downloads the engine's modules during the build, so the first build needs network access.
- **Linux, several engines**: each engine's Go shim is a c-archive with a Go runtime, and a binary can hold only one. With more than one of `builder`, `runner`, and `cri` enabled (including `all`), the build script compiles their shims as packages of a single Go program instead. Go then selects one version of each Go module the shims share, the highest any of them requires, so an engine may be built against a newer patch release of runc or the containers libraries than it is alone.
- **macOS**: a C compiler (Xcode command line tools). With `vm`, the build script embeds the guest of the GitHub release whose tag matches the crate version: it downloads the kernel, initramfs, and attestation into `~/Library/Caches/<oci-builder|oci-runner|oci-cri>/downloads` (override with `ROB_GUEST_CACHE` / `ROR_GUEST_CACHE` / `ROK_GUEST_CACHE`), verifies their checksums, and embeds them. Release guests are built for Apple Silicon (aarch64). To supply a guest yourself, set `ROB_GUEST_KERNEL` + `ROB_GUEST_INITRD` (`ROR_…` for runner, `ROK_…` for cri) to files with an `attestation.json` next to the initramfs.
- **Other targets**: link a stub; every call returns `ErrorCode::Unsupported`.

### Build / Install CLI Tools from Source

The CLIs are not on crates.io. Each [GitHub release](https://github.com/heimsbru/oci-lib/releases) carries prebuilt archives, or build from a checkout:

```bash
cargo install --path crates/oci-builder
cargo install --path crates/oci-runner
cargo install --path crates/oci-cri
```

A macOS build of a workspace crate embeds the guest from `crates/<crate>/guest/out/` when present. Otherwise it downloads the release's kernel and initramfs as described above. `oci-cri` keeps the `vm` feature opt-in; build it with `--features vm`.

`cargo xtask guest` also embeds the Linux build system's public CA bundle at `/etc/ssl/certs/ca-certificates.crt` in the guests. Install `ca-certificates` in the Linux build environment before running it. The bundle is validated and recorded in the guest attestation; host builds reject guests that omit it. Registry HTTPS uses these trust roots with certificate verification enabled.

The guests use a 1280-byte network MTU to avoid connection resets on large TLS handshakes through Apple Virtualization NAT. TLS verification and the engine's default key exchange algorithms remain enabled.

---

## Quick Start (Rust API)

### 1. Build an Image with `oci_lib::builder`

```toml
oci-lib = { version = "0.1", features = ["builder"] }
```

```rust
use oci_lib::builder::{startup, BuildRequest, Builder, Config, StorageDriver};

fn main() -> Result<(), oci_lib::builder::Error> {
    // Early re-exec dispatch (mandatory on Linux)
    startup()?;

    let builder = Builder::open(Config {
        storage_driver: Some(StorageDriver::Vfs),
        ..Config::default()
    })?;

    let mut request =
        BuildRequest::new("Dockerfile", ".").with_log(|r| eprint!("{}", r.message));
    request.tag = Some("localhost/myapp:latest".into());
    let info = builder.build(request)?;

    println!("Built image ID: {}", info.image_id);
    builder.shutdown()?;
    Ok(())
}
```

### 2. Run a Container with `oci_lib::runner`

```toml
oci-lib = { version = "0.1", features = ["runner"] }
```

```rust
use oci_lib::runner::{startup, RunRequest, Runtime};

fn main() -> Result<(), oci_lib::runner::Error> {
    // Early re-exec dispatch (mandatory on Linux)
    startup()?;

    let runtime = Runtime::open()?;
    let request = RunRequest::new("/path/to/rootfs", ["/bin/sh", "-c", "echo Hello!"])
        .cwd("/")
        .hostname("runner")
        .isolate_network(true);

    let exit_code = runtime.run(&request)?;
    println!("Container exited with code: {exit_code}");

    runtime.shutdown()?;
    Ok(())
}
```

### 3. Serve CRI with `oci_lib::cri`

```toml
oci-lib = { version = "0.1", features = ["cri"] }
```

```rust
use oci_lib::cri::{startup, server, Config};

fn main() -> Result<(), oci_lib::cri::Error> {
    // Early re-exec dispatch (mandatory on Linux)
    startup()?;

    // Serves CRI gRPC on `config.socket` until terminated.
    server::serve(Config {
        socket: "/run/oci-cri/oci-cri.sock".into(),
        root: "/var/lib/oci-cri".into(),
        ..Config::default()
    })
}
```

### 4. Evaluate a Notary Trust Policy with `oci_lib::util`

```toml
oci-lib = { version = "0.1", features = ["util"] }
```

```rust
use oci_lib::util::signature::{select_trust_policy, SignatureError, TrustPolicyDocument};

fn main() -> Result<(), SignatureError> {
    let document = TrustPolicyDocument::from_bytes(
        br#"{
            "version": "1.0",
            "trustPolicies": [{
                "name": "production",
                "registryScopes": ["registry.example.com/app"],
                "signatureVerification": { "level": "strict" },
                "trustStores": ["ca:production"],
                "trustedIdentities": ["*"]
            }]
        }"#,
    )?;

    let statement = select_trust_policy(&document, "registry.example.com/app")?;
    println!("policy={} level={:?}", statement.name, statement.effective()?.level);
    Ok(())
}
```

`oci_lib::enabled_features()` lists the modules compiled into the current build.

---

## CLI Usage

### `oci-builder` (Image Building)
```bash
# Check host readiness
oci-builder diagnose

# Build an image
oci-builder --storage-driver vfs \
  --signature-policy policy.json \
  build -f Dockerfile -t localhost/app:latest --isolation chroot

# Push an image
oci-builder --storage-driver vfs \
  --signature-policy policy.json \
  push localhost/app:latest localhost:5000/app:latest --insecure
```

### `oci-runner` (Container Running)
```bash
# Check host readiness
oci-runner diagnose

# Run a foreground container
oci-runner run --rootfs /path/to/rootfs -- /bin/echo "Running container!"

# Run with custom networking and working directory
oci-runner run --rootfs /path/to/rootfs --cwd /app --isolate-network -- /app/entrypoint.sh
```

### `oci-cri` (CRI Runtime)
```bash
# Check host readiness
oci-cri diagnose

# Serve CRI v1 for a kubelet
oci-cri serve --socket /run/oci-cri/oci-cri.sock --root /var/lib/oci-cri \
  --cni-bin-dir /opt/cni/bin --cni-conf-dir /etc/cni/net.d
```

---

## Examples

- [`examples/`](examples) holds build contexts for `oci-builder build` (scratch copy, build args, multi-stage, `.dockerignore`, and failing cases), with the commands to run them in [`examples/README.md`](examples/README.md).
- [`crates/oci-cri/examples/`](crates/oci-cri/examples) holds kubelet configuration for `oci-cri`.

---

## Repository Structure

```text
oci-lib/
├── Cargo.toml                  # Root workspace
├── .cargo/
│   └── config.toml             # macOS codesign wrapper configuration
├── examples/                   # Build contexts for `oci-builder build`
├── scripts/
│   ├── entitlements.plist      # Virtualization entitlements
│   ├── macos-rustc-and-sign.sh
│   └── macos-sign-and-run.sh
├── xtask/                      # `cargo xtask guest` builds the macOS Linux guest (run on Linux);
│                               # `cargo xtask coalesce` regenerates crates/oci-lib
└── crates/
    ├── oci-lib/                # Published bundle crate. Generated; do not edit by hand
    │   ├── Cargo.toml          # Merged dependencies and features
    │   ├── build.rs            # Runs the build script of each enabled engine
    │   ├── engines/<module>/   # Copies of each engine's build.rs, shim/, native/, api/
    │   ├── src/<module>/       # Inlined sources of each workspace crate
    │   └── tests/              # Feature-gating tests (hand-written)
    ├── oci-builder/            # Buildah image builder crate (lib & CLI)
    │   ├── Cargo.toml
    │   ├── build.rs
    │   ├── guest/out/          # Built guest kernel and initramfs (not committed)
    │   ├── native/             # Early constructor
    │   ├── shim/               # Go Buildah c-archive shim
    │   ├── src/                # Library & CLI sources
    │   └── tests/
    ├── oci-runner/             # libcontainer runtime crate (lib & CLI)
    │   ├── Cargo.toml
    │   ├── build.rs
    │   ├── guest/out/          # Built guest kernel and initramfs (not committed)
    │   ├── native/             # Early constructor
    │   ├── shim/               # Go libcontainer c-archive shim
    │   ├── src/                # Library & CLI sources
    │   └── tests/
    ├── oci-cri/                # CRI v1 runtime crate (lib & CLI)
    │   ├── Cargo.toml
    │   ├── build.rs
    │   ├── api/                # CRI v1 protobuf definitions
    │   ├── guest/out/          # Built guest kernel and initramfs (not committed)
    │   ├── native/             # Early constructor
    │   ├── shim/               # Go libcontainer + image/storage shim
    │   └── src/                # Library & CLI sources
    ├── oci-util/               # Signature helpers and shared macOS guest packaging
    └── oci-wasip3/             # Standalone WASI 0.3 command runner (not part of oci-lib)
```

---

## Development & Testing

### Building Locally
```bash
# Build the entire workspace
cargo build --workspace

# Run tests
cargo test --workspace

# macOS, without the Linux guest
cargo build --workspace --no-default-features
```

### Regenerating `oci-lib`
`crates/oci-lib` is generated from the other workspace crates. After changing a workspace crate's sources, manifest, build script, shim, or native code, regenerate it and commit the result:

```bash
cargo xtask coalesce           # rewrite crates/oci-lib
cargo xtask coalesce --check   # fail if crates/oci-lib is out of date
```

### Running on Linux
The Linux Go shims compile natively using CGO:
- Requires Go ≥ 1.26
- Requires C compiler (`gcc` or `clang`)
- Optional `libseccomp-dev` for seccomp filtering

### Codesigning on macOS
Apple Virtualization requires the `com.apple.security.virtualization` entitlement. The engines embed it: when `startup()` finds the running binary without it (for example after `cargo install`, or in a crate that depends on these), it signs the executable ad hoc and re-executes it with the same arguments. Set `ROB_NO_SELF_SIGN=1` / `ROR_NO_SELF_SIGN=1` / `ROK_NO_SELF_SIGN=1` to turn that off; `diagnose` then prints the `codesign` command. If the binary's directory is not writable, signing is skipped and `diagnose` reports it.

In this repo, `cargo build`, `cargo test`, and `cargo run` also sign binaries through the scripts in [`.cargo/config.toml`](.cargo/config.toml), which covers test harnesses that never call `startup()`.

---

## Limitations

- **Early `startup()` Execution**: On Linux, `startup()` must be called as the very first line of `main()`, before any threads, async runtimes (e.g. Tokio), or CLI argument parsers are initialized. Both Buildah and libcontainer re-execute `/proc/self/exe` into isolated namespaces.
- **Platform Scope**: Full in-process execution is supported on Linux (native namespaces and cgroups) and macOS (via lightweight Apple Virtualization guests, the `vm` feature). Other platforms (such as Windows), and macOS without `vm`, link a stub returning `ErrorCode::Unsupported`.
- **Rootless & Kernel Namespace Support**: Non-root execution on Linux requires host kernel unprivileged user namespace support (`/proc/sys/kernel/unprivileged_userns_clone = 1` or configured `/etc/subuid` and `/etc/subgid` mappings).
- **Execution Scopes**:
  - `oci-builder`: Complex builds with `RUN` instructions require an OCI runtime (`runc` or `crun`) on `$PATH`.
  - `oci-runner`: Designed for synchronous foreground execution from an already prepared rootfs; it does not manage background daemon lifecycles or image pulling.
- **macOS Guest Boundary**: On macOS, both tools run their underlying engines inside an isolated Linux VM. Filesystem interactions across host and guest boundaries must pass through shared virtiofs directories.

---

## License

Licensed under the Apache License, Version 2.0 ([LICENSE](LICENSE)).
