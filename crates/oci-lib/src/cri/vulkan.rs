// SPDX-License-Identifier: Apache-2.0

//! Built-in `"vulkan"` CRI runtime handler for Linux DRM render nodes and
//! macOS guest Venus `vtest` socket forwarding.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::cri::error::{Error, ErrorCode, Result};

/// Canonical CRI runtime handler name advertised when Vulkan acceleration is available.
pub const RUNTIME_HANDLER_VULKAN: &str = "vulkan";

/// Marker file written under `Config::state_root` (guest `/mnt/runroot`) when
/// the macOS host has enabled the `AF_VSOCK` Venus `vtest` bridge.
pub const VULKAN_VTEST_MARKER: &str = "vulkan-vtest";

/// Guest-side directory holding the bridged `vtest` Unix socket.
/// Mounting a directory (rather than a single `S_IFSOCK` inode) works cleanly
/// across both libcontainer and gVisor `runsc --host-uds=open`.
pub const GUEST_VTEST_DIR: &str = "/run/oci-cri/vulkan";

/// Guest-side Unix domain socket path bound by `oci-cri --engine-serve` when
/// [`VULKAN_VTEST_MARKER`] is present.
pub const GUEST_VTEST_SOCKET: &str = "/run/oci-cri/vulkan/vulkan.sock";

/// Container-internal directory where [`GUEST_VTEST_DIR`] is mounted.
pub const CONTAINER_VTEST_DIR: &str = "/run/ryd";

/// Container-internal destination path where the guest `vtest` Unix socket is exposed.
pub const CONTAINER_VTEST_SOCKET: &str = "/run/ryd/vulkan.sock";

/// OCI annotation signaling external sandboxes (such as `runsc`) to permit
/// connecting to the mounted `vtest` Unix domain socket (`--host-uds=open`).
pub const ANNOTATION_VULKAN_VTEST: &str = "io.ryd.vulkan.vtest";

/// Vulkan acceleration backend attached to the `"vulkan"` runtime handler.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VulkanBackend {
    /// Native Linux DRM render nodes (e.g. `/dev/dri/renderD128`).
    LinuxDri {
        /// Sorted list of `/dev/dri/renderD*` host device paths.
        render_nodes: Vec<PathBuf>,
    },
    /// Guest Unix socket bridged over `AF_VSOCK` to a host `virgl_test_server --venus`.
    GuestVtest {
        /// Absolute guest path to the bridged `vtest` Unix socket.
        socket: PathBuf,
    },
}

/// Write or remove [`VULKAN_VTEST_MARKER`] under `state_root`.
pub fn sync_vtest_marker(state_root: &Path, enabled: bool) -> std::io::Result<()> {
    let path = state_root.join(VULKAN_VTEST_MARKER);
    if enabled {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, b"1\n")
    } else {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }
}

/// Scan `dri_dir` (typically `/dev/dri`) for `renderD<N>` nodes and return a
/// [`VulkanBackend::LinuxDri`] when at least one non-directory render node exists.
pub fn detect_linux_dri(dri_dir: &Path) -> Option<VulkanBackend> {
    let render_nodes = scan_render_nodes(dri_dir);
    if render_nodes.is_empty() {
        None
    } else {
        Some(VulkanBackend::LinuxDri { render_nodes })
    }
}

/// Return sorted `renderD<digits>` paths inside `dri_dir`.
pub fn scan_render_nodes(dri_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dri_dir) else {
        return Vec::new();
    };
    let mut nodes: Vec<PathBuf> = entries
        .filter_map(std::result::Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let text = name.to_str()?;
            let digits = text.strip_prefix("renderD")?;
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path).ok()?;
            if meta.is_dir() || meta.file_type().is_symlink() {
                return None;
            }
            Some(path)
        })
        .collect();
    nodes.sort();
    nodes
}

/// Mutate an OCI container runtime `spec` to attach `backend`.
pub fn apply(backend: &VulkanBackend, spec: &mut Value) -> Result<()> {
    match backend {
        VulkanBackend::LinuxDri { render_nodes } => apply_linux_dri(render_nodes, spec),
        VulkanBackend::GuestVtest { socket } => apply_guest_vtest(socket, spec),
    }
}

fn apply_linux_dri(render_nodes: &[PathBuf], spec: &mut Value) -> Result<()> {
    let uid = spec["process"]["user"]["uid"].as_u64().unwrap_or(0);
    let gid = spec["process"]["user"]["gid"].as_u64().unwrap_or(0);
    let mounts = spec["mounts"]
        .as_array_mut()
        .ok_or_else(|| invalid("OCI spec has no mounts"))?;
    let mut to_add = Vec::new();
    for node in render_nodes {
        let Some(node_str) = node.to_str() else {
            continue;
        };
        let already_mounted = mounts
            .iter()
            .any(|m| m["destination"].as_str() == Some(node_str));
        if !already_mounted {
            mounts.push(json!({
                "destination": node_str,
                "source": node_str,
                "type": "bind",
                "options": ["bind", "rprivate"],
            }));
            to_add.push(node_str.to_string());
        }
    }
    if let Some(devices) = spec["linux"]["devices"].as_array_mut() {
        for node_str in &to_add {
            if !devices.iter().any(|d| d["path"].as_str() == Some(node_str)) {
                devices.push(json!({
                    "path": node_str,
                    "type": "c",
                    "major": 0,
                    "minor": 0,
                    "uid": uid,
                    "gid": gid,
                }));
            }
        }
    }
    if !to_add.is_empty() {
        ensure_cgroup_char_device_rule(spec);
    }
    Ok(())
}

fn ensure_cgroup_char_device_rule(spec: &mut Value) {
    if !spec["linux"]["resources"].is_object() {
        spec["linux"]["resources"] = json!({});
    }
    if !spec["linux"]["resources"]["devices"].is_array() {
        spec["linux"]["resources"]["devices"] = json!([]);
    }
    if let Some(rules) = spec["linux"]["resources"]["devices"].as_array_mut() {
        // DRM render nodes use major 226 on Linux.
        let has_drm_rule = rules.iter().any(|r| {
            r["allow"].as_bool() == Some(true)
                && r["type"].as_str() == Some("c")
                && r["major"].as_i64() == Some(226)
        });
        if !has_drm_rule {
            rules.push(json!({
                "allow": true,
                "type": "c",
                "major": 226,
                "access": "rwm",
            }));
        }
    }
}

fn apply_guest_vtest(socket: &Path, spec: &mut Value) -> Result<()> {
    let source_dir = socket
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(socket);
    let source_str = source_dir
        .to_str()
        .ok_or_else(|| invalid("guest vtest socket path must be UTF-8"))?;
    let mounts = spec["mounts"]
        .as_array_mut()
        .ok_or_else(|| invalid("OCI spec has no mounts"))?;
    let already_mounted = mounts.iter().any(|m| {
        m["destination"].as_str() == Some(CONTAINER_VTEST_DIR)
            || m["destination"].as_str() == Some(CONTAINER_VTEST_SOCKET)
    });
    if !already_mounted {
        mounts.push(json!({
            "destination": CONTAINER_VTEST_DIR,
            "source": source_str,
            "type": "bind",
            "options": ["bind", "rw", "nosuid", "noexec"],
        }));
    }
    let file_name = socket
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("vulkan.sock");
    let container_sock = format!("{CONTAINER_VTEST_DIR}/{file_name}");
    let env = spec["process"]["env"]
        .as_array_mut()
        .ok_or_else(|| invalid("OCI spec has no process env"))?;
    push_default_env(env, "VN_DEBUG", "vtest");
    push_default_env(env, "VTEST_SOCKET_NAME", &container_sock);
    if !spec["annotations"].is_object() {
        spec["annotations"] = json!({});
    }
    if let Some(annotations) = spec["annotations"].as_object_mut() {
        annotations.insert(ANNOTATION_VULKAN_VTEST.to_string(), json!("true"));
    }
    Ok(())
}

fn push_default_env(env: &mut Vec<Value>, key: &str, default_value: &str) {
    let prefix = format!("{key}=");
    let exists = env
        .iter()
        .filter_map(Value::as_str)
        .any(|entry| entry.starts_with(&prefix));
    if !exists {
        env.push(json!(format!("{key}={default_value}")));
    }
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorCode::InvalidArgument, message, "")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_only_sorted_render_nodes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("renderD129"), b"").unwrap();
        std::fs::write(dir.path().join("renderD128"), b"").unwrap();
        std::fs::write(dir.path().join("card0"), b"").unwrap();
        std::fs::write(dir.path().join("renderDbad"), b"").unwrap();
        std::fs::create_dir(dir.path().join("renderD130")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.path().join("renderD128"), dir.path().join("renderD131"))
            .unwrap();

        let backend = detect_linux_dri(dir.path()).expect("render nodes detected");
        assert_eq!(
            backend,
            VulkanBackend::LinuxDri {
                render_nodes: vec![dir.path().join("renderD128"), dir.path().join("renderD129"),],
            }
        );
    }

    #[test]
    fn linux_dri_injects_devices_mounts_and_drm_cgroup_rule_idempotently() {
        let backend = VulkanBackend::LinuxDri {
            render_nodes: vec![PathBuf::from("/dev/dri/renderD128")],
        };
        let mut spec = json!({
            "process": { "user": { "uid": 1000, "gid": 1000 }, "env": [] },
            "mounts": [],
            "linux": { "devices": [], "resources": {} },
        });
        apply(&backend, &mut spec).unwrap();
        apply(&backend, &mut spec).unwrap();
        assert_eq!(spec["mounts"].as_array().unwrap().len(), 1);
        assert_eq!(spec["mounts"][0]["destination"], "/dev/dri/renderD128");
        assert_eq!(spec["linux"]["devices"].as_array().unwrap().len(), 1);
        assert_eq!(spec["linux"]["devices"][0]["uid"], 1000);
        assert_eq!(
            spec["linux"]["resources"]["devices"][0],
            json!({"allow": true, "type": "c", "major": 226, "access": "rwm"})
        );
    }

    #[test]
    fn guest_vtest_mounts_socket_and_preserves_explicit_env_overrides() {
        let backend = VulkanBackend::GuestVtest {
            socket: PathBuf::from(GUEST_VTEST_SOCKET),
        };
        let mut spec = json!({
            "process": { "env": ["VN_DEBUG=vtest,init"] },
            "mounts": [],
        });
        apply(&backend, &mut spec).unwrap();
        assert_eq!(spec["mounts"][0]["source"], GUEST_VTEST_DIR);
        assert_eq!(spec["mounts"][0]["destination"], CONTAINER_VTEST_DIR);
        assert_eq!(spec["annotations"][ANNOTATION_VULKAN_VTEST], "true");
        assert_eq!(
            spec["process"]["env"],
            json!([
                "VN_DEBUG=vtest,init",
                format!("VTEST_SOCKET_NAME={CONTAINER_VTEST_SOCKET}")
            ])
        );
    }

    #[test]
    fn vtest_marker_syncs_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        sync_vtest_marker(dir.path(), true).unwrap();
        assert!(dir.path().join(VULKAN_VTEST_MARKER).is_file());
        sync_vtest_marker(dir.path(), false).unwrap();
        assert!(!dir.path().join(VULKAN_VTEST_MARKER).exists());
    }
}
