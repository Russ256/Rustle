//! Keeps the index in step with the files on disk.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Result;
use rayon::prelude::*;

use crate::{
    index::{FileRef, Index, Unlinked, for_each_child_file},
    parse,
    symbol::ParsedFile,
    workspace::{CrateKind, Stamp, Workspace, stamp},
};

struct Cached {
    stamp: Stamp,
    edition: String,
    parsed: Arc<ParsedFile>,
}

/// An indexed workspace. Every query first picks up changes made on disk.
pub struct Engine {
    dir: PathBuf,
    pub(crate) ws: Workspace,
    pub(crate) index: Index,
    cache: HashMap<PathBuf, Cached>,
    /// State of the disk that `index` was built from.
    seen: BTreeMap<PathBuf, Stamp>,
    /// Loaded files that the directory walk does not list, such as ignored generated code.
    extra: Vec<(PathBuf, Option<Stamp>)>,
    /// Set while a manifest on disk cannot be loaded.
    pub(crate) manifest_error: Option<String>,
}

impl Engine {
    /// Indexes the Cargo workspace that contains `dir`, or every one below it.
    pub fn open(dir: &Path) -> Result<Engine> {
        let ws = Workspace::load(dir)?;
        let seen = ws.scan();
        let mut engine = Engine {
            dir: dir.to_path_buf(),
            ws,
            index: Index::default(),
            cache: HashMap::new(),
            seen,
            extra: vec![],
            manifest_error: None,
        };
        engine.rebuild();
        Ok(engine)
    }

    pub fn workspace(&self) -> &Workspace {
        &self.ws
    }

    pub fn index(&self) -> &Index {
        &self.index
    }

    /// Re-indexes if anything changed. Returns whether it did.
    pub fn refresh(&mut self) -> bool {
        let now = self.ws.scan();
        if now == self.seen && self.extra.iter().all(|(path, old)| stamp(path) == *old) {
            return false;
        }
        let manifests = |files: &BTreeMap<PathBuf, Stamp>| -> Vec<(PathBuf, Stamp)> {
            files
                .iter()
                .filter(|(p, _)| p.extension().is_some_and(|e| e == "toml"))
                .map(|(p, s)| (p.clone(), *s))
                .collect()
        };
        // Cargo finds binaries, tests and examples by looking for files, so a file
        // appearing or disappearing can change the list of crates too.
        let files_moved = !now.keys().eq(self.seen.keys());
        if files_moved || self.manifest_error.is_some() || manifests(&now) != manifests(&self.seen)
        {
            match Workspace::load(&self.dir) {
                Ok(ws) => {
                    self.ws = ws;
                    self.manifest_error = None;
                }
                // Probably half-edited. Keep answering from the last good one.
                Err(error) => self.manifest_error = Some(format!("{error:#}")),
            }
            self.seen = self.ws.scan();
        } else {
            self.seen = now;
        }
        self.rebuild();
        true
    }

    fn rebuild(&mut self) {
        let mut wanted: HashMap<PathBuf, Arc<ParsedFile>> = HashMap::new();
        let mut missing: HashSet<PathBuf> = HashSet::new();
        for i in 0..self.ws.crates.len() {
            let krate = &self.ws.crates[i];
            let root = FileRef {
                path: krate.root_file.clone(),
                is_mod_rs: true,
            };
            let edition = krate.edition.clone();
            self.load_tree(vec![root], &edition, &mut wanted, &mut missing);
        }

        // Files under `src` that no `mod` leads to: included, generated or forgotten.
        let mut unlinked = Vec::new();
        for (p, package) in self.ws.packages.iter().enumerate() {
            let crate_index = (0..self.ws.crates.len())
                .filter(|i| self.ws.crates[*i].package == p)
                .min_by_key(|i| self.ws.crates[*i].kind as u8);
            let Some(crate_index) = crate_index else {
                continue;
            };
            if self.ws.crates[crate_index].kind == CrateKind::BuildScript {
                continue;
            }
            let src = package.dir.join("src");
            for path in self.seen.keys() {
                let is_source = path.extension().is_some_and(|e| e == "rs");
                if is_source && path.starts_with(&src) && !wanted.contains_key(path) {
                    unlinked.push(Unlinked {
                        path: path.clone(),
                        crate_index,
                    });
                }
            }
        }
        // Shallow files first, so that they claim the modules they declare.
        unlinked.sort_by_key(|u| (u.path.components().count(), u.path.clone()));
        for file in &unlinked {
            let is_mod_rs = file.path.file_name().is_some_and(|n| n == "mod.rs");
            let root = FileRef {
                path: file.path.clone(),
                is_mod_rs,
            };
            let edition = self.ws.crates[file.crate_index].edition.clone();
            self.load_tree(vec![root], &edition, &mut wanted, &mut missing);
        }

        self.cache.retain(|path, _| wanted.contains_key(path));
        self.extra = wanted
            .keys()
            .chain(&missing)
            .filter(|p| !self.seen.contains_key(*p))
            .map(|p| (p.clone(), stamp(p)))
            .collect();
        self.index = Index::build(&self.ws, &wanted, &unlinked);
    }

    /// Loads files and, level by level, everything their `mod` items lead to.
    fn load_tree(
        &mut self,
        mut level: Vec<FileRef>,
        edition: &str,
        wanted: &mut HashMap<PathBuf, Arc<ParsedFile>>,
        missing: &mut HashSet<PathBuf>,
    ) {
        while !level.is_empty() {
            let mut queued = HashSet::new();
            level.retain(|f| !wanted.contains_key(&f.path) && queued.insert(f.path.clone()));
            let loaded: Vec<(FileRef, Option<Cached>)> = level
                .into_par_iter()
                .map(|file| {
                    let cached = self.load(&file.path, edition);
                    (file, cached)
                })
                .collect();
            level = Vec::new();
            for (file, cached) in loaded {
                let Some(cached) = cached else {
                    missing.insert(file.path);
                    continue;
                };
                let seen = &self.seen;
                let mut exists = |path: &Path| {
                    let found = seen.contains_key(path) || path.is_file();
                    if !found {
                        missing.insert(path.to_path_buf());
                    }
                    found
                };
                for_each_child_file(&cached.parsed.scope, &file, &mut exists, &mut |child| {
                    level.push(child)
                });
                wanted.insert(file.path.clone(), Arc::clone(&cached.parsed));
                self.cache.insert(file.path, cached);
            }
        }
    }

    fn load(&self, path: &Path, edition: &str) -> Option<Cached> {
        let now = self.seen.get(path).copied().or_else(|| stamp(path))?;
        if let Some(old) = self.cache.get(path)
            && old.stamp == now
            && old.edition == edition
        {
            return Some(Cached {
                stamp: now,
                edition: old.edition.clone(),
                parsed: Arc::clone(&old.parsed),
            });
        }
        let text = std::fs::read_to_string(path).ok()?;
        let parsed = Arc::new(parse::parse_file(&text, edition));
        Some(Cached {
            stamp: now,
            edition: edition.to_string(),
            parsed,
        })
    }
}
