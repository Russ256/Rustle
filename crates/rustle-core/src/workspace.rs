//! Finds the crates to index, and the files on disk.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Component, Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context, Result, bail};
use cargo_metadata::{MetadataCommand, TargetKind};
use ignore::WalkBuilder;

/// Changes whenever a file's contents do, as far as the file system can tell.
pub type Stamp = (Option<SystemTime>, u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrateKind {
    Lib,
    Bin,
    Test,
    Bench,
    Example,
    BuildScript,
}

impl CrateKind {
    pub fn plural(self) -> &'static str {
        match self {
            CrateKind::Lib => "libs",
            CrateKind::Bin => "bins",
            CrateKind::Test => "tests",
            CrateKind::Bench => "benches",
            CrateKind::Example => "examples",
            CrateKind::BuildScript => "build scripts",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            CrateKind::Lib => "lib",
            CrateKind::Bin => "bin",
            CrateKind::Test => "test",
            CrateKind::Bench => "bench",
            CrateKind::Example => "example",
            CrateKind::BuildScript => "build script",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Crate {
    /// Path its items are listed under. For libraries this is the name used in `use`.
    pub path: Vec<String>,
    pub kind: CrateKind,
    pub root_file: PathBuf,
    pub edition: String,
    pub package: usize,
}

#[derive(Debug, Clone)]
pub struct Package {
    pub name: String,
    pub dir: PathBuf,
    /// Name in code, to package name, for every declared dependency.
    pub dependencies: HashMap<String, String>,
    pub lib_name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Workspace {
    /// Paths in results are relative to this.
    pub root: PathBuf,
    pub packages: Vec<Package>,
    pub crates: Vec<Crate>,
    pub manifests: BTreeSet<PathBuf>,
}

impl Workspace {
    /// Loads the workspace containing `dir`, or failing that, every one below it.
    pub fn load(dir: &Path) -> Result<Workspace> {
        let dir = std::path::absolute(dir)?;
        if !dir.is_dir() {
            bail!("{} is not a directory", dir.display());
        }
        let mut ws = Workspace {
            root: dir.clone(),
            packages: vec![],
            crates: vec![],
            manifests: BTreeSet::new(),
        };
        if dir.ancestors().any(|d| d.join("Cargo.toml").is_file()) {
            let root = ws.add(&dir, None)?;
            ws.root = root;
            return Ok(ws);
        }
        let mut manifests: Vec<PathBuf> = scan(&dir)
            .into_keys()
            .filter(|p| p.file_name().is_some_and(|n| n == "Cargo.toml"))
            .collect();
        manifests.sort_by_key(|p| (p.components().count(), p.clone()));
        let mut first_error = None;
        for manifest in manifests {
            // Members and anything nested in a package (fixtures, usually) are not separate.
            let nested = ws.packages.iter().any(|p| manifest.starts_with(&p.dir));
            if nested || ws.manifests.contains(&manifest) {
                continue;
            }
            if let Err(error) = ws.add(&dir, Some(&manifest)) {
                first_error.get_or_insert(error);
            }
        }
        if ws.packages.is_empty() {
            return Err(first_error.unwrap_or_else(|| {
                anyhow::anyhow!(
                    "no Cargo.toml in {} or in any folder below it",
                    dir.display()
                )
            }));
        }
        Ok(ws)
    }

    fn add(&mut self, dir: &Path, manifest: Option<&Path>) -> Result<PathBuf> {
        let mut command = MetadataCommand::new();
        // Without dependencies, cargo needs neither the network nor a lockfile.
        command.no_deps().current_dir(dir);
        if let Some(manifest) = manifest {
            command.manifest_path(manifest);
        }
        let metadata = command.exec().context("`cargo metadata` failed")?;
        let root = metadata.workspace_root.clone().into_std_path_buf();
        self.manifests.insert(root.join("Cargo.toml"));
        for package in &metadata.packages {
            let manifest = package.manifest_path.clone().into_std_path_buf();
            let index = self.packages.len();
            let is_lib = |kinds: &[TargetKind]| {
                kinds.iter().any(|k| {
                    matches!(
                        k,
                        TargetKind::Lib
                            | TargetKind::RLib
                            | TargetKind::DyLib
                            | TargetKind::CDyLib
                            | TargetKind::StaticLib
                            | TargetKind::ProcMacro
                    )
                })
            };
            let lib_name = package
                .targets
                .iter()
                .find(|t| is_lib(&t.kind))
                .map(|t| t.name.replace('-', "_"));
            let code_name = package.name.replace('-', "_");
            let mut crates = Vec::new();
            for target in &package.targets {
                let name = target.name.replace('-', "_");
                let has = |kind: TargetKind| target.kind.contains(&kind);
                let under = |group: &str| vec![code_name.clone(), group.into(), name.clone()];
                let (kind, path) = if is_lib(&target.kind) {
                    (CrateKind::Lib, vec![name])
                } else if has(TargetKind::Bin) {
                    // A binary often shares its package's library name.
                    let taken = lib_name.as_ref() == Some(&name);
                    (
                        CrateKind::Bin,
                        if taken { under("bin") } else { vec![name] },
                    )
                } else if has(TargetKind::Test) {
                    (CrateKind::Test, under("tests"))
                } else if has(TargetKind::Bench) {
                    (CrateKind::Bench, under("benches"))
                } else if has(TargetKind::Example) {
                    (CrateKind::Example, under("examples"))
                } else if has(TargetKind::CustomBuild) {
                    (
                        CrateKind::BuildScript,
                        vec![code_name.clone(), "build".into()],
                    )
                } else {
                    continue;
                };
                crates.push(Crate {
                    path,
                    kind,
                    root_file: normalize(target.src_path.as_std_path()),
                    edition: target.edition.to_string(),
                    package: index,
                });
            }
            // A file shared between targets belongs to the first one that reaches it.
            crates.sort_by_key(|c| c.kind as u8);
            self.crates.extend(crates);
            self.packages.push(Package {
                name: package.name.to_string(),
                dir: manifest.parent().unwrap_or(&root).to_path_buf(),
                dependencies: package
                    .dependencies
                    .iter()
                    .map(|d| {
                        let name = d.rename.as_ref().unwrap_or(&d.name);
                        (name.replace('-', "_"), d.name.clone())
                    })
                    .collect(),
                lib_name,
            });
            self.manifests.insert(manifest);
        }
        Ok(root)
    }

    /// For each package, which packages its code can reach through dependencies,
    /// including itself.
    pub fn reachable_packages(&self) -> Vec<HashSet<usize>> {
        let by_name: HashMap<&str, usize> = self
            .packages
            .iter()
            .enumerate()
            .map(|(i, p)| (p.name.as_str(), i))
            .collect();
        (0..self.packages.len())
            .map(|start| {
                let mut seen = HashSet::from([start]);
                let mut stack = vec![start];
                while let Some(at) = stack.pop() {
                    for name in self.packages[at].dependencies.values() {
                        if let Some(next) = by_name.get(name.as_str())
                            && seen.insert(*next)
                        {
                            stack.push(*next);
                        }
                    }
                }
                seen
            })
            .collect()
    }

    /// Path shown to the user: relative where possible, always with `/`.
    pub fn display_path(&self, path: &Path) -> String {
        let shown = path.strip_prefix(&self.root).unwrap_or(path);
        shown.to_string_lossy().replace('\\', "/")
    }

    /// Every source file and manifest in the workspace.
    pub fn scan(&self) -> BTreeMap<PathBuf, Stamp> {
        let mut dirs: Vec<&Path> = vec![&self.root];
        for package in &self.packages {
            if !dirs.iter().any(|d| package.dir.starts_with(d)) {
                dirs.push(&package.dir);
            }
        }
        let mut out = BTreeMap::new();
        for dir in dirs {
            out.extend(scan(dir));
        }
        for manifest in &self.manifests {
            if let Some(stamp) = stamp(manifest) {
                out.insert(manifest.clone(), stamp);
            }
        }
        out
    }
}

pub fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
    Some((meta.modified().ok(), meta.len()))
}

fn scan(dir: &Path) -> BTreeMap<PathBuf, Stamp> {
    WalkBuilder::new(dir)
        .require_git(false)
        .filter_entry(|entry| {
            // Build output that is not ignored. Cargo marks it with this file.
            entry.file_name() != "target" || !entry.path().join("CACHEDIR.TAG").exists()
        })
        .build()
        .filter_map(Result::ok)
        .filter(|entry| {
            let path = entry.path();
            path.extension().is_some_and(|e| e == "rs")
                || path.file_name().is_some_and(|n| n == "Cargo.toml")
        })
        .filter_map(|entry| {
            let meta = entry.metadata().ok().filter(|m| m.is_file())?;
            Some((entry.into_path(), (meta.modified().ok(), meta.len())))
        })
        .collect()
}

/// Resolves `.` and `..` without touching the disk.
pub fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// Names a path can start with that are never defined in the workspace.
pub fn is_std(name: &str) -> bool {
    static NAMES: std::sync::LazyLock<HashSet<&str>> =
        std::sync::LazyLock::new(|| ["std", "core", "alloc", "proc_macro", "test"].into());
    NAMES.contains(name)
}
