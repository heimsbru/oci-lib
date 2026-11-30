// SPDX-License-Identifier: Apache-2.0
// Copied into the `oci-lib` bundle as `engines/shared_shim.rs` by `cargo xtask coalesce`.

//! One Go c-archive for every enabled engine on Linux.
//!
//! Each engine's build script links its Go shim as a c-archive. Every
//! c-archive carries a Go runtime and runc's C helpers, so a binary with two
//! of them fails to link with duplicate symbols. When more than one engine is
//! enabled, the bundle points their scripts at a directory through
//! `OCI_LIB_SHARED_SHIM`. They record their Go build tags there instead of
//! building, and this module builds the shims as packages of one Go program
//! in a workspace, so Go selects one version of each shared dependency.

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Environment variable the engine scripts look for.
pub const ENV: &str = "OCI_LIB_SHARED_SHIM";

const LIBRARY: &str = "ocilibshim";

/// An empty directory for the engine scripts to record their tags in.
pub fn tags_dir() -> Result<PathBuf, String> {
    let dir = out_dir()?.join("shared-shim-tags");
    reset(&dir)?;
    Ok(dir)
}

/// Build the shims of `engines` (module names under `engines/`) into one
/// c-archive and link it.
pub fn link(root: &Path, tags_dir: &Path, engines: &[&str]) -> Result<(), String> {
    let out_dir = out_dir()?;
    let mut tags = BTreeSet::new();
    for entry in
        fs::read_dir(tags_dir).map_err(|e| format!("reading {}: {e}", tags_dir.display()))?
    {
        let path = entry.map_err(|e| e.to_string())?.path();
        let text =
            fs::read_to_string(&path).map_err(|e| format!("reading {}: {e}", path.display()))?;
        tags.extend(
            text.split(',')
                .filter(|tag| !tag.is_empty())
                .map(str::to_string),
        );
    }

    let work = out_dir.join("shared-shim");
    reset(&work)?;
    let mut go_version = Vec::new();
    let mut uses = String::from("\t./main\n");
    let mut imports = String::new();
    for module in engines {
        let package = format!("{module}shim");
        let dest = work.join(&package);
        copy_shim(
            &root.join("engines").join(module).join("shim"),
            &dest,
            &package,
        )?;
        let go_mod = read(&dest.join("go.mod"))?;
        let path = directive(&go_mod, "module")
            .ok_or_else(|| format!("engines/{module}/shim/go.mod has no module directive"))?;
        if let Some(version) = directive(&go_mod, "go") {
            go_version = go_version.max(parse_version(version));
        }
        uses.push_str(&format!("\t./{package}\n"));
        imports.push_str(&format!("\t_ \"{path}\"\n"));
    }
    let go_version = go_version
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(".");

    write(
        &work.join("go.work"),
        &format!("go {go_version}\n\nuse (\n{uses})\n"),
    )?;
    write(
        &work.join("main/go.mod"),
        &format!("module {LIBRARY}\n\ngo {go_version}\n"),
    )?;
    // The shims' `//export` functions are exported from the archive because
    // their packages are linked into this program.
    write(
        &work.join("main/main.go"),
        &format!("package main\n\nimport \"C\"\n\nimport (\n{imports})\n\nfunc main() {{}}\n"),
    )?;

    let go = env::var("GO").unwrap_or_else(|_| "go".to_string());
    let archive = out_dir.join(format!("lib{LIBRARY}.a"));
    let mut cmd = Command::new(&go);
    cmd.current_dir(work.join("main"))
        .env("CGO_ENABLED", "1")
        .env("GO111MODULE", "on")
        .env("GOWORK", work.join("go.work"))
        .arg("build")
        .arg("-buildmode=c-archive")
        .arg("-trimpath")
        .arg("-buildvcs=false");
    if !tags.is_empty() {
        cmd.arg("-tags")
            .arg(tags.into_iter().collect::<Vec<_>>().join(","));
    }
    cmd.arg("-o").arg(&archive).arg(".");
    let host = env::var("HOST").unwrap_or_default();
    let target = env::var("TARGET").unwrap_or_default();
    if host != target {
        cmd.env("GOOS", "linux");
        cmd.env("GOARCH", goarch(&target)?);
        if let Ok(cc) = env::var("CC") {
            cmd.env("CC", cc);
        }
    }
    let output = cmd
        .output()
        .map_err(|err| format!("starting `{go} build`: {err}"))?;
    if !output.status.success() {
        return Err(format!(
            "go build -buildmode=c-archive of the combined engine shims failed:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static:+whole-archive={LIBRARY}");
    Ok(())
}

/// Copy a shim without its tests, as package `package` instead of `main`.
fn copy_shim(from: &Path, to: &Path, package: &str) -> Result<(), String> {
    for entry in fs::read_dir(from).map_err(|e| format!("reading {}: {e}", from.display()))? {
        let path = entry.map_err(|e| e.to_string())?.path();
        let name = path
            .file_name()
            .expect("directory entry")
            .to_string_lossy()
            .into_owned();
        let dest = to.join(&name);
        if path.is_dir() {
            copy_shim(&path, &dest, package)?;
        } else if name.ends_with("_test.go") {
            continue;
        } else if name.ends_with(".go") {
            let mut source = String::new();
            let mut renamed = false;
            for line in read(&path)?.split_inclusive('\n') {
                if !renamed && line.trim_end() == "package main" {
                    source.push_str(&format!("package {package}\n"));
                    renamed = true;
                } else {
                    source.push_str(line);
                }
            }
            if !renamed {
                return Err(format!("{} is not in package main", path.display()));
            }
            write(&dest, &source)?;
        } else {
            fs::create_dir_all(to).map_err(|e| format!("creating {}: {e}", to.display()))?;
            fs::copy(&path, &dest).map_err(|e| format!("copying {}: {e}", path.display()))?;
        }
    }
    Ok(())
}

/// The argument of a single-line `go.mod` directive.
fn directive<'a>(go_mod: &'a str, name: &str) -> Option<&'a str> {
    go_mod.lines().find_map(|line| {
        let rest = line.trim().strip_prefix(name)?;
        rest.starts_with(char::is_whitespace).then(|| rest.trim())
    })
}

fn parse_version(version: &str) -> Vec<u32> {
    version
        .split('.')
        .map(|part| part.parse().unwrap_or(0))
        .collect()
}

fn goarch(target: &str) -> Result<&'static str, String> {
    match target.split('-').next().unwrap_or("") {
        "x86_64" => Ok("amd64"),
        "aarch64" => Ok("arm64"),
        "riscv64" => Ok("riscv64"),
        "s390x" => Ok("s390x"),
        "powerpc64le" => Ok("ppc64le"),
        other => Err(format!("no GOARCH mapping for target arch {other}")),
    }
}

fn out_dir() -> Result<PathBuf, String> {
    env::var("OUT_DIR")
        .map(PathBuf::from)
        .map_err(|e| e.to_string())
}

fn reset(dir: &Path) -> Result<(), String> {
    if dir.exists() {
        fs::remove_dir_all(dir).map_err(|e| format!("clearing {}: {e}", dir.display()))?;
    }
    fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))
}

fn read(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))
}

fn write(path: &Path, contents: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("creating {}: {e}", parent.display()))?;
    }
    fs::write(path, contents).map_err(|e| format!("writing {}: {e}", path.display()))
}
