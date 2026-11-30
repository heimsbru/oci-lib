// SPDX-License-Identifier: Apache-2.0

//! Constants for the macOS host/guest virtio-vsock byte proxy.
//!
//! Unlike `oci-runner`, the CRI host does not frame container runs: the CRI
//! connection itself is a byte stream, so each unix-socket connection accepted
//! on the host is proxied 1:1 onto one vsock connection to the guest, where
//! `--engine-serve` terminates gRPC. The only framing is the negotiation
//! below, used once per VM boot so a stale guest fails fast.

pub use crate::cri::protocol_version::PROTOCOL_VERSION;

/// Guest virtio-vsock port the agent listens on. The host connects to it.
pub const VSOCK_PORT: u32 = 5254;

/// Guest virtio-vsock port for relaying Mesa Venus `vtest` streams to the host.
pub const VSOCK_VULKAN_PORT: u32 = 5255;

/// Single-byte wakeup token written by the guest when a container connects to
/// the guest Vulkan Unix socket, prompting the host to dial a replacement
/// standby vsock stream and bridge to `virgl_test_server`.
pub const VULKAN_READY_BYTE: u8 = b'V';

/// Magic the guest writes on each accepted connection before proxying, so the
/// host can tell a live agent from a half-booted kernel.
pub const GUEST_BANNER: &[u8; 8] = b"ROKCRI1\n";
