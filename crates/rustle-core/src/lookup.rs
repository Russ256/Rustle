//! Turns what the model typed into symbols.

use std::collections::HashSet;

use crate::{
    engine::Engine,
    index::{ModId, Res, SymId},
    symbol::Kind,
    words,
};

#[derive(Debug)]
pub enum Found {
    /// One item, or several `cfg` variants of it.
    Symbols(Vec<SymId>),
    /// A field or variant of a type.
    Member(SymId, usize),
    Module(ModId),
    Ambiguous(Vec<SymId>),
    /// The closest names, if any.
    Nothing(Vec<SymId>),
}

/// A path split into segments, without generics.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PathQuery {
    pub segments: Vec<String>,
    /// `Display`, for `<Mutex as Display>::fmt`.
    pub trait_: Option<String>,
    /// Written with a `!`.
    pub is_macro: bool,
}

impl PathQuery {
    pub fn parse(text: &str) -> PathQuery {
        let mut text = text.trim().trim_matches('`').trim_end_matches(';').trim();
        for keyword in [
            "pub ", "fn ", "struct ", "enum ", "union ", "trait ", "type ", "const ", "static ",
            "macro ", "mod ",
        ] {
            text = text.strip_prefix(keyword).unwrap_or(text).trim_start();
        }
        let mut out = PathQuery::default();
        if let Some(rest) = text.strip_prefix('<')
            && let Some(end) = closing_angle(rest)
        {
            let (inside, after) = (&rest[..end], &rest[end + 1..]);
            let (ty, tr) = match split_as(inside) {
                Some((ty, tr)) => (ty, Some(tr.trim().to_string())),
                None => (inside, None),
            };
            out.segments = segments(ty.trim().trim_start_matches(['&', '*']));
            out.trait_ = tr;
            out.segments.extend(segments(after));
        } else {
            // `Mutex.lock` and `lock()` are natural slips.
            let text = text.split('(').next().unwrap_or("");
            out.is_macro = text.ends_with('!');
            let text = text.trim_end_matches('!');
            if text.contains("::") {
                out.segments = segments(text);
            } else {
                out.segments = segments(&text.replace('.', "::"));
            }
        }
        out
    }
}

/// Offset of the `>` that closes an already opened `<`.
fn closing_angle(text: &str) -> Option<usize> {
    let mut depth = 1;
    let mut previous = ' ';
    for (i, c) in text.char_indices() {
        match c {
            '<' => depth += 1,
            '>' if previous != '-' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        previous = c;
    }
    None
}

/// Splits `A<B as C> as D` at the outer `as`.
fn split_as(text: &str) -> Option<(&str, &str)> {
    let mut depth = 0i32;
    for (i, c) in text.char_indices() {
        match c {
            '<' => depth += 1,
            '>' => depth -= 1,
            ' ' if depth == 0 && text[i..].starts_with(" as ") => {
                return Some((&text[..i], &text[i + 4..]));
            }
            _ => {}
        }
    }
    None
}

fn segments(text: &str) -> Vec<String> {
    let mut plain = String::new();
    let mut depth = 0usize;
    for c in text.chars() {
        match c {
            '<' => depth += 1,
            '>' => depth = depth.saturating_sub(1),
            _ if depth == 0 => plain.push(c),
            _ => {}
        }
    }
    plain
        .split("::")
        .map(|s| s.trim().trim_start_matches("r#").to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// `fmt::Display<T>` as `Display`, or with its generics kept.
fn trait_key(text: &str, generics: bool) -> String {
    let (path, args) = text.split_once('<').map_or((text, ""), |(p, a)| (p, a));
    let name = path.rsplit("::").next().unwrap_or(path).trim().to_string();
    if generics {
        format!("{name}<{}", args.split_whitespace().collect::<String>())
    } else {
        name
    }
}

/// What to return for a name that a module shares with something else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Prefer {
    Item,
    Module,
}

impl Engine {
    /// Finds an item, or a module if no item has the name.
    pub fn find(&self, text: &str) -> Found {
        self.find_preferring(text, Prefer::Item)
    }

    /// Finds a module, or an item if no module has the name.
    pub fn find_module(&self, text: &str) -> Found {
        self.find_preferring(text, Prefer::Module)
    }

    /// Whether `text` could also mean a module.
    pub fn names_module(&self, text: &str) -> bool {
        match self.find_module(text) {
            Found::Module(_) => true,
            Found::Symbols(ids) | Found::Ambiguous(ids) => ids
                .iter()
                .any(|id| self.index.symbols[*id].item.kind == Kind::Mod),
            _ => false,
        }
    }

    fn find_preferring(&self, text: &str, prefer: Prefer) -> Found {
        let query = PathQuery::parse(text);
        if query.segments.is_empty() {
            return Found::Nothing(vec![]);
        }
        if let Some(found) = self.find_exact(&query, prefer) {
            return found;
        }
        // The last segment may be a field or variant.
        if query.segments.len() > 1 && query.trait_.is_none() {
            let (name, parent) = query.segments.split_last().expect("checked above");
            let parent = PathQuery {
                segments: parent.to_vec(),
                ..PathQuery::default()
            };
            let owners = match self.find_exact(&parent, Prefer::Item) {
                Some(Found::Symbols(ids) | Found::Ambiguous(ids)) => ids,
                _ => vec![],
            };
            for id in owners {
                let members = &self.index.symbols[id].item.members;
                if let Some(i) = members.iter().position(|m| m.name == *name) {
                    return Found::Member(id, i);
                }
            }
        }
        Found::Nothing(self.closest(&query))
    }

    fn find_exact(&self, query: &PathQuery, prefer: Prefer) -> Option<Found> {
        let index = &self.index;
        let path = query.segments.join("::");
        let is_module = |id: &SymId| index.symbols[*id].item.kind == Kind::Mod;
        let mut modules: Vec<ModId> = Vec::new();
        let mut ids: Vec<SymId> = Vec::new();

        if let Some(exact) = index.by_path.get(&path) {
            ids = self.with_trait(exact, query);
        }
        // A module may hide an item that is re-exported next to it.
        if ids.iter().all(is_module) {
            let (followed, found) = self.follow(query);
            ids.extend(self.with_trait(&followed, query));
            modules = found;
        }
        let only_module = ids.iter().all(is_module) && !(ids.is_empty() && modules.is_empty());
        if ids.is_empty() && modules.is_empty() || only_module && prefer == Prefer::Item {
            let name = query.segments.last()?;
            let named = index.by_name.get(name).map_or(&[][..], Vec::as_slice);
            let matching: Vec<SymId> = named
                .iter()
                .copied()
                .filter(|id| {
                    ends_with(&index.symbols[*id].path, &query.segments)
                        || index.symbols[*id]
                            .public_path
                            .as_ref()
                            .is_some_and(|p| ends_with(p, &query.segments))
                })
                // A test is a worse guess than the module.
                .filter(|id| !only_module || !is_module(id) && !index.is_test(&self.ws, *id))
                .collect();
            ids.extend(self.with_trait(&matching, query));
        }

        // `mod foo` next to `fn foo` or `struct foo`
        match prefer {
            Prefer::Item if !ids.iter().all(is_module) => ids.retain(|id| !is_module(id)),
            Prefer::Module if ids.iter().any(is_module) => ids.retain(is_module),
            Prefer::Module if !modules.is_empty() => ids.clear(),
            _ => {}
        }
        if query.is_macro
            && ids
                .iter()
                .any(|id| index.symbols[*id].item.kind == Kind::Macro)
        {
            ids.retain(|id| index.symbols[*id].item.kind == Kind::Macro);
        }
        if ids.is_empty() {
            return modules.first().map(|m| Found::Module(*m));
        }
        let mut best = ids.clone();
        // Prefer real code to tests, and `Foo::len` itself to `<Foo as Trait>::len`.
        if best.iter().any(|id| !index.is_test(&self.ws, *id)) {
            best.retain(|id| !index.is_test(&self.ws, *id));
        }
        let path = &index.symbols[best[0]].path;
        if query.trait_.is_none()
            && best.iter().all(|id| index.symbols[*id].path == *path)
            && best.iter().any(|id| index.trait_text(*id).is_none())
        {
            best.retain(|id| index.trait_text(*id).is_none());
        }
        let shown = index.display(best[0]);
        if best.iter().all(|id| index.display(*id) == shown) {
            Some(Found::Symbols(best))
        } else {
            Some(Found::Ambiguous(ids))
        }
    }

    fn with_trait(&self, ids: &[SymId], query: &PathQuery) -> Vec<SymId> {
        let Some(wanted) = &query.trait_ else {
            return ids.to_vec();
        };
        let generics = wanted.contains('<');
        let wanted = trait_key(wanted, generics);
        ids.iter()
            .copied()
            .filter(|id| {
                self.index
                    .trait_text(*id)
                    .is_some_and(|t| trait_key(t, generics) == wanted)
            })
            .collect()
    }

    /// Follows the path through modules and re-exports, from the crate it names or from any
    /// module with a matching name.
    fn follow(&self, query: &PathQuery) -> (Vec<SymId>, Vec<ModId>) {
        let index = &self.index;
        let (first, rest) = query.segments.split_first().expect("query is not empty");
        let mut starts: Vec<ModId> = Vec::new();
        if first == "crate" {
            starts.extend(index.crate_roots.iter().flatten());
        } else {
            starts.extend(index.lib_root(first));
            if starts.is_empty() {
                starts.extend((0..index.modules.len()).filter(|m| {
                    let path = &index.modules[*m].path;
                    path.rsplit("::").next() == Some(first)
                }));
            }
        }
        let (mut ids, mut modules) = (Vec::new(), Vec::new());
        for start in starts {
            let found = index.resolve(start, rest);
            for hit in found.hits {
                match hit {
                    Res::Mod(m) if found.rest == 0 => modules.push(m),
                    Res::Sym(id) if found.rest == 0 => ids.push(id),
                    Res::Sym(id) if found.rest == 1 => {
                        let path = format!(
                            "{}::{}",
                            index.symbols[id].path,
                            query.segments.last().unwrap()
                        );
                        ids.extend(index.by_path.get(&path).into_iter().flatten());
                    }
                    _ => {}
                }
            }
        }
        let mut seen = HashSet::new();
        ids.retain(|id| seen.insert(*id));
        (ids, modules)
    }

    fn closest(&self, query: &PathQuery) -> Vec<SymId> {
        let Some(name) = query.segments.last() else {
            return vec![];
        };
        let wanted = words::squash(name);
        let max = (wanted.len() / 4).clamp(1, 3);
        // In `Mutx::lock`, a `lock` on something like `Mutx` is a better guess than others.
        let parent = query.segments.iter().rev().nth(1).map(|p| words::squash(p));
        let parent_distance = |id: SymId| -> usize {
            let Some(parent) = &parent else { return 0 };
            let path = &self.index.symbols[id].path;
            let own = words::squash(path.rsplit("::").nth(1).unwrap_or(""));
            words::distance(&own, parent, (parent.len() / 4).clamp(1, 3)).unwrap_or(9)
        };
        let mut scored: Vec<(usize, bool, SymId)> = Vec::new();
        for (candidate, ids) in &self.index.by_name {
            let candidate = words::squash(candidate);
            let distance = if candidate == wanted {
                0
            } else if let Some(d) = words::distance(&candidate, &wanted, max) {
                d
            } else if wanted.len() >= 4 && candidate.contains(&wanted) {
                max + 1
            } else {
                continue;
            };
            scored.extend(ids.iter().map(|id| {
                (
                    distance + parent_distance(*id),
                    self.index.is_test(&self.ws, *id),
                    *id,
                )
            }));
        }
        scored.sort_unstable();
        scored.into_iter().map(|(_, _, id)| id).take(8).collect()
    }
}

pub fn ends_with(path: &str, segments: &[String]) -> bool {
    let mut parts = path.rsplit("::");
    segments.iter().rev().all(|s| parts.next() == Some(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> (String, Option<String>) {
        let q = PathQuery::parse(text);
        (q.segments.join("/"), q.trait_)
    }

    #[test]
    fn parses_paths() {
        assert_eq!(parse("a::b::C"), ("a/b/C".into(), None));
        assert_eq!(parse("Vec<Option<T>>::push"), ("Vec/push".into(), None));
        assert_eq!(parse("Mutex.lock()"), ("Mutex/lock".into(), None));
        assert_eq!(parse("fn run"), ("run".into(), None));
        assert_eq!(parse("vec!"), ("vec".into(), None));
        assert_eq!(parse("r#type"), ("type".into(), None));
        assert_eq!(parse(" "), ("".into(), None));
    }

    #[test]
    fn parses_trait_paths() {
        assert_eq!(
            parse("<a::B as Display>::fmt"),
            ("a/B/fmt".into(), Some("Display".into()))
        );
        assert_eq!(
            parse("<Error as From<io::Error>>::from"),
            ("Error/from".into(), Some("From<io::Error>".into()))
        );
        assert_eq!(trait_key("fmt::Display", false), "Display");
        assert_ne!(trait_key("From<A>", true), trait_key("From<B>", true));
    }
}
