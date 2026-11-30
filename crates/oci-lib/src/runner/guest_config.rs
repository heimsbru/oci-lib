// SPDX-License-Identifier: Apache-2.0

//! Product identity for the oci-runner macOS guest.

use std::time::Duration;

use crate::util::vm::GuestConfig;

use crate::runner::proto::VSOCK_PORT;
use crate::runner::protocol_version::PROTOCOL_VERSION;

/// Runtime guest session identity.
pub const GUEST: GuestConfig = GuestConfig {
    product_name: "oci-runner",
    vsock_port: VSOCK_PORT,
    protocol_version: PROTOCOL_VERSION,
    queue_label: "oci-runner.vm",
    thread_name: "oci-runner-guest",
    console_thread_name: "oci-runner-console",
    cache_dir_name: "oci-runner",
    no_self_sign_env: "ROR_NO_SELF_SIGN",
    // A first boot formats the 8 GiB store image; BusyBox mke2fs writes every
    // inode table, which takes over a minute when several guests start at once.
    boot_timeout: Duration::from_secs(120),
    handshake_timeout: Duration::from_secs(5),
    kernel_cmdline: "console=hvc0 reboot=k panic=1 init=/init",
};
