// SPDX-License-Identifier: Apache-2.0

//! `cargo xtask coalesce [--check]`: regenerate the published `oci-lib` bundle.
//!
//! `coalescer` inlines each member's Rust sources into `src/<module>/` and
//! merges their runtime dependencies behind one feature per member. That is
//! not yet a crate that builds from crates.io, because the members also rely
//! on things outside their `.rs` files. This task stages the coalescer output
//! and completes it:
//!
//! - non-Rust files under a member's `src/` (`include_str!` targets),
//! - `engines/<module>/`: the member's build script, Go shim, C sources, and
//!   protobuf definitions, copied verbatim, plus a `build.rs` that runs the
//!   script of every enabled module,
//! - the members' own features (`vm`, `default-policy`, …), build
//!   dependencies, and dev-dependencies,
//! - crate-level documentation, and rustfmt over the generated Rust.
//!
//! `--check` compares the staged tree with `crates/oci-lib` and fails when
//! they differ, so the committed bundle cannot drift from the members.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use toml::{Table, Value};

use crate::Result;

/// Files and directories of a member crate its build script reads.
const ENGINE_ASSETS: [&str; 4] = ["build.rs", "shim", "native", "api"];

/// Member build scripts reach a coalesced crate (`oci_util::vm`) only under
/// `cfg(feature = "vm")`, so that feature enables what those sources need.
const BUILD_SCRIPT_FEATURE: &str = "vm";

/// Sources of `oci-util` the member build scripts call into, as module names
/// under `src/util/vm/`.
const BUILD_SCRIPT_UTIL_MODULES: [&str; 4] = ["attest", "check", "config", "embed"];

const EDITION: &str = "2024";

/// Builds the engines' Go shims as one c-archive on Linux. Kept as a real
/// source file in `xtask/assets/` and copied to `engines/`.
const SHARED_SHIM: &str = "shared_shim.rs";

pub(crate) struct Report {
    pub(crate) bundle: String,
    pub(crate) members: usize,
    pub(crate) changed: Vec<PathBuf>,
}

struct Member {
    package: String,
    feature: String,
    module: String,
    description: Option<String>,
    dir: PathBuf,
    manifest: Table,
}

impl Member {
    fn has_engine(&self) -> bool {
        self.dir.join("build.rs").is_file()
    }

    /// Every `[<kind>]` and `[target.<cfg>.<kind>]` table, with its target.
    fn dep_tables(&self, kind: &str) -> Vec<(Option<&str>, &Table)> {
        let mut tables = Vec::new();
        if let Some(table) = self.manifest.get(kind).and_then(Value::as_table) {
            tables.push((None, table));
        }
        if let Some(targets) = self.manifest.get("target").and_then(Value::as_table) {
            for (cfg, target) in targets {
                if let Some(table) = target.get(kind).and_then(Value::as_table) {
                    tables.push((Some(cfg.as_str()), table));
                }
            }
        }
        tables
    }

    fn features(&self) -> impl Iterator<Item = (&str, Vec<&str>)> {
        self.manifest
            .get("features")
            .and_then(Value::as_table)
            .into_iter()
            .flatten()
            .map(|(name, entries)| {
                let entries = entries
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                (name.as_str(), entries)
            })
    }
}

pub(crate) fn coalesce(root: &Path, check_only: bool) -> Result<Report> {
    let plan = coalescer::discover_workspace(root).map_err(|e| format!("{e:#}"))?;
    let bundle_dir = plan.bundle.dir.clone();
    let stage = root.join("target/coalesce").join(&plan.bundle.package_name);
    if stage.exists() {
        fs::remove_dir_all(&stage).map_err(|e| format!("clearing {}: {e}", stage.display()))?;
    }
    fs::create_dir_all(&stage).map_err(|e| format!("creating {}: {e}", stage.display()))?;
    copy_file(&bundle_dir.join("Cargo.toml"), &stage.join("Cargo.toml"))?;

    let mut staged = plan.clone();
    staged.bundle.dir = stage.clone();
    coalescer::coalesce_bundle(&staged, false).map_err(|e| format!("{e:#}"))?;

    let members = plan
        .members
        .iter()
        .map(|member| {
            let path = member.dir.join("Cargo.toml");
            let manifest = read(&path)?
                .parse::<Table>()
                .map_err(|e| format!("parsing {}: {e}", path.display()))?;
            Ok(Member {
                package: member.package_name.clone(),
                feature: member.feature.clone(),
                module: member.module.clone(),
                description: member.description.clone(),
                dir: member.dir.clone(),
                manifest,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    prune_unreachable(&members, &stage)?;
    copy_source_assets(&members, &stage)?;
    copy_engines(root, &members, &stage)?;
    write(&stage.join("build.rs"), &render_build_script(&members))?;
    patch_manifest(
        &stage.join("Cargo.toml"),
        &plan.bundle.package_name,
        &members,
    )?;
    patch_lib_rs(&stage.join("src/lib.rs"), &members)?;
    rustfmt(&stage)?;

    let mut managed = vec![
        PathBuf::from("Cargo.toml"),
        PathBuf::from("build.rs"),
        PathBuf::from("engines"),
        PathBuf::from("src/lib.rs"),
    ];
    managed.extend(members.iter().map(|m| Path::new("src").join(&m.module)));
    let changed = sync(&stage, &bundle_dir, &managed, check_only)?;

    Ok(Report {
        bundle: plan.bundle.package_name,
        members: members.len(),
        changed,
    })
}

/// Remove the inlined sources no `mod` declaration reaches from the module
/// root. coalescer copies every `.rs` file but the binary root, so modules
/// only `main.rs` declares (`serve.rs`) would ship without being compiled.
fn prune_unreachable(members: &[Member], stage: &Path) -> Result<()> {
    for member in members {
        let dir = stage.join("src").join(&member.module);
        let mut reachable = BTreeSet::new();
        let mut pending = vec![dir.join("mod.rs")];
        while let Some(file) = pending.pop() {
            if !reachable.insert(file.clone()) {
                continue;
            }
            // `mod.rs` keeps its children beside it; `name.rs` in `name/`.
            let children = if file.file_name().is_some_and(|name| name == "mod.rs") {
                file.parent().expect("file in a directory").to_path_buf()
            } else {
                file.with_extension("")
            };
            for name in declared_modules(&read(&file)?) {
                let flat = children.join(format!("{name}.rs"));
                let nested = children.join(&name).join("mod.rs");
                match (flat.is_file(), nested.is_file()) {
                    (true, _) => pending.push(flat),
                    (_, true) => pending.push(nested),
                    _ => {
                        return Err(format!(
                            "{} declares `mod {name};` with no source file",
                            file.display()
                        ));
                    }
                }
            }
        }
        for file in files_under(&dir)? {
            if file.extension().is_some_and(|ext| ext == "rs") && !reachable.contains(&file) {
                fs::remove_file(&file).map_err(|e| format!("removing {}: {e}", file.display()))?;
            }
        }
    }
    Ok(())
}

/// The Rust sources a member's library compiles in the bundle, and those
/// only its binary compiles (`main.rs` and what `prune_unreachable` removed).
fn member_sources(member: &Member, stage: &Path) -> Result<(String, String)> {
    let staged = stage.join("src").join(&member.module);
    let mut library = String::new();
    for file in files_under(&staged)? {
        if file.extension().is_some_and(|ext| ext == "rs") {
            library.push_str(&read(&file)?);
        }
    }
    let src = member.dir.join("src");
    let mut binary = String::new();
    for file in files_under(&src)? {
        let rel = file.strip_prefix(&src).expect("walked from src");
        if file.extension().is_some_and(|ext| ext == "rs")
            && rel != Path::new("lib.rs")
            && !staged.join(rel).is_file()
        {
            binary.push_str(&read(&file)?);
        }
    }
    Ok((library, binary))
}

/// Whether `source` names the crate `ident` as a whole word.
fn names_crate(source: &str, ident: &str) -> bool {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    source.match_indices(ident).any(|(at, _)| {
        !source[..at].ends_with(is_ident) && !source[at + ident.len()..].starts_with(is_ident)
    })
}

/// Names of the out-of-line modules (`mod name;`) a source file declares.
fn declared_modules(source: &str) -> Vec<String> {
    source
        .lines()
        .filter_map(|line| {
            let mut line = line.trim();
            if let Some(rest) = line.strip_prefix("pub") {
                line = match rest.trim_start().strip_prefix('(') {
                    Some(scoped) => scoped.split_once(')')?.1,
                    None => rest,
                }
                .trim_start();
            }
            let name = line.strip_prefix("mod ")?.strip_suffix(';')?.trim();
            name.chars()
                .all(|c| c.is_alphanumeric() || c == '_')
                .then(|| name.to_string())
        })
        .collect()
}

/// Copy what `include_str!` and friends read next to the inlined sources.
fn copy_source_assets(members: &[Member], stage: &Path) -> Result<()> {
    for member in members {
        let src = member.dir.join("src");
        for file in files_under(&src)? {
            if file.extension().is_some_and(|ext| ext == "rs") {
                continue;
            }
            let rel = file.strip_prefix(&src).expect("walked from src");
            copy_file(&file, &stage.join("src").join(&member.module).join(rel))?;
        }
    }
    Ok(())
}

fn copy_engines(root: &Path, members: &[Member], stage: &Path) -> Result<()> {
    if members.iter().filter(|m| m.has_engine()).count() > 1 {
        copy_file(
            &root.join("xtask/assets").join(SHARED_SHIM),
            &stage.join("engines").join(SHARED_SHIM),
        )?;
    }
    for member in members.iter().filter(|m| m.has_engine()) {
        let dest = stage.join("engines").join(&member.module);
        for asset in ENGINE_ASSETS {
            let source = member.dir.join(asset);
            if source.is_file() {
                copy_file(&source, &dest.join(asset))?;
            } else if source.is_dir() {
                for file in files_under(&source)? {
                    let rel = file.strip_prefix(&member.dir).expect("walked from member");
                    copy_file(&file, &dest.join(rel))?;
                }
            }
        }
    }
    Ok(())
}

fn feature_cfg(members: &[&Member]) -> String {
    let features: Vec<String> = members
        .iter()
        .map(|m| format!("feature = \"{}\"", m.feature))
        .collect();
    format!("#[cfg(any({}))]", features.join(", "))
}

/// The bundle's `build.rs`: one module per engine that `include!`s the
/// member's unmodified build script and runs it against `engines/<module>`.
fn render_build_script(members: &[Member]) -> String {
    let engines: Vec<&Member> = members.iter().filter(|m| m.has_engine()).collect();
    let any_engine = feature_cfg(&engines);
    let guest = format!("#[cfg(all(feature = \"{BUILD_SCRIPT_FEATURE}\", target_os = \"macos\"))]");

    let mut out = String::new();
    out.push_str("// SPDX-License-Identifier: Apache-2.0\n");
    out.push_str("// @generated by `cargo xtask coalesce`. Do not edit.\n\n");
    out.push_str(
        "//! Build script for the coalesced bundle.\n\
         //!\n\
         //! Each engine module keeps the build script of the workspace crate it was\n\
         //! coalesced from, copied verbatim to `engines/<module>/build.rs` next to that\n\
         //! crate's Go shim, C sources, and protobuf definitions. This script runs the\n\
         //! one of every enabled module against that directory. A build with no engine\n\
         //! feature does nothing here.\n\n",
    );
    out.push_str(&format!("{any_engine}\nuse std::path::Path;\n\n"));

    out.push_str(
        "// The engine scripts embed the macOS guest through `oci_util::vm`, which the\n\
         // bundle carries as `src/util/vm`.\n",
    );
    for module in BUILD_SCRIPT_UTIL_MODULES {
        out.push_str(&format!(
            "{guest}\n#[allow(dead_code)]\n#[path = \"src/util/vm/{module}.rs\"]\npub mod {module};\n"
        ));
    }
    out.push_str(&format!(
        "\n{guest}\n#[allow(unused_imports)]\nmod util {{\n    pub mod vm {{\n        \
         pub use crate::config::EmbedConfig;\n        pub use crate::embed::embed_guest;\n        \
         pub use crate::{{attest, check, config}};\n    }}\n}}\n\n"
    ));

    for member in &engines {
        out.push_str(&format!(
            "#[cfg(feature = \"{feature}\")]\n#[allow(dead_code)]\nmod {module}_engine {{\n    \
             {guest}\n    use crate::util as oci_util;\n\n    \
             include!(\"engines/{module}/build.rs\");\n\n    \
             pub fn build() -> Result<(), String> {{\n        run()\n    }}\n}}\n\n",
            feature = member.feature,
            module = member.module,
        ));
    }
    if engines.len() > 1 {
        out.push_str(&format!(
            "{any_engine}\n#[path = \"engines/{SHARED_SHIM}\"]\nmod shared_shim;\n\n"
        ));
    }

    out.push_str(&format!(
        "fn main() {{\n    println!(\"cargo:rerun-if-changed=build.rs\");\n    \
         {any_engine}\n    if let Err(err) = engines() {{\n        \
         eprintln!(\"build.rs: {{err}}\");\n        std::process::exit(1);\n    }}\n}}\n\n"
    ));

    out.push_str(&format!(
        "{any_engine}\nfn engines() -> Result<(), String> {{\n"
    ));
    if engines.len() > 1 {
        let enabled: Vec<String> = engines
            .iter()
            .map(|m| {
                format!(
                    "cfg!(feature = \"{}\").then_some(\"{}\")",
                    m.feature, m.module
                )
            })
            .collect();
        out.push_str(&format!(
            "    let enabled: Vec<&str> = [{}].into_iter().flatten().collect();\n    \
             // Each engine links its Go shim as a c-archive with its own Go runtime,\n    \
             // and a Linux binary cannot link two. They are built as one instead.\n    \
             let shared = if enabled.len() > 1\n        \
             && std::env::var(\"CARGO_CFG_TARGET_OS\").as_deref() == Ok(\"linux\")\n    {{\n        \
             Some(shared_shim::tags_dir()?)\n    }} else {{\n        None\n    }};\n",
            enabled.join(", ")
        ));
    } else {
        out.push_str("    let shared: Option<std::path::PathBuf> = None;\n");
    }
    for member in &engines {
        out.push_str(&format!(
            "    #[cfg(feature = \"{feature}\")]\n    \
             engine(\"{module}\", {module}_engine::build, shared.as_deref())?;\n",
            feature = member.feature,
            module = member.module,
        ));
    }
    if engines.len() > 1 {
        out.push_str(
            "    if let Some(dir) = &shared {\n        \
             let root = std::env::var(\"CARGO_MANIFEST_DIR\").map_err(|e| e.to_string())?;\n        \
             shared_shim::link(Path::new(&root), dir, &enabled)?;\n    }\n",
        );
    }
    out.push_str("    Ok(())\n}\n\n");

    let shared_env = if engines.len() > 1 {
        "shared_shim::ENV"
    } else {
        "\"OCI_LIB_SHARED_SHIM\""
    };
    out.push_str(&format!(
        "/// Run one engine's build script with `CARGO_MANIFEST_DIR` pointing at its\n\
         /// directory, which is where it looks for its sources. With `shared`, the\n\
         /// script leaves its Go shim to the combined archive.\n\
         {any_engine}\n\
         fn engine(module: &str, build: fn() -> Result<(), String>, shared: Option<&Path>) -> Result<(), String> {{\n    \
         let manifest = std::env::var(\"CARGO_MANIFEST_DIR\").map_err(|e| e.to_string())?;\n    \
         let dir = Path::new(&manifest).join(\"engines\").join(module);\n    \
         // SAFETY: the script is single-threaded outside of the calls it waits on.\n    \
         unsafe {{\n        std::env::set_var(\"CARGO_MANIFEST_DIR\", &dir);\n        \
         if let Some(shared) = shared {{\n            std::env::set_var({shared_env}, shared);\n        }}\n    }}\n    \
         let result = build();\n    \
         // SAFETY: as above.\n    \
         unsafe {{\n        std::env::set_var(\"CARGO_MANIFEST_DIR\", &manifest);\n        \
         std::env::remove_var({shared_env});\n    }}\n    \
         result.map_err(|err| format!(\"{{module}} engine: {{err}}\"))\n}}\n"
    ));
    out
}

fn is_optional(spec: &Value) -> bool {
    spec.get("optional").and_then(Value::as_bool) == Some(true)
}

fn as_optional(spec: &Value) -> Value {
    let mut table = match spec {
        Value::Table(table) => table.clone(),
        other => Table::from_iter([("version".to_string(), other.clone())]),
    };
    table.insert("optional".to_string(), Value::Boolean(true));
    Value::Table(table)
}

fn as_required(spec: &Value) -> Value {
    match spec {
        Value::Table(table) => {
            let mut table = table.clone();
            table.remove("optional");
            Value::Table(table)
        }
        other => other.clone(),
    }
}

/// Insert `spec` under `name`, keeping an existing entry and adding the
/// features it lacks.
fn merge_dep(deps: &mut Table, name: &str, spec: Value) {
    let Some(existing) = deps.get_mut(name) else {
        deps.insert(name.to_string(), spec);
        return;
    };
    let incoming: Vec<Value> = spec
        .get("features")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if incoming.is_empty() {
        return;
    }
    if !existing.is_table() {
        *existing = Value::Table(Table::from_iter([(
            "version".to_string(),
            existing.clone(),
        )]));
    }
    let table = existing.as_table_mut().expect("made a table above");
    let mut features: BTreeSet<String> = table
        .get("features")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .chain(&incoming)
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    table.insert(
        "features".to_string(),
        Value::Array(
            std::mem::take(&mut features)
                .into_iter()
                .map(Value::String)
                .collect(),
        ),
    );
}

fn target_table<'a>(doc: &'a mut Table, target: Option<&str>, kind: &str) -> &'a mut Table {
    let parent = match target {
        None => doc,
        Some(cfg) => child_table(child_table(doc, "target"), cfg),
    };
    child_table(parent, kind)
}

fn child_table<'a>(table: &'a mut Table, key: &str) -> &'a mut Table {
    table
        .entry(key.to_string())
        .or_insert_with(|| Value::Table(Table::new()))
        .as_table_mut()
        .expect("manifest section is a table")
}

/// Add to the coalescer manifest what it leaves out: the members' own
/// features, their build dependencies, and their dev-dependencies.
fn patch_manifest(path: &Path, bundle: &str, members: &[Member]) -> Result<()> {
    let stage = path.parent().expect("manifest in the staged crate");
    let mut doc = read(path)?
        .parse::<Table>()
        .map_err(|e| format!("parsing {}: {e}", path.display()))?;
    let by_package: BTreeMap<&str, &Member> =
        members.iter().map(|m| (m.package.as_str(), m)).collect();

    let mut features: BTreeMap<String, BTreeSet<String>> = doc
        .get("features")
        .and_then(Value::as_table)
        .ok_or("coalescer wrote no [features]")?
        .iter()
        .map(|(name, entries)| {
            let entries = entries
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            (name.clone(), entries)
        })
        .collect();
    let reserved: BTreeSet<String> = features.keys().cloned().collect();

    // Build and dev tables are rebuilt from the members on every run.
    doc.remove("build-dependencies");
    doc.remove("dev-dependencies");

    for member in members {
        // coalescer enables every dependency of a member with its module
        // feature. A dependency the member marks optional belongs to the
        // member feature that names it, which is forwarded below.
        let mut optional: BTreeMap<&str, bool> = BTreeMap::new();
        for (_, table) in member.dep_tables("dependencies") {
            for (name, spec) in table {
                *optional.entry(name.as_str()).or_insert(true) &= is_optional(spec);
            }
        }
        let (library, binary) = member_sources(member, stage)?;
        let module_feature = features.entry(member.feature.clone()).or_default();
        for (name, _) in optional.iter().filter(|(_, optional)| **optional) {
            match by_package.get(name) {
                Some(internal) => module_feature.remove(&internal.feature),
                None => module_feature.remove(&format!("dep:{name}")),
            };
        }
        // A dependency only the member's binary names stays behind with it.
        // The library test is negative only: build scripts generate code
        // (tonic) that names crates no source file does.
        for name in optional
            .keys()
            .filter(|name| !by_package.contains_key(*name))
        {
            let ident = name.replace('-', "_");
            if names_crate(&binary, &ident) && !names_crate(&library, &ident) {
                module_feature.remove(&format!("dep:{name}"));
            }
        }

        for (name, entries) in member.features() {
            if name == "default" {
                continue;
            }
            if reserved.contains(name) {
                return Err(format!(
                    "feature `{name}` of {} collides with a bundle feature",
                    member.package
                ));
            }
            let forwarded = features.entry(name.to_string()).or_default();
            for entry in entries {
                let (package, feature) = match entry.split_once('/') {
                    Some((package, feature)) => (package.trim_end_matches('?'), Some(feature)),
                    None => (entry.strip_prefix("dep:").unwrap_or(""), None),
                };
                match (by_package.get(package), feature) {
                    // A feature of a coalesced crate is the bundle feature of that name.
                    (Some(_), Some(feature)) => {
                        if feature != name {
                            forwarded.insert(feature.to_string());
                        }
                    }
                    (Some(internal), None) => {
                        forwarded.insert(internal.feature.clone());
                    }
                    (None, _) => {
                        forwarded.insert(entry.to_string());
                    }
                }
            }
        }

        for (target, table) in member.dep_tables("build-dependencies") {
            for (name, spec) in table {
                let Some(internal) = by_package.get(name.as_str()) else {
                    merge_dep(
                        target_table(&mut doc, target, "build-dependencies"),
                        name,
                        as_optional(spec),
                    );
                    if !is_optional(spec) {
                        features
                            .entry(member.feature.clone())
                            .or_default()
                            .insert(format!("dep:{name}"));
                    }
                    continue;
                };
                // The build script compiles the coalesced crate's sources
                // itself, so it needs the dependencies behind the features
                // the member asked that crate for.
                if !member.features().any(|(f, _)| f == BUILD_SCRIPT_FEATURE) {
                    return Err(format!(
                        "{} build-depends on {name} without a `{BUILD_SCRIPT_FEATURE}` feature",
                        member.package
                    ));
                }
                let requested: Vec<&str> = spec
                    .get("features")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                for (feature, entries) in internal.features() {
                    if !requested.contains(&feature) {
                        continue;
                    }
                    for dep in entries.iter().filter_map(|e| e.strip_prefix("dep:")) {
                        let dep_spec = internal
                            .dep_tables("dependencies")
                            .into_iter()
                            .find_map(|(_, table)| table.get(dep))
                            .ok_or_else(|| format!("{name} has no dependency `{dep}`"))?;
                        merge_dep(
                            target_table(&mut doc, target, "build-dependencies"),
                            dep,
                            as_optional(dep_spec),
                        );
                        features
                            .entry(BUILD_SCRIPT_FEATURE.to_string())
                            .or_default()
                            .insert(format!("dep:{dep}"));
                    }
                }
            }
        }

        // The inlined sources keep their unit tests.
        for (target, table) in member.dep_tables("dev-dependencies") {
            for (name, spec) in table {
                // A member depends on itself to switch its own features on
                // for tests; the bundle does the same.
                if *name == member.package {
                    let mut own =
                        Table::from_iter([("path".to_string(), Value::String(".".to_string()))]);
                    if let Some(features) = spec.get("features") {
                        own.insert("features".to_string(), features.clone());
                    }
                    merge_dep(
                        target_table(&mut doc, target, "dev-dependencies"),
                        bundle,
                        Value::Table(own),
                    );
                    continue;
                }
                if by_package.contains_key(name.as_str()) {
                    continue;
                }
                merge_dep(
                    target_table(&mut doc, target, "dev-dependencies"),
                    name,
                    as_required(spec),
                );
            }
        }
    }

    // Drop the optional dependencies no feature enables any more.
    let enabled: BTreeSet<&str> = features
        .values()
        .flatten()
        .filter_map(|entry| match entry.split_once('/') {
            Some((dep, _)) => Some(dep.trim_end_matches('?')),
            None => entry.strip_prefix("dep:"),
        })
        .collect();
    let unused = |name: &str, spec: &mut Value| is_optional(spec) && !enabled.contains(name);
    if let Some(Value::Table(table)) = doc.get_mut("dependencies") {
        table.retain(|name, spec| !unused(name, spec));
    }
    if let Some(Value::Table(targets)) = doc.get_mut("target") {
        for (_, target) in targets.iter_mut() {
            if let Some(Value::Table(table)) = target.get_mut("dependencies") {
                table.retain(|name, spec| !unused(name, spec));
            }
        }
    }

    let features = features
        .into_iter()
        .map(|(name, entries)| {
            let entries = entries.into_iter().map(Value::String).collect();
            (name, Value::Array(entries))
        })
        .collect();
    doc.insert("features".to_string(), Value::Table(features));

    // docs.rs has no Go toolchain or network, so it documents the modules
    // that build without an engine.
    let documented = members
        .iter()
        .filter(|m| !m.has_engine())
        .map(|m| Value::String(m.feature.clone()))
        .collect();
    let metadata = child_table(child_table(&mut doc, "package"), "metadata");
    child_table(child_table(metadata, "docs"), "rs")
        .insert("features".to_string(), Value::Array(documented));

    let rendered =
        toml::to_string_pretty(&doc).map_err(|e| format!("serializing bundle manifest: {e}"))?;
    write(path, &rendered)
}

/// Replace coalescer's two-line crate documentation, and the
/// `deny(missing_docs)` the members themselves do not all meet.
fn patch_lib_rs(path: &Path, members: &[Member]) -> Result<()> {
    const HEADER: &str = "//! Self-contained bundle crate coalesced from workspace crates behind opt-in Cargo features.\n\
                          //!\n\
                          //! Generated by `coalescer`.\n\n\
                          #![deny(missing_docs)]\n\n";
    let source = read(path)?;
    let body = source
        .strip_prefix(HEADER)
        .ok_or_else(|| format!("{} does not start with coalescer's header", path.display()))?;

    let mut docs = String::from(
        "//! Daemonless OCI image building and container execution, published as one\n\
         //! feature-gated crate.\n\
         //!\n\
         //! No module is enabled by default. Each of these features adds one module:\n\
         //!\n\
         //! | Feature | Module | Contents |\n\
         //! |---|---|---|\n",
    );
    for member in members {
        docs.push_str(&format!(
            "//! | `{}` | `oci_lib::{}` | {} |\n",
            member.feature,
            member.module,
            member.description.as_deref().unwrap_or(&member.package),
        ));
    }
    docs.push_str(
        "//!\n\
         //! `all` enables every module. These features change how the enabled modules\n\
         //! are built:\n\
         //!\n\
         //! - `vm`: on macOS, run the `builder`, `runner`, and `cri` engines in an Apple\n\
         //!   Virtualization Linux guest embedded in the binary. Without it those modules\n\
         //!   compile on macOS and return `ErrorCode::Unsupported`. The build script\n\
         //!   downloads the guest of the matching GitHub release, or takes it from the\n\
         //!   `RO{B,R,K}_GUEST_KERNEL` / `RO{B,R,K}_GUEST_INITRD` environment variables.\n\
         //! - `default-policy`: `builder` falls back to the containers-common signature\n\
         //!   policy when `Config::signature_policy` is unset. Without it an unset policy\n\
         //!   fails closed.\n\
         //! - `test-support`: the in-process fake engine of `cri`. Not for production.\n\
         //!\n\
         //! # Build requirements\n\
         //!\n\
         //! `util` is pure Rust. The engine modules have a build script:\n\
         //!\n\
         //! - Linux: Go 1.26 or newer and a C compiler. Each engine is a Go c-archive\n\
         //!   linked into the binary, and Go fetches its modules during the build.\n\
         //!   With several engines enabled, their shims are built as one Go program,\n\
         //!   since a binary can hold only one Go runtime.\n\
         //! - macOS: a C compiler; with `vm`, also `curl` and network access unless the\n\
         //!   guest is supplied through the environment variables above.\n\
         //! - Other targets link a stub that returns `ErrorCode::Unsupported`.\n\
         //!\n\
         //! This crate is generated by `cargo xtask coalesce` from the workspace crates\n\
         //! at <https://github.com/heimsbru/oci-lib>.\n\n\
         // A member may have a module named after itself (`oci-builder` has\n\
         // `builder.rs`), which lands inside the module of the same name here.\n\
         #![allow(clippy::module_inception)]\n\n",
    );
    write(path, &format!("{docs}{body}"))
}

/// Format the generated Rust the way `cargo fmt --all` will check it. The
/// engine build scripts are reached through `include!` and stay verbatim.
fn rustfmt(stage: &Path) -> Result<()> {
    let mut files = vec![stage.join("build.rs")];
    files.extend(
        files_under(&stage.join("src"))?
            .into_iter()
            .filter(|file| file.extension().is_some_and(|ext| ext == "rs")),
    );
    let status = Command::new("rustfmt")
        .args(["--edition", EDITION])
        .args(&files)
        .status()
        .map_err(|e| format!("starting rustfmt: {e}"))?;
    if !status.success() {
        return Err("rustfmt failed on the generated bundle".into());
    }
    Ok(())
}

/// Make `managed` under `bundle` match `stage`. Returns the paths that
/// differ; with `check_only` nothing is written.
fn sync(
    stage: &Path,
    bundle: &Path,
    managed: &[PathBuf],
    check_only: bool,
) -> Result<Vec<PathBuf>> {
    let mut wanted = BTreeSet::new();
    let mut present = BTreeSet::new();
    for path in managed {
        for (root, set) in [(stage, &mut wanted), (bundle, &mut present)] {
            let full = root.join(path);
            if full.is_file() {
                set.insert(path.clone());
            } else if full.is_dir() {
                for file in files_under(&full)? {
                    set.insert(
                        file.strip_prefix(root)
                            .expect("walked from root")
                            .to_path_buf(),
                    );
                }
            }
        }
    }

    let mut changed = Vec::new();
    for rel in &wanted {
        let (from, to) = (stage.join(rel), bundle.join(rel));
        let same = to.is_file()
            && fs::read(&from).map_err(|e| format!("reading {}: {e}", from.display()))?
                == fs::read(&to).map_err(|e| format!("reading {}: {e}", to.display()))?;
        if !same {
            if !check_only {
                copy_file(&from, &to)?;
            }
            changed.push(to);
        }
    }
    for rel in present.difference(&wanted) {
        let stale = bundle.join(rel);
        if !check_only {
            fs::remove_file(&stale).map_err(|e| format!("removing {}: {e}", stale.display()))?;
        }
        changed.push(stale);
    }
    Ok(changed)
}

fn files_under(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        if !dir.is_dir() {
            continue;
        }
        for entry in fs::read_dir(&dir).map_err(|e| format!("reading {}: {e}", dir.display()))? {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

fn copy_file(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("creating {}: {e}", parent.display()))?;
    }
    fs::copy(from, to)
        .map(drop)
        .map_err(|e| format!("copying {} to {}: {e}", from.display(), to.display()))
}

fn read(path: &Path) -> Result<String> {
    fs::read_to_string(path).map_err(|e| format!("reading {}: {e}", path.display()))
}

fn write(path: &Path, contents: &str) -> Result<()> {
    fs::write(path, contents).map_err(|e| format!("writing {}: {e}", path.display()))
}
