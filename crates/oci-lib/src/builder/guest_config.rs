// SPDX-License-Identifier: Apache-2.0

//! Product identity for the oci-builder macOS guest.

use std::time::Duration;

use crate::util::vm::GuestConfig;

use crate::builder::proto::VSOCK_PORT;
use crate::builder::protocol_version::PROTOCOL_VERSION;

/// Runtime guest session identity.
pub const GUEST: GuestConfig = GuestConfig {
    product_name: "oci-builder",
    vsock_port: VSOCK_PORT,
    protocol_version: PROTOCOL_VERSION,
    queue_label: "oci-builder.vm",
    thread_name: "oci-builder-guest",
    console_thread_name: "oci-builder-console",
    cache_dir_name: "oci-builder",
    no_self_sign_env: "ROB_NO_SELF_SIGN",
    // A first boot formats the 8 GiB store image; BusyBox mke2fs writes every
    // inode table, which takes over a minute when several guests start at once.
    boot_timeout: Duration::from_secs(120),
    handshake_timeout: Duration::from_secs(5),
    kernel_cmdline: "console=hvc0 reboot=k panic=1 init=/init",
};
