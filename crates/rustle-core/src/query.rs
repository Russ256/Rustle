//! `search`, `get` and `outline`, rendered as compact text.

use std::{
    collections::{HashMap, HashSet},
    fmt::Write,
    path::Path,
};

use crate::{
    engine::Engine,
    index::{FileId, Impl, ImplId, ModId, Owner, SymId},
    lookup::Found,
    symbol::*,
    words::Query,
    workspace::CrateKind,
};

/// Items longer than this are cut, with directions for reading the rest.
const MAX_ITEM_BYTES: usize = 24_000;
/// Total size of one answer. Clients reject or truncate much larger ones.
const MAX_ANSWER_BYTES: usize = 60_000;
const MAX_IMPLEMENTORS: usize = 40;
const MAX_SIGNATURE_CHARS: usize = 300;
/// A search shows the source of its one clear match, unless the source is longer than this.
const MAX_SEARCH_SOURCE_BYTES: usize = 4_000;

#[derive(Debug, Clone, Default)]
pub struct SearchOptions {
    pub kinds: Vec<Kind>,
    pub within: Option<String>,
    pub include_tests: bool,
    pub limit: usize,
}

/// How much of a signature to show.
#[derive(Clone, Copy)]
enum Detail {
    Full,
    /// Without the bounds after `where`.
    Brief,
}

impl Engine {
    /// Answers several questions of one sort in one text, each under its own heading. Stops
    /// adding answers once the text is as long as clients accept.
    pub fn each(&self, questions: &[String], answer: impl Fn(&str) -> String) -> String {
        match questions {
            [] => return self.finish("The list is empty. Name at least one item.\n".into()),
            [only] => return answer(only),
            _ => {}
        }
        let warning = self.warning();
        let mut out = String::new();
        for question in questions {
            let text = answer(question);
            let text = text.strip_suffix(&warning).unwrap_or(&text);
            if !out.is_empty() {
                out.push('\n');
                if out.len() + text.len() > MAX_ANSWER_BYTES {
                    let _ = writeln!(
                        out,
                        "## {question}\nLeft out, answer too long. Ask for it separately."
                    );
                    continue;
                }
            }
            let _ = write!(out, "## {question}\n{text}");
        }
        out + &warning
    }

    pub fn search(&self, query: &str, options: &SearchOptions) -> String {
        let index = &self.index;
        // `tokio::sync::Mutex` searches for `Mutex` under `tokio::sync`.
        let (scope, words) = match query.trim().rsplit_once("::") {
            Some((scope, name)) if !name.trim().is_empty() && !query.trim().contains(' ') => {
                (Some(scope.trim_start_matches("crate::")), name)
            }
            _ => (None, query),
        };
        let parsed = Query::new(&index.vocabulary, words);
        let within = options
            .within
            .as_deref()
            .map(str::trim)
            .filter(|w| !w.is_empty());
        let mut outside = 0;
        let mut tests = 0;
        let mut hits: Vec<(f32, bool, SymId)> = Vec::new();
        for (id, symbol) in index.symbols.iter().enumerate() {
            if !options.kinds.is_empty() && !options.kinds.contains(&symbol.item.kind) {
                continue;
            }
            let Some(score) = parsed.score(&symbol.words, &symbol.item) else {
                continue;
            };
            if scope.is_some_and(|s| !s.is_empty() && !self.is_within(id, s)) {
                continue;
            }
            if within.is_some_and(|w| !self.is_within(id, w)) {
                outside += usize::from(score.complete);
                continue;
            }
            let is_test = index.is_test(&self.ws, id);
            if is_test && !options.include_tests {
                tests += usize::from(score.complete);
                continue;
            }
            let mut value = score.score;
            if is_test {
                value -= 40.0;
            }
            if index.trait_text(id).is_some() {
                value -= 8.0;
            }
            if index.crate_kind(&self.ws, symbol.module) == CrateKind::Example {
                value -= 15.0;
            }
            hits.push((value, score.complete, id));
        }
        let mut out = String::new();
        let any_complete = hits.iter().any(|h| h.1);
        if any_complete {
            hits.retain(|h| h.1);
        }
        hits.sort_by(|a, b| {
            b.0.total_cmp(&a.0).then_with(|| {
                let key = |id: SymId| (index.symbols[id].path.len(), &index.symbols[id].path);
                key(a.2).cmp(&key(b.2))
            })
        });
        if hits.is_empty() {
            let _ = writeln!(out, "No symbols match \"{query}\".");
        } else if !any_complete {
            let _ = writeln!(out, "No symbol matches every word of \"{query}\". Closest:");
        }
        let limit = options.limit.max(1);
        let mut ids: Vec<SymId> = hits.iter().map(|h| h.2).collect();
        let clear = any_complete
            .then(|| self.clear_match(words, &parsed, &ids))
            .flatten();
        if let Some(at) = clear {
            ids[..=at].rotate_right(1);
        }
        for (i, id) in ids.iter().take(limit).enumerate() {
            if i > 0 || clear.is_none() || !self.write_short_source(&mut out, *id) {
                self.write_hit(&mut out, *id);
            }
        }
        if hits.len() > limit {
            let more = hits.len() - limit;
            let _ = writeln!(
                out,
                "{more} more; narrow with `within` or `kind`, or raise `limit`."
            );
        }
        if hits.len() < limit {
            if tests > 0 {
                let _ = writeln!(
                    out,
                    "{tests} more in tests; set `include_tests` to see them."
                );
            }
            if outside > 0 {
                let _ = writeln!(out, "{outside} more outside `{}`.", within.unwrap_or(""));
            }
        }
        self.finish(out)
    }

    /// The position of the one match that is surely meant: the only one, or the only one with
    /// exactly the name searched for. `KEEP_ALIVE` prefers that spelling to `keepalive`. Modules
    /// have no source to show, so they don't count.
    fn clear_match(&self, name: &str, query: &Query, hits: &[SymId]) -> Option<usize> {
        if hits.len() == 1 {
            return Some(0);
        }
        let symbols = &self.index.symbols;
        let only = |matches: &dyn Fn(SymId) -> bool| {
            let mut found = (0..hits.len())
                .filter(|i| symbols[hits[*i]].item.kind != Kind::Mod && matches(hits[*i]));
            (found.next(), found.next().is_some())
        };
        let (mut first, mut several) = only(&|id| symbols[id].item.name == name.trim());
        if first.is_none() {
            (first, several) = only(&|id| query.is_name(&symbols[id].words));
        }
        first.filter(|_| !several)
    }

    /// Writes the item's source, as `get` does. Writes nothing and returns false if the source is
    /// long or can't be read, or if the item is a module.
    fn write_short_source(&self, out: &mut String, id: SymId) -> bool {
        let item = &self.index.symbols[id].item;
        if item.kind == Kind::Mod || item.span.end - item.span.start > MAX_SEARCH_SOURCE_BYTES {
            return false;
        }
        let mut source = String::new();
        if !self.write_source(&mut source, id, &mut HashMap::new()) {
            return false;
        }
        out.push_str(&source);
        out.push('\n');
        true
    }

    fn is_within(&self, id: SymId, within: &str) -> bool {
        let symbol = &self.index.symbols[id];
        let normal = within.replace('\\', "/");
        let folder = normal.trim_start_matches("./").trim_end_matches('/');
        let shown = &self.index.files[symbol.file].shown;
        // `crate`, `.` and `./` put no limit on where to look.
        if matches!(folder, "" | "." | "crate") {
            return true;
        }
        if shown
            .strip_prefix(folder)
            .is_some_and(|r| r.is_empty() || r.starts_with('/'))
            || *shown == self.ws.display_path(Path::new(within))
        {
            return true;
        }
        if normal.contains('/') || normal.ends_with(".rs") {
            return false;
        }
        let wanted: Vec<&str> = within.split("::").filter(|s| *s != "crate").collect();
        let contains = |path: &str| {
            let parts: Vec<&str> = path.split("::").collect();
            // The item itself is not "within" its own path.
            parts[..parts.len() - 1]
                .windows(wanted.len().max(1))
                .any(|w| w == wanted)
        };
        contains(&symbol.path)
            || symbol.public_path.as_deref().is_some_and(contains)
            || contains(&format!("{}::_", self.index.modules[symbol.module].path))
    }

    fn write_hit(&self, out: &mut String, id: SymId) {
        let symbol = &self.index.symbols[id];
        let _ = writeln!(
            out,
            "{} {}  {}{}",
            symbol.item.kind,
            self.index.display(id),
            self.location(id),
            self.note(id)
        );
        let _ = writeln!(out, "    {}", clip(&symbol.item.signature));
    }

    fn location(&self, id: SymId) -> String {
        let symbol = &self.index.symbols[id];
        format!(
            "{}:{}",
            self.index.files[symbol.file].shown, symbol.item.line
        )
    }

    /// Facts about an item that its source alone does not show.
    fn note(&self, id: SymId) -> String {
        let symbol = &self.index.symbols[id];
        let mut notes = Vec::new();
        if let Some(path) = &symbol.public_path {
            notes.push(format!("exported as {path}"));
        }
        if !symbol.item.cfg.is_empty() {
            notes.push(format!("cfg({})", symbol.item.cfg.join(", ")));
        }
        if let Some(name) = &symbol.item.via_macro {
            notes.push(format!("inside {name}!"));
        }
        if !self.index.files[symbol.file].linked {
            notes.push("file not reached by any `mod`".into());
        }
        if notes.is_empty() {
            String::new()
        } else {
            format!("  [{}]", notes.join("; "))
        }
    }

    pub fn get(&self, symbols: &[String]) -> String {
        let mut out = String::new();
        let mut texts = HashMap::new();
        for query in symbols {
            if !out.is_empty() {
                out.push('\n');
            }
            if out.len() >= MAX_ANSWER_BYTES {
                let _ = writeln!(
                    out,
                    "// {query}: left out, answer too long. Ask for it separately."
                );
                continue;
            }
            match self.find(query) {
                Found::Symbols(ids) => {
                    let several = ids.len() > 1;
                    if several {
                        let _ = writeln!(out, "// {} definitions of {query}", ids.len());
                    }
                    let is_module = self.index.symbols[ids[0]].item.kind == Kind::Mod;
                    for id in ids {
                        self.write_source(&mut out, id, &mut texts);
                    }
                    if !is_module {
                        self.write_module_note(&mut out, query);
                    }
                }
                Found::Member(id, member) => {
                    let what = &self.index.symbols[id].item.members[member];
                    let kind = if what.is_variant { "variant" } else { "field" };
                    let _ = writeln!(
                        out,
                        "// `{}` is a {kind}, line {}, of:",
                        what.name, what.line
                    );
                    self.write_source(&mut out, id, &mut texts);
                }
                Found::Module(module) => {
                    let m = &self.index.modules[module];
                    let _ = writeln!(
                        out,
                        "// {} is a module in {}. Use outline(\"{0}\") to see what it holds.",
                        m.path, self.index.files[m.file].shown
                    );
                }
                Found::Ambiguous(ids) => {
                    self.write_candidates(&mut out, query, &ids);
                    self.write_module_note(&mut out, query);
                }
                Found::Nothing(ids) => self.write_nothing(&mut out, query, &ids),
            }
        }
        if symbols.is_empty() {
            out.push_str("Pass at least one symbol path.\n");
        }
        self.finish(out)
    }

    /// Says so when `query`, which was taken to mean an item, is a module's name too.
    pub(crate) fn write_module_note(&self, out: &mut String, query: &str) {
        if self.names_module(query) {
            let _ = writeln!(
                out,
                "// {query} is also a module. Use outline to see what it holds."
            );
        }
    }

    pub(crate) fn write_candidates(&self, out: &mut String, query: &str, ids: &[SymId]) {
        let _ = writeln!(
            out,
            "`{query}` matches {} items. Ask again with one of these paths:",
            ids.len()
        );
        let mut ids = ids.to_vec();
        ids.sort_by_key(|id| {
            (
                self.index.is_test(&self.ws, *id),
                self.index.is_method(*id),
                self.index.symbols[*id].path.len(),
            )
        });
        for id in ids.iter().take(20) {
            self.write_hit(out, *id);
        }
        if ids.len() > 20 {
            let _ = writeln!(out, "{} more; add more of the path.", ids.len() - 20);
        }
    }

    pub(crate) fn write_nothing(&self, out: &mut String, query: &str, ids: &[SymId]) {
        if ids.is_empty() {
            let _ = writeln!(
                out,
                "`{query}` was not found in this workspace. Dependencies, the standard library and \
                 code generated by macros are not indexed."
            );
        } else {
            let _ = writeln!(out, "`{query}` was not found. Closest names:");
            for id in ids {
                self.write_hit(out, *id);
            }
        }
    }

    /// Returns whether the source could be read.
    fn write_source(
        &self,
        out: &mut String,
        id: SymId,
        texts: &mut HashMap<FileId, String>,
    ) -> bool {
        let symbol = &self.index.symbols[id];
        let item = &symbol.item;
        let file = &self.index.files[symbol.file];
        let _ = writeln!(
            out,
            "// {} {}  {}:{}-{}{}",
            item.kind,
            self.index.display(id),
            file.shown,
            item.start_line,
            item.end_line,
            self.note(id)
        );
        if item.kind == Kind::Mod && item.end_line > item.start_line {
            let _ = writeln!(
                out,
                "// Use outline to see what it holds.\n{} {{ … }}",
                item.signature
            );
            return true;
        }
        let text = texts
            .entry(symbol.file)
            .or_insert_with(|| std::fs::read_to_string(&file.path).unwrap_or_default());
        let Some(source) = self.slice(text, item.span) else {
            let _ = writeln!(
                out,
                "// The file changed while it was being read. Try again."
            );
            return false;
        };
        let header = match symbol.owner {
            Owner::None => None,
            Owner::Impl(i) => Some(self.index.impls[i].block.header.as_str()),
            Owner::Trait(t) => Some(self.index.symbols[t].item.signature.as_str()),
        };
        if let Some(header) = header {
            let _ = writeln!(out, "{} {{", clip(header));
        }
        let budget = MAX_ITEM_BYTES.min(MAX_ANSWER_BYTES.saturating_sub(out.len()).max(1000));
        if source.len() <= budget {
            out.push_str(source.trim_end());
            out.push('\n');
        } else {
            let mut end = budget;
            while !source.is_char_boundary(end) {
                end -= 1;
            }
            let cut = source[..end].rfind('\n').unwrap_or(end);
            out.push_str(&source[..cut]);
            let next = item.start_line + source[..cut].matches('\n').count() + 1;
            let _ = writeln!(
                out,
                "\n// … cut. Read {} from line {next} to {} for the rest.",
                file.shown, item.end_line
            );
        }
        if header.is_some() {
            out.push_str("}\n");
        }
        if item.kind.is_type() && item.kind != Kind::Trait {
            let impls = self
                .index
                .impls_by_type
                .get(&symbol.path)
                .map_or(0, Vec::len);
            if impls > 0 {
                let _ = writeln!(out, "// {impls} impl blocks; outline lists their methods.");
            }
        }
        true
    }

    /// The item's text, with the first line's indentation and without comments that
    /// happen to be separated from it.
    fn slice<'t>(&self, text: &'t str, span: Span) -> Option<&'t str> {
        let source = text.get(span.start..span.end)?;
        let start = span.start + (source.len() - source.trim_start().len());
        let line = text[..start].rfind('\n').map_or(0, |i| i + 1);
        let start = if text[line..start].trim().is_empty() {
            line
        } else {
            start
        };
        text.get(start..span.end)
    }

    pub fn outline(&self, target: Option<&str>, include_private: bool) -> String {
        let mut out = String::new();
        let target = target.map(str::trim).filter(|t| !t.is_empty());
        let Some(target) = target else {
            self.outline_workspace(&mut out);
            return self.finish(out);
        };
        let normal = target.replace('\\', "/");
        if normal.ends_with(".rs") {
            match self.find_files(&normal).as_slice() {
                [file] => self.outline_file(&mut out, *file, include_private),
                [] => {
                    let _ = writeln!(
                        out,
                        "{normal} is not part of any crate in this workspace. Read it directly."
                    );
                }
                many => {
                    let _ = writeln!(out, "{normal} matches {} files:", many.len());
                    for file in many {
                        let _ = writeln!(out, "{}", self.index.files[*file].shown);
                    }
                }
            }
            return self.finish(out);
        }
        match self.find_module(target) {
            Found::Module(module) => self.outline_module(&mut out, module, include_private),
            Found::Symbols(ids) => {
                for id in ids {
                    let symbol = &self.index.symbols[id];
                    if symbol.item.kind == Kind::Mod {
                        let parent = &self.index.modules[symbol.module];
                        let children = parent
                            .children
                            .iter()
                            .filter(|(n, _)| *n == symbol.item.name);
                        for (_, child) in children {
                            self.outline_module(&mut out, *child, include_private);
                        }
                    } else if symbol.item.kind.is_type() {
                        self.outline_type(&mut out, id, include_private);
                    } else {
                        out.push_str("Not a module or type; get_symbols returns its source.\n");
                        self.write_hit(&mut out, id);
                    }
                }
            }
            Found::Member(id, _) => self.outline_type(&mut out, id, include_private),
            Found::Ambiguous(ids) => self.write_candidates(&mut out, target, &ids),
            Found::Nothing(ids) => {
                // Impls of a type from elsewhere, such as `impl MyTrait for Vec<T>`.
                let foreign: Vec<ImplId> = (0..self.index.impls.len())
                    .filter(|i| {
                        let path = &self.index.impls[*i].type_path;
                        path.rsplit("::").next() == Some(target)
                    })
                    .collect();
                if foreign.is_empty() {
                    self.write_nothing(&mut out, target, &ids);
                } else {
                    let _ = writeln!(out, "`{target}` is defined elsewhere, but has impls here:");
                    self.write_impls(&mut out, &foreign, include_private);
                }
            }
        }
        self.finish(out)
    }

    fn find_files(&self, wanted: &str) -> Vec<FileId> {
        let wanted = wanted.trim_start_matches("./");
        let files = &self.index.files;
        let exact = (0..files.len()).find(|f| {
            files[*f].shown == wanted
                || files[*f].path.to_string_lossy().replace('\\', "/") == wanted
        });
        if let Some(file) = exact {
            return vec![file];
        }
        let suffix = format!("/{wanted}");
        (0..files.len())
            .filter(|f| files[*f].shown.ends_with(&suffix))
            .collect()
    }

    fn outline_workspace(&self, out: &mut String) {
        for (i, krate) in self.ws.crates.iter().enumerate() {
            let Some(root) = self.index.crate_roots[i] else {
                continue;
            };
            // Summed up in one line per package below.
            if !matches!(krate.kind, CrateKind::Lib | CrateKind::Bin) {
                continue;
            }
            let m = &self.index.modules[root];
            let _ = writeln!(
                out,
                "{} {}  {}  ({} symbols)",
                krate.kind.as_str(),
                m.path,
                self.index.files[m.file].shown,
                self.index
                    .symbols
                    .iter()
                    .filter(|s| self.index.modules[s.module].root == root)
                    .count()
            );
            let mut names: Vec<&str> = m.children.iter().map(|(n, _)| n.as_str()).collect();
            names.dedup();
            if !names.is_empty() {
                let _ = writeln!(out, "    mods: {}", names.join(", "));
            }
        }
        for kind in [
            CrateKind::Test,
            CrateKind::Bench,
            CrateKind::Example,
            CrateKind::BuildScript,
        ] {
            let paths: Vec<String> = self
                .ws
                .crates
                .iter()
                .filter(|c| c.kind == kind)
                .map(|c| c.path.join("::"))
                .collect();
            if !paths.is_empty() {
                let shown = paths
                    .iter()
                    .take(30)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                let more = paths.len().saturating_sub(30);
                let more = if more > 0 {
                    format!(", and {more} more")
                } else {
                    String::new()
                };
                let _ = writeln!(out, "{} {}: {shown}{more}", paths.len(), kind.plural());
            }
        }
    }

    fn outline_module(&self, out: &mut String, module: ModId, include_private: bool) {
        let m = &self.index.modules[module];
        let _ = writeln!(out, "mod {}  {}", m.path, self.index.files[m.file].shown);
        // `pub use a::{B, C}` was split into leaves; join neighbours again.
        let mut exports: Vec<(usize, &[String], Vec<String>)> = Vec::new();
        for entry in m.uses.iter().filter(|u| u.vis == Vis::Public) {
            let (prefix, name) = if entry.glob {
                (&entry.path[..], "*".to_string())
            } else {
                let Some((last, prefix)) = entry.path.split_last() else {
                    continue;
                };
                let renamed = last != &entry.alias;
                (
                    prefix,
                    if renamed {
                        format!("{last} as {}", entry.alias)
                    } else {
                        last.clone()
                    },
                )
            };
            match exports.last_mut() {
                Some((_, p, names)) if *p == prefix => names.push(name),
                _ => exports.push((entry.line, prefix, vec![name])),
            }
        }
        for (line, prefix, names) in exports {
            let names = match names.as_slice() {
                [name] => name.clone(),
                _ => format!("{{{}}}", names.join(", ")),
            };
            let prefix: String = prefix.iter().map(|p| format!("{p}::")).collect();
            let _ = writeln!(out, "{line} pub use {prefix}{names}");
        }
        let mut hidden = 0;
        for id in &m.items {
            let symbol = &self.index.symbols[*id];
            if !include_private && symbol.item.vis != Vis::Public {
                hidden += 1;
                continue;
            }
            let extra = match symbol.item.kind {
                Kind::Mod => {
                    let child = m.children.iter().find(|(n, _)| *n == symbol.item.name);
                    let items = child.map_or(0, |(_, c)| self.index.modules[*c].items.len());
                    format!("  // {items} items")
                }
                kind if kind.is_type() => {
                    let methods = self.method_count(*id);
                    if methods > 0 {
                        format!("  // {methods} fns")
                    } else {
                        String::new()
                    }
                }
                _ => String::new(),
            };
            self.write_line(out, *id, &extra, 0, Detail::Brief);
        }
        let foreign: Vec<ImplId> = m
            .impls
            .iter()
            .copied()
            .filter(|i| {
                !self
                    .index
                    .by_path
                    .contains_key(&self.index.impls[*i].type_path)
            })
            .collect();
        for i in &foreign {
            let block = &self.index.impls[*i].block;
            let _ = writeln!(out, "{} {}", block.line, brief(&block.header));
        }
        if hidden > 0 {
            let _ = writeln!(out, "{hidden} private items hidden.");
        }
    }

    fn method_count(&self, id: SymId) -> usize {
        let symbol = &self.index.symbols[id];
        let impls = self
            .index
            .impls_by_type
            .get(&symbol.path)
            .into_iter()
            .flatten();
        let in_impls = impls.flat_map(|i| &self.index.impls[*i].items);
        in_impls
            .filter(|s| self.index.symbols[**s].item.kind == Kind::Fn)
            .count()
            + symbol
                .item
                .assoc
                .iter()
                .filter(|a| a.kind == Kind::Fn)
                .count()
    }

    /// One signature, prefixed with its line number.
    fn write_line(&self, out: &mut String, id: SymId, extra: &str, indent: usize, detail: Detail) {
        let item = &self.index.symbols[id].item;
        let cfg = if item.cfg.is_empty() || indent > 0 {
            String::new()
        } else {
            format!("  // cfg({})", item.cfg.join(", "))
        };
        // The value of a constant can contain anything, including " where ".
        let signature = match (detail, item.kind) {
            (Detail::Full, _) | (_, Kind::Const | Kind::Static) => clip(&item.signature),
            (Detail::Brief, _) => brief(&item.signature),
        };
        let _ = writeln!(out, "{} {:indent$}{signature}{extra}{cfg}", item.line, "");
    }

    fn outline_type(&self, out: &mut String, id: SymId, include_private: bool) {
        let symbol = &self.index.symbols[id];
        let item = &symbol.item;
        let _ = writeln!(
            out,
            "{} {}  {}{}",
            item.kind,
            symbol.path,
            self.location(id),
            self.note(id)
        );
        if let Some(line) = item.doc.lines().find(|l| !l.is_empty()) {
            let _ = writeln!(out, "    /// {}", clip(line));
        }
        self.write_line(out, id, "", 0, Detail::Full);
        for member in &item.members {
            if !include_private && member.vis != Vis::Public {
                continue;
            }
            let _ = writeln!(out, "{}     {}", member.line, clip(&member.signature));
        }
        if item.kind == Kind::Trait {
            for (other, s) in self.index.symbols.iter().enumerate() {
                if s.owner == Owner::Trait(id) {
                    let extra = if s.item.has_body { "  // provided" } else { "" };
                    self.write_line(out, other, extra, 4, Detail::Full);
                }
            }
            self.write_implementors(out, id);
        }
        let impls = self
            .index
            .impls_by_type
            .get(&symbol.path)
            .cloned()
            .unwrap_or_default();
        let is_test = self.index.is_test(&self.ws, id);
        let impls: Vec<ImplId> = impls
            .into_iter()
            .filter(|i| is_test || !self.index.impls[*i].block.is_test)
            .collect();
        self.write_impls(out, &impls, include_private);
    }

    /// Lists the types that implement a trait, by file, each with the line of its impl.
    fn write_implementors(&self, out: &mut String, id: SymId) {
        let path = self.index.symbols[id].path.as_str();
        let mut impls: Vec<&Impl> = self.index.impls.iter().collect();
        impls.retain(|i| i.trait_path.as_deref() == Some(path));
        // For a trait in test code, its types there are what matters.
        let all = self.index.is_test(&self.ws, id);
        let is_extra = |i: &Impl| !all && i.block.is_test;
        // Tests last, so that a type with impls in both counts as real code.
        impls.sort_by_key(|i| {
            let file = &self.index.files[i.file].shown;
            (is_extra(i), file, i.block.line)
        });
        // A type can implement a generic trait many times. Different types can share a name.
        let mut seen = HashSet::new();
        impls.retain(|i| seen.insert((&i.type_path, &i.block.self_text)));
        let (tests, impls): (Vec<_>, Vec<_>) = impls.into_iter().partition(|i| is_extra(i));
        if !impls.is_empty() {
            let _ = writeln!(out, "Implemented by {} types:", impls.len());
        }
        let shown = &impls[..impls.len().min(MAX_IMPLEMENTORS)];
        for group in shown.chunk_by(|a, b| a.file == b.file) {
            let types: Vec<String> = group
                .iter()
                .map(|i| format!("{} {}", i.block.line, i.block.self_text))
                .collect();
            let file = &self.index.files[group[0].file].shown;
            let _ = writeln!(out, "{file}: {}", types.join(", "));
        }
        if impls.len() > shown.len() {
            let _ = writeln!(out, "{} more.", impls.len() - shown.len());
        }
        if !tests.is_empty() {
            let more = if impls.is_empty() {
                "Implemented by"
            } else {
                "And by"
            };
            let _ = writeln!(out, "{more} {} types in tests.", tests.len());
        }
    }

    fn write_impls(&self, out: &mut String, impls: &[ImplId], include_private: bool) {
        // Inherent methods first, then traits.
        let mut impls = impls.to_vec();
        impls.sort_by_key(|i| self.index.impls[*i].block.trait_text.is_some());
        for i in impls {
            let block = &self.index.impls[i];
            let _ = write!(
                out,
                "{}  // {}:{}",
                clip(&block.block.header),
                self.index.files[block.file].shown,
                block.block.line
            );
            if !block.block.cfg.is_empty() {
                let _ = write!(out, " cfg({})", block.block.cfg.join(", "));
            }
            out.push('\n');
            // The trait already says what these look like.
            if block.block.trait_text.is_some() {
                let names = self.item_names(&block.items);
                if !names.is_empty() {
                    let _ = writeln!(out, "    {}", clip(&names));
                }
                continue;
            }
            for id in &block.items {
                if include_private || self.index.symbols[*id].item.vis == Vis::Public {
                    self.write_line(out, *id, "", 4, Detail::Full);
                }
            }
        }
    }

    /// The names of a trait impl's items. The trait says what they look like.
    fn item_names(&self, ids: &[SymId]) -> String {
        let names: Vec<&str> = ids
            .iter()
            .map(|id| &self.index.symbols[*id].item)
            .map(|item| match item.kind {
                Kind::Type => item.signature.as_str(),
                _ => item.name.as_str(),
            })
            .collect();
        names.join(", ")
    }

    /// Whether a module is, or is inside, an inline test module of a file that is not itself
    /// test code.
    fn in_test_module(&self, mut module: ModId) -> bool {
        let modules = &self.index.modules;
        while modules[module].inline.is_some() {
            let Some(parent) = modules[module].parent else {
                break;
            };
            if modules[module].is_test && !modules[parent].is_test {
                return true;
            }
            module = parent;
        }
        false
    }

    /// For a test module that `outline_file` does not open, how to see inside.
    fn test_module_note(&self, id: SymId) -> String {
        let symbol = &self.index.symbols[id];
        // By place, not name: `mod imp` can exist once for tests and once for real.
        let children = &self.index.modules[symbol.module].children;
        let child = children.iter().find(|(_, child)| {
            self.index.modules[*child].inline == Some(symbol.item.span)
                && self.in_test_module(*child)
        });
        match child {
            Some((_, child)) if symbol.item.kind == Kind::Mod => {
                let module = &self.index.modules[*child];
                format!("  // {} items, outline {}", module.items.len(), module.path)
            }
            _ => String::new(),
        }
    }

    /// Lists a file, leaving out what matters least for finding an item in it: bounds after
    /// `where`, the signatures a trait dictates, and the contents of test modules.
    fn outline_file(&self, out: &mut String, file: FileId, include_private: bool) {
        let f = &self.index.files[file];
        let module = &self.index.modules[f.module];
        let _ = writeln!(out, "{}  {} lines, mod {}", f.shown, f.lines, module.path);
        if !f.linked {
            out.push_str("Not reached by any `mod` item, so it may not be compiled.\n");
        }
        enum Entry {
            Item(SymId),
            Impl(ImplId),
        }
        let mut entries: Vec<(usize, Entry)> = Vec::new();
        for (id, s) in self.index.symbols.iter().enumerate() {
            if s.file == file
                && !matches!(s.owner, Owner::Impl(_))
                && !self.in_test_module(s.module)
            {
                entries.push((s.item.span.start, Entry::Item(id)));
            }
        }
        for (id, i) in self.index.impls.iter().enumerate() {
            if i.file == file && !self.in_test_module(i.module) {
                entries.push((i.block.span.start, Entry::Impl(id)));
            }
        }
        entries.sort_by_key(|(start, _)| *start);
        let depth = |module: ModId| {
            let (mut at, mut depth) = (module, 0);
            while self.index.modules[at].inline.is_some() {
                depth += 1;
                let Some(parent) = self.index.modules[at].parent else {
                    break;
                };
                at = parent;
            }
            depth * 4
        };
        let mut hidden = 0;
        for (_, entry) in entries {
            match entry {
                Entry::Item(id) => {
                    let s = &self.index.symbols[id];
                    if !include_private && s.item.vis != Vis::Public {
                        hidden += 1;
                        continue;
                    }
                    let nested = if self.index.is_method(id) { 4 } else { 0 };
                    let indent = depth(s.module) + nested;
                    let extra = self.test_module_note(id);
                    self.write_line(out, id, &extra, indent, Detail::Brief);
                }
                Entry::Impl(id) => {
                    let block = &self.index.impls[id];
                    let indent = depth(block.module);
                    let _ = write!(
                        out,
                        "{} {:indent$}{}",
                        block.block.line,
                        "",
                        brief(&block.block.header)
                    );
                    if block.block.trait_text.is_some() {
                        let names = self.item_names(&block.items);
                        if !names.is_empty() {
                            let _ = write!(out, " {{ {} }}", clip(&names));
                        }
                        out.push('\n');
                        continue;
                    }
                    out.push('\n');
                    for item in &block.items {
                        if include_private || self.index.symbols[*item].item.vis == Vis::Public {
                            self.write_line(out, *item, "", indent + 4, Detail::Brief);
                        } else {
                            hidden += 1;
                        }
                    }
                }
            }
        }
        if hidden > 0 {
            let _ = writeln!(out, "{hidden} private items hidden.");
        }
    }

    /// Applies the overall size limit and any warning about the workspace.
    pub(crate) fn finish(&self, mut out: String) -> String {
        // Room for one item that started just below the limit.
        let max = MAX_ANSWER_BYTES + 2_000;
        if out.len() > max {
            let mut end = max;
            while !out.is_char_boundary(end) {
                end -= 1;
            }
            let end = out[..end].rfind('\n').unwrap_or(end);
            out.truncate(end);
            out.push_str("\n… cut, answer too long. Ask for something narrower.\n");
        }
        out + &self.warning()
    }

    fn warning(&self) -> String {
        let Some(error) = &self.manifest_error else {
            return String::new();
        };
        let first = error.lines().next().unwrap_or("");
        format!(
            "Warning: the workspace could not be reloaded ({first}). Crates may be out of date.\n"
        )
    }
}

/// A signature without the bounds after `where`.
fn brief(signature: &str) -> String {
    match signature.split_once(" where ") {
        Some((start, _)) => format!("{} where …", clip(start)),
        None => clip(signature),
    }
}

pub(crate) fn clip(text: &str) -> String {
    match text.char_indices().nth(MAX_SIGNATURE_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}
