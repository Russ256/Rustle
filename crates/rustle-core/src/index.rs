//! Builds the module tree, gives every item its Rust path, and resolves names.
//!
//! Resolution covers what the source says directly: `mod`, `use` (including renames and
//! globs) and `impl` targets. It does not infer types or expand macros.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    symbol::*,
    words,
    workspace::{Crate, CrateKind, Workspace, is_std, normalize},
};

pub type SymId = usize;
pub type ModId = usize;
pub type ImplId = usize;
pub type FileId = usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    None,
    Impl(ImplId),
    Trait(SymId),
}

#[derive(Debug)]
pub struct Symbol {
    /// Module path (or the owning type's path) plus the name.
    pub path: String,
    pub item: Item,
    pub file: FileId,
    pub module: ModId,
    pub owner: Owner,
    /// Shortest path that other crates can use, when it is not `path`.
    pub public_path: Option<String>,
    pub words: words::SymbolWords,
}

#[derive(Debug)]
pub struct Impl {
    pub block: ImplBlock,
    pub file: FileId,
    pub module: ModId,
    /// Path of the type, or `module::Name` when it is not defined in the workspace.
    pub type_path: String,
    /// Path of the trait, when it is defined in the workspace.
    pub trait_path: Option<String>,
    pub items: Vec<SymId>,
}

#[derive(Debug)]
pub struct File {
    pub path: PathBuf,
    pub shown: String,
    pub module: ModId,
    pub edition: String,
    pub lines: usize,
    /// False when no `mod` item leads to it.
    pub linked: bool,
}

#[derive(Debug, Default)]
pub struct Module {
    pub path: String,
    pub root: ModId,
    pub parent: Option<ModId>,
    pub crate_index: usize,
    pub file: FileId,
    /// Set for `mod name { … }`.
    pub inline: Option<Span>,
    pub is_public: bool,
    pub is_test: bool,
    pub items: Vec<SymId>,
    pub impls: Vec<ImplId>,
    pub uses: Vec<UseEntry>,
    pub use_spans: Vec<Span>,
    pub children: Vec<(String, ModId)>,
    pub names: HashMap<String, Vec<Res>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Res {
    Mod(ModId),
    Sym(SymId),
    /// Defined outside the workspace.
    External,
}

/// What a path refers to, and how many trailing segments are left to look up on it.
#[derive(Debug, Default)]
pub struct Resolved {
    pub hits: Vec<Res>,
    pub rest: usize,
}

/// Names being looked up while a path is resolved.
#[derive(Default)]
struct Search<'a> {
    /// Lookups in progress, so that imports that lead back to themselves end.
    active: HashSet<(ModId, &'a str)>,
    /// Lookups known to find nothing, or only the modules given here. Without these, modules
    /// that glob-import each other would be searched once for every route between them.
    failed: HashMap<(ModId, &'a str), Vec<Res>>,
    /// `failed`, in the order found.
    failures: Vec<(ModId, &'a str)>,
}

#[derive(Debug, Default)]
pub struct Index {
    pub files: Vec<File>,
    pub modules: Vec<Module>,
    pub symbols: Vec<Symbol>,
    pub impls: Vec<Impl>,
    /// Root module of each entry in `Workspace::crates`, if its file could be read.
    pub crate_roots: Vec<Option<ModId>>,
    pub by_name: HashMap<String, Vec<SymId>>,
    pub by_path: HashMap<String, Vec<SymId>>,
    pub impls_by_type: HashMap<String, Vec<ImplId>>,
    pub file_ids: HashMap<PathBuf, FileId>,
    pub vocabulary: words::Vocabulary,
    /// Library crates by the name used in code.
    libs: HashMap<String, ModId>,
    /// Per package: names of its dependencies, and where they lead.
    extern_names: Vec<HashMap<String, Res>>,
    macros: HashMap<(ModId, String), Vec<SymId>>,
    /// Package of each crate.
    package_of: Vec<usize>,
}

/// A file as reached from a crate root.
#[derive(Debug, Clone)]
pub struct FileRef {
    pub path: PathBuf,
    /// Whether `mod x;` inside it looks next to it rather than in a folder named after it.
    pub is_mod_rs: bool,
}

/// Files that `decl` can load, given the directory its children live in.
/// Returns every existing one, since `cfg_attr(…, path = …)` can offer several.
pub fn module_files(
    decl: &ModDecl,
    file_dir: &Path,
    dir: &Path,
    nested: bool,
    exists: &mut dyn FnMut(&Path) -> bool,
) -> Vec<FileRef> {
    let mut out = Vec::new();
    for attr in &decl.path_attrs {
        let base = if nested { dir } else { file_dir };
        let path = normalize(&base.join(attr));
        if exists(&path) {
            out.push(FileRef {
                path,
                is_mod_rs: true,
            });
        }
    }
    if !decl.has_unconditional_path {
        let name = &decl.item.name;
        let flat = dir.join(format!("{name}.rs"));
        let folder = dir.join(name).join("mod.rs");
        if exists(&flat) {
            out.push(FileRef {
                path: flat,
                is_mod_rs: false,
            });
        } else if exists(&folder) {
            out.push(FileRef {
                path: folder,
                is_mod_rs: true,
            });
        }
    }
    out
}

/// Directory that `mod x;` looks in, for declarations at the top of `file`.
pub fn child_dir(file: &FileRef) -> PathBuf {
    let dir = file.path.parent().unwrap_or(Path::new(""));
    if file.is_mod_rs {
        dir.to_path_buf()
    } else {
        file.path.with_extension("")
    }
}

/// Directory for declarations inside the inline module `decl`.
pub fn inline_dir(decl: &ModDecl, file_dir: &Path, dir: &Path, nested: bool) -> PathBuf {
    match decl.path_attrs.first() {
        Some(attr) => normalize(&(if nested { dir } else { file_dir }).join(attr)),
        None => dir.join(&decl.item.name),
    }
}

/// Calls `f` with every file that `scope` loads through `mod x;`.
pub fn for_each_child_file(
    scope: &Scope,
    file: &FileRef,
    exists: &mut dyn FnMut(&Path) -> bool,
    f: &mut dyn FnMut(FileRef),
) {
    fn go(
        scope: &Scope,
        file_dir: &Path,
        dir: &Path,
        nested: bool,
        exists: &mut dyn FnMut(&Path) -> bool,
        f: &mut dyn FnMut(FileRef),
    ) {
        for decl in &scope.mods {
            match &decl.inline {
                Some(inner) => {
                    let dir = inline_dir(decl, file_dir, dir, nested);
                    go(inner, file_dir, &dir, true, exists, f);
                }
                None => module_files(decl, file_dir, dir, nested, exists)
                    .into_iter()
                    .for_each(&mut *f),
            }
        }
    }
    let file_dir = file.path.parent().unwrap_or(Path::new(""));
    go(scope, file_dir, &child_dir(file), false, exists, f);
}

fn only_modules(hits: &[Res]) -> bool {
    hits.iter().all(|r| matches!(r, Res::Mod(_)))
}

pub struct Unlinked {
    pub path: PathBuf,
    pub crate_index: usize,
}

struct Builder<'a> {
    index: Index,
    ws: &'a Workspace,
    parsed: &'a HashMap<PathBuf, Arc<ParsedFile>>,
}

/// Where a scope sits while the module tree is being built.
struct Place<'a> {
    file: FileId,
    file_dir: &'a Path,
    dir: &'a Path,
    nested: bool,
    is_test: bool,
    cfg: Vec<String>,
}

impl Index {
    /// Builds the index from files that have already been parsed.
    pub fn build(
        ws: &Workspace,
        parsed: &HashMap<PathBuf, Arc<ParsedFile>>,
        unlinked: &[Unlinked],
    ) -> Index {
        let mut b = Builder {
            index: Index::default(),
            ws,
            parsed,
        };
        for (i, krate) in ws.crates.iter().enumerate() {
            let root = b.add_root(i, krate);
            b.index.crate_roots.push(root);
        }
        for file in unlinked {
            b.add_unlinked(file);
        }
        b.link_names();
        b.add_impls();
        let mut index = b.index;
        for (id, symbol) in index.symbols.iter().enumerate() {
            index
                .by_name
                .entry(symbol.item.name.clone())
                .or_default()
                .push(id);
            index
                .by_path
                .entry(symbol.path.clone())
                .or_default()
                .push(id);
        }
        for (id, block) in index.impls.iter().enumerate() {
            index
                .impls_by_type
                .entry(block.type_path.clone())
                .or_default()
                .push(id);
        }
        index.find_public_paths(ws);
        let mut vocabulary = words::Vocabulary::default();
        for symbol in &mut index.symbols {
            symbol.words = vocabulary.add(&symbol.path, &symbol.item);
        }
        index.vocabulary = vocabulary;
        index
    }

    pub fn is_method(&self, id: SymId) -> bool {
        self.symbols[id].owner != Owner::None
    }

    /// The impl's trait as written, for items in trait impls.
    pub fn trait_text(&self, id: SymId) -> Option<&str> {
        match self.symbols[id].owner {
            Owner::Impl(i) => self.impls[i].block.trait_text.as_deref(),
            _ => None,
        }
    }

    /// Path of the type or trait an associated item belongs to.
    pub fn owner_path(&self, id: SymId) -> Option<&str> {
        match self.symbols[id].owner {
            Owner::None => None,
            Owner::Impl(i) => Some(&self.impls[i].type_path),
            Owner::Trait(t) => Some(&self.symbols[t].path),
        }
    }

    /// The identifier shown to the model, which `get_symbols` accepts back.
    pub fn display(&self, id: SymId) -> String {
        match (self.trait_text(id), self.owner_path(id)) {
            (Some(tr), Some(ty)) => format!("<{ty} as {tr}>::{}", self.symbols[id].item.name),
            _ => self.symbols[id].path.clone(),
        }
    }

    pub fn crate_kind(&self, ws: &Workspace, module: ModId) -> CrateKind {
        ws.crates[self.modules[module].crate_index].kind
    }

    pub fn is_test(&self, ws: &Workspace, id: SymId) -> bool {
        let symbol = &self.symbols[id];
        symbol.item.is_test
            || matches!(
                self.crate_kind(ws, symbol.module),
                CrateKind::Test | CrateKind::Bench
            )
    }

    /// Innermost module containing `offset`.
    pub fn module_at(&self, file: FileId, offset: usize) -> ModId {
        let mut at = self.files[file].module;
        'down: loop {
            for (_, child) in &self.modules[at].children {
                let m = &self.modules[*child];
                if m.file == file && m.inline.is_some_and(|s| s.contains(offset)) {
                    at = *child;
                    continue 'down;
                }
            }
            return at;
        }
    }

    /// Looks up a `::`-separated path as if written in `module`. An empty first segment is a
    /// leading `::`.
    pub fn resolve(&self, module: ModId, path: &[String]) -> Resolved {
        self.resolve_inner(module, path, &mut Search::default())
    }

    fn resolve_inner<'a>(
        &'a self,
        module: ModId,
        path: &'a [String],
        search: &mut Search<'a>,
    ) -> Resolved {
        let Some(first) = path.first() else {
            return Resolved {
                hits: vec![Res::Mod(module)],
                rest: 0,
            };
        };
        let mut used = 1;
        let mut hits = match first.as_str() {
            "" => {
                used = 2;
                path.get(1)
                    .map(|n| self.extern_crate(module, n))
                    .unwrap_or_default()
            }
            "crate" | "$crate" => vec![Res::Mod(self.modules[module].root)],
            "self" => vec![Res::Mod(module)],
            "super" => self.modules[module]
                .parent
                .map(Res::Mod)
                .into_iter()
                .collect(),
            name => {
                let local = self.lookup(module, name, search);
                if local.is_empty() {
                    self.extern_crate(module, name)
                } else {
                    local
                }
            }
        };
        while used < path.len() {
            if hits.contains(&Res::External) {
                return Resolved {
                    hits: vec![Res::External],
                    rest: 0,
                };
            }
            let mods: Vec<ModId> = hits
                .iter()
                .filter_map(|h| if let Res::Mod(m) = h { Some(*m) } else { None })
                .collect();
            if mods.is_empty() {
                break;
            }
            let name = path[used].as_str();
            let next: Vec<Res> = if name == "super" {
                mods.iter()
                    .filter_map(|m| self.modules[*m].parent)
                    .map(Res::Mod)
                    .collect()
            } else {
                mods.iter()
                    .flat_map(|m| self.lookup(*m, name, search))
                    .collect()
            };
            // `a::b` where `a` names both a module and a type.
            if next.is_empty() && hits.iter().any(|h| matches!(h, Res::Sym(_))) {
                break;
            }
            hits = next;
            used += 1;
            if hits.is_empty() {
                return Resolved::default();
            }
        }
        // Keep whatever can own the remaining segments.
        if used < path.len() {
            hits.retain(|h| matches!(h, Res::Sym(_)));
        }
        Resolved {
            hits,
            rest: path.len().saturating_sub(used),
        }
    }

    fn lookup<'a>(&'a self, module: ModId, name: &'a str, search: &mut Search<'a>) -> Vec<Res> {
        if let Some(modules) = search.failed.get(&(module, name)) {
            return modules.clone();
        }
        if !search.active.insert((module, name)) {
            // In `mod foo; use foo::foo;`, finding `foo` leads back here for the module.
            let own = self.modules[module].names.get(name);
            return own.cloned().unwrap_or_default();
        }
        let failures = search.failures.len();
        let m = &self.modules[module];
        let mut out = m.names.get(name).cloned().unwrap_or_default();
        for entry in m.uses.iter().filter(|u| !u.glob && u.alias == name) {
            let found = self.resolve_inner(module, &entry.path, search);
            if found.rest == 0 {
                out.extend(found.hits);
            }
        }
        // A module does not hide a function that a glob import brings in.
        if only_modules(&out) {
            for entry in m.uses.iter().filter(|u| u.glob) {
                let found = self.resolve_inner(module, &entry.path, search);
                let mut imported = Vec::new();
                for hit in found.hits {
                    if let Res::Mod(target) = hit
                        && found.rest == 0
                    {
                        imported.extend(self.lookup(target, name, search));
                    }
                }
                // But it does hide other modules.
                if !out.is_empty() {
                    imported.retain(|r| !matches!(r, Res::Mod(_)));
                }
                out.extend(imported);
                if !only_modules(&out) {
                    break;
                }
            }
        }
        out.dedup();
        search.active.remove(&(module, name));
        if only_modules(&out) {
            search.failed.insert((module, name), out.clone());
            search.failures.push((module, name));
        } else {
            // Anything that failed meanwhile may have done so only by leading back here.
            for failure in search.failures.drain(failures..) {
                search.failed.remove(&failure);
            }
        }
        out
    }

    /// Path of the type that `id` stands for, seeing through `type A = B`.
    pub fn follow_alias(&self, mut id: SymId) -> String {
        for _ in 0..8 {
            let symbol = &self.symbols[id];
            let Some(target) = &symbol.item.alias_of else {
                break;
            };
            let found = self.resolve(symbol.module, target);
            let next = found.hits.iter().find_map(|h| match h {
                Res::Sym(next) if found.rest == 0 && *next != id => Some(*next),
                _ => None,
            });
            match next {
                Some(next) => id = next,
                None => break,
            }
        }
        self.symbols[id].path.clone()
    }

    fn extern_crate(&self, module: ModId, name: &str) -> Vec<Res> {
        if is_std(name) {
            return vec![Res::External];
        }
        let package = self.package_of.get(self.modules[module].crate_index);
        package
            .and_then(|p| self.extern_names[*p].get(name))
            .copied()
            .into_iter()
            .collect()
    }

    pub fn lib_root(&self, name: &str) -> Option<ModId> {
        self.libs.get(name).copied()
    }

    /// Macros called `name` that code in `module`'s crate can see by textual scope.
    pub fn macros_in_crate(&self, module: ModId, name: &str) -> &[SymId] {
        let key = (self.modules[module].root, name.to_string());
        self.macros.get(&key).map_or(&[], Vec::as_slice)
    }

    /// Walks each library from its root to find the shortest path to every public item.
    fn find_public_paths(&mut self, ws: &Workspace) {
        let mut found: HashMap<SymId, String> = HashMap::new();
        for (i, krate) in ws.crates.iter().enumerate() {
            let (CrateKind::Lib, Some(root)) = (krate.kind, self.crate_roots[i]) else {
                continue;
            };
            let mut visited = HashSet::from([root]);
            let mut queue = VecDeque::from([(root, self.modules[root].path.clone())]);
            while let Some((module, prefix)) = queue.pop_front() {
                let mut names: Vec<(String, Res)> = Vec::new();
                self.public_names(module, &mut names, &mut HashSet::new());
                for (name, res) in names {
                    match res {
                        Res::Sym(id) if self.symbols[id].item.kind != Kind::Mod => {
                            // A crate's own path beats one through a facade crate.
                            let own = self.modules[self.symbols[id].module].root == root;
                            let path = format!("{prefix}::{name}");
                            if own {
                                let entry = found.entry(id).or_insert_with(|| path.clone());
                                if !entry.starts_with(&format!("{}::", self.modules[root].path)) {
                                    *entry = path;
                                }
                            } else {
                                found.entry(id).or_insert(path);
                            }
                        }
                        Res::Mod(m) if visited.insert(m) => {
                            queue.push_back((m, format!("{prefix}::{name}")));
                        }
                        _ => {}
                    }
                }
            }
        }
        for (id, path) in found {
            // An exported macro is always at the crate root, whatever module it is written in.
            if self.symbols[id].item.macro_export {
                continue;
            }
            if self.symbols[id].path != path {
                self.symbols[id].public_path = Some(path);
            }
        }
    }

    fn public_names(&self, module: ModId, out: &mut Vec<(String, Res)>, seen: &mut HashSet<ModId>) {
        if !seen.insert(module) {
            return;
        }
        let m = &self.modules[module];
        for id in &m.items {
            let item = &self.symbols[*id].item;
            if item.vis == Vis::Public {
                out.push((item.name.clone(), Res::Sym(*id)));
            }
        }
        for (name, child) in &m.children {
            if self.modules[*child].is_public {
                out.push((name.clone(), Res::Mod(*child)));
            }
        }
        for entry in m.uses.iter().filter(|u| u.vis == Vis::Public) {
            let found = self.resolve(module, &entry.path);
            if found.rest > 0 {
                continue;
            }
            for hit in found.hits {
                match hit {
                    Res::Mod(target) if entry.glob => self.public_names(target, out, seen),
                    _ if !entry.glob => out.push((entry.alias.clone(), hit)),
                    _ => {}
                }
            }
        }
    }
}

impl Builder<'_> {
    fn add_root(&mut self, crate_index: usize, krate: &Crate) -> Option<ModId> {
        let file = FileRef {
            path: krate.root_file.clone(),
            is_mod_rs: true,
        };
        let is_test = matches!(krate.kind, CrateKind::Test | CrateKind::Bench);
        self.add_file(
            &file,
            krate.path.join("::"),
            None,
            crate_index,
            true,
            is_test,
            vec![],
        )
    }

    fn add_unlinked(&mut self, file: &Unlinked) {
        let krate = &self.ws.crates[file.crate_index];
        let src = self.ws.packages[krate.package].dir.join("src");
        let mut path = krate.path.clone();
        let relative = file
            .path
            .strip_prefix(&src)
            .unwrap_or(&file.path)
            .with_extension("");
        path.extend(relative.iter().map(|p| p.to_string_lossy().into_owned()));
        let is_mod_rs = path.last().is_some_and(|p| p == "mod");
        if is_mod_rs {
            path.pop();
        }
        let reference = FileRef {
            path: file.path.clone(),
            is_mod_rs,
        };
        let id = self.add_file(
            &reference,
            path.join("::"),
            None,
            file.crate_index,
            true,
            false,
            vec![],
        );
        if let Some(id) = id {
            let file = self.index.modules[id].file;
            self.index.files[file].linked = false;
            // `crate::` in it still means the crate.
            if let Some(Some(root)) = self
                .index
                .crate_roots
                .get(self.index.modules[id].crate_index)
            {
                self.index.modules[id].root = *root;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn add_file(
        &mut self,
        file: &FileRef,
        path: String,
        parent: Option<ModId>,
        crate_index: usize,
        is_public: bool,
        is_test: bool,
        mut cfg: Vec<String>,
    ) -> Option<ModId> {
        // Reached a second time, from another target or another `mod`.
        if let Some(id) = self.index.file_ids.get(&file.path) {
            return Some(self.index.files[*id].module);
        }
        let parsed = Arc::clone(self.parsed.get(&file.path)?);
        let file_id = self.index.files.len();
        let module = self.index.modules.len();
        self.index.file_ids.insert(file.path.clone(), file_id);
        self.index.files.push(File {
            path: file.path.clone(),
            shown: self.ws.display_path(&file.path),
            module,
            edition: self.ws.crates[crate_index].edition.clone(),
            lines: parsed.lines,
            linked: true,
        });
        self.index.modules.push(Module {
            path,
            root: parent.map_or(module, |p| self.index.modules[p].root),
            parent,
            crate_index,
            file: file_id,
            is_public,
            is_test: is_test || parsed.is_test,
            ..Module::default()
        });
        cfg.extend(parsed.cfg.iter().cloned());
        let place = Place {
            file: file_id,
            file_dir: file.path.parent().unwrap_or(Path::new("")),
            dir: &child_dir(file),
            nested: false,
            is_test: is_test || parsed.is_test,
            cfg,
        };
        self.fill(module, &parsed.scope, &place);
        Some(module)
    }

    fn fill(&mut self, module: ModId, scope: &Scope, place: &Place<'_>) {
        self.index.modules[module].uses = scope.uses.clone();
        self.index.modules[module].use_spans = scope.use_spans.clone();
        for item in &scope.items {
            self.add_item(module, item, place);
        }
        for block in &scope.impls {
            let mut block = block.clone();
            block.is_test |= place.is_test;
            block.cfg.splice(0..0, place.cfg.iter().cloned());
            for item in &mut block.items {
                item.is_test |= place.is_test;
                item.cfg.splice(0..0, place.cfg.iter().cloned());
            }
            let id = self.index.impls.len();
            self.index.modules[module].impls.push(id);
            self.index.impls.push(Impl {
                block,
                file: place.file,
                module,
                type_path: String::new(),
                trait_path: None,
                items: vec![],
            });
        }
        for decl in &scope.mods {
            self.add_module(module, decl, place);
        }
    }

    fn add_module(&mut self, parent: ModId, decl: &ModDecl, place: &Place<'_>) {
        let mut doc = decl.item.doc.clone();
        let path = format!("{}::{}", self.index.modules[parent].path, decl.item.name);
        let crate_index = self.index.modules[parent].crate_index;
        let is_public = decl.item.vis == Vis::Public;
        let is_test = place.is_test || decl.item.is_test;
        let mut cfg = place.cfg.clone();
        cfg.extend(decl.item.cfg.iter().cloned());
        match &decl.inline {
            Some(inner) => {
                push_doc(&mut doc, &inner.doc);
                let module = self.index.modules.len();
                self.index.modules.push(Module {
                    path,
                    root: self.index.modules[parent].root,
                    parent: Some(parent),
                    crate_index,
                    file: place.file,
                    inline: Some(inner.span),
                    is_public,
                    is_test,
                    ..Module::default()
                });
                let dir = inline_dir(decl, place.file_dir, place.dir, place.nested);
                let place = Place {
                    file: place.file,
                    file_dir: place.file_dir,
                    dir: &dir,
                    nested: true,
                    is_test,
                    cfg,
                };
                self.fill(module, inner, &place);
                self.index.modules[parent]
                    .children
                    .push((decl.item.name.clone(), module));
            }
            None => {
                let parsed = self.parsed;
                let mut exists = |p: &Path| parsed.contains_key(p);
                let files =
                    module_files(decl, place.file_dir, place.dir, place.nested, &mut exists);
                for file in files {
                    if doc.is_empty() {
                        push_doc(&mut doc, &self.parsed[&file.path].scope.doc);
                    }
                    let id = self.add_file(
                        &file,
                        path.clone(),
                        Some(parent),
                        crate_index,
                        is_public,
                        is_test,
                        cfg.clone(),
                    );
                    if let Some(id) = id {
                        self.index.modules[parent]
                            .children
                            .push((decl.item.name.clone(), id));
                    }
                }
            }
        }
        let mut item = decl.item.clone();
        item.doc = doc;
        self.add_item(parent, &item, place);
    }

    fn add_item(&mut self, module: ModId, item: &Item, place: &Place<'_>) -> SymId {
        // `#[macro_export]` puts a macro at the crate root.
        let home = if item.macro_export && item.kind == Kind::Macro {
            self.index.modules[module].root
        } else {
            module
        };
        let path = format!("{}::{}", self.index.modules[home].path, item.name);
        let id = self.push_symbol(path, item, module, Owner::None, place.is_test, &place.cfg);
        self.index.modules[module].items.push(id);
        for assoc in &item.assoc {
            let path = format!("{}::{}", self.index.symbols[id].path, assoc.name);
            self.push_symbol(
                path,
                assoc,
                module,
                Owner::Trait(id),
                place.is_test,
                &place.cfg,
            );
        }
        id
    }

    fn push_symbol(
        &mut self,
        path: String,
        item: &Item,
        module: ModId,
        owner: Owner,
        is_test: bool,
        cfg: &[String],
    ) -> SymId {
        let id = self.index.symbols.len();
        let mut item = item.clone();
        item.is_test |= is_test;
        item.cfg.splice(0..0, cfg.iter().cloned());
        self.index.symbols.push(Symbol {
            path,
            item,
            file: self.index.modules[module].file,
            module,
            owner,
            public_path: None,
            words: words::SymbolWords::default(),
        });
        id
    }

    fn link_names(&mut self) {
        let index = &mut self.index;
        for id in 0..index.modules.len() {
            let mut names: HashMap<String, Vec<Res>> = HashMap::new();
            for item in &index.modules[id].items {
                let symbol = &index.symbols[*item];
                // Modules are listed through `children`, which can be entered.
                if symbol.item.kind != Kind::Mod {
                    names
                        .entry(symbol.item.name.clone())
                        .or_default()
                        .push(Res::Sym(*item));
                }
            }
            for (name, child) in &index.modules[id].children {
                names
                    .entry(name.clone())
                    .or_default()
                    .push(Res::Mod(*child));
            }
            index.modules[id].names = names;
        }
        for id in 0..index.symbols.len() {
            let symbol = &index.symbols[id];
            if symbol.item.kind != Kind::Macro {
                continue;
            }
            let (root, name) = (index.modules[symbol.module].root, symbol.item.name.clone());
            if symbol.item.macro_export && symbol.module != root {
                let entry = index.modules[root].names.entry(name.clone()).or_default();
                entry.push(Res::Sym(id));
            }
            index.macros.entry((root, name)).or_default().push(id);
        }
        for (i, krate) in self.ws.crates.iter().enumerate() {
            index.package_of.push(krate.package);
            if let (CrateKind::Lib, Some(root)) = (krate.kind, index.crate_roots[i]) {
                index.libs.entry(krate.path.join("::")).or_insert(root);
            }
        }
        for package in &self.ws.packages {
            let mut names: HashMap<String, Res> = HashMap::new();
            for (name, real) in &package.dependencies {
                let lib = self
                    .ws
                    .packages
                    .iter()
                    .find(|p| p.name == *real)
                    .and_then(|p| p.lib_name.as_ref())
                    .and_then(|lib| index.libs.get(lib));
                // A dependency whose library is renamed is still found by its own name.
                names.insert(name.clone(), lib.map_or(Res::External, |m| Res::Mod(*m)));
            }
            // Binaries and tests use their package's library by name.
            if let Some(lib) = &package.lib_name
                && let Some(root) = index.libs.get(lib)
            {
                names.insert(lib.clone(), Res::Mod(*root));
            }
            for (name, root) in &index.libs {
                names.entry(name.clone()).or_insert(Res::Mod(*root));
            }
            index.extern_names.push(names);
        }
    }

    fn add_impls(&mut self) {
        let resolved: Vec<(String, Option<String>)> = self
            .index
            .impls
            .iter()
            .map(|i| {
                let ty = i
                    .block
                    .self_path
                    .as_ref()
                    .and_then(|p| self.find_type(i.module, p))
                    .unwrap_or_else(|| {
                        let name = i.block.self_path.as_ref().and_then(|p| p.last());
                        let name = name.unwrap_or(&i.block.self_text);
                        format!("{}::{name}", self.index.modules[i.module].path)
                    });
                let tr = i
                    .block
                    .trait_path
                    .as_ref()
                    .and_then(|p| self.find_type(i.module, p));
                (ty, tr)
            })
            .collect();
        for (id, (type_path, trait_path)) in resolved.into_iter().enumerate() {
            let module = self.index.impls[id].module;
            let items = std::mem::take(&mut self.index.impls[id].block.items);
            let is_trait_impl = self.index.impls[id].block.trait_text.is_some();
            for mut item in items {
                let path = format!("{type_path}::{}", item.name);
                if is_trait_impl {
                    item.vis = Vis::Public;
                }
                let sym = self.push_symbol(path, &item, module, Owner::Impl(id), false, &[]);
                self.index.impls[id].items.push(sym);
            }
            self.index.impls[id].type_path = type_path;
            self.index.impls[id].trait_path = trait_path;
        }
    }

    fn find_type(&self, module: ModId, path: &[String]) -> Option<String> {
        let found = self.index.resolve(module, path);
        if found.rest > 0 {
            return None;
        }
        found.hits.iter().find_map(|hit| match hit {
            Res::Sym(id) if self.index.symbols[*id].item.kind.is_type() => {
                Some(self.index.symbols[*id].path.clone())
            }
            _ => None,
        })
    }
}

fn push_doc(doc: &mut String, more: &str) {
    if !doc.is_empty() && !more.is_empty() {
        doc.push('\n');
    }
    doc.push_str(more);
}
