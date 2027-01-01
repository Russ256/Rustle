//! `find_references`: name matches, narrowed by what the surrounding source proves.
//!
//! Types are not inferred, so `x.lock()` cannot be tied to one `lock` method. Such uses
//! are reported as possible. Uses that provably mean something else are dropped.

use std::{collections::BTreeMap, fmt::Write, ops::Range};

use rayon::prelude::*;

use crate::{
    engine::Engine,
    index::{FileId, ModId, Owner, Res, Resolved, SymId},
    lookup::Found,
    parse::{self, LineIndex},
    query::clip,
    symbol::*,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Certainty {
    Confirmed,
    Possible,
}

struct Use {
    file: FileId,
    line: usize,
    certainty: Certainty,
    /// The item the use is in.
    inside: Option<SymId>,
    module: ModId,
    text: String,
}

/// What is being looked for.
struct Target {
    name: String,
    symbols: Vec<SymId>,
    /// Path of the type or trait it belongs to, for methods, fields and variants.
    owner: Option<String>,
    shape: Shape,
    vis: Vis,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Free,
    Method { in_trait: bool },
    AssocValue,
    Field,
    Variant,
    Macro,
}

enum Verdict {
    Yes,
    Maybe,
    No,
}

impl Engine {
    pub fn references(&self, query: &str, limit: usize) -> String {
        let mut out = String::new();
        let index = &self.index;
        let target = match self.find(query) {
            Found::Symbols(mut ids) => {
                // `log` and `log!` can share a path. Without the `!`, it is not the macro.
                let is_macro = |id: &SymId| index.symbols[*id].item.kind == Kind::Macro;
                if ids.iter().any(|id| !is_macro(id)) {
                    ids.retain(|id| !is_macro(id));
                }
                let symbol = &index.symbols[ids[0]];
                let shape = match (symbol.item.kind, symbol.owner) {
                    (Kind::Macro, _) => Shape::Macro,
                    (_, Owner::None) => Shape::Free,
                    (Kind::Fn, owner) => Shape::Method {
                        in_trait: matches!(owner, Owner::Trait(_))
                            || index.trait_text(ids[0]).is_some(),
                    },
                    _ => Shape::AssocValue,
                };
                Target {
                    name: symbol.item.name.clone(),
                    owner: index.owner_path(ids[0]).map(str::to_string),
                    symbols: ids,
                    shape,
                    vis: match (symbol.item.kind, symbol.item.vis) {
                        // Textual scope reaches further than the module.
                        (Kind::Macro, Vis::Private) => Vis::Restricted,
                        (_, vis) => vis,
                    },
                }
            }
            Found::Member(id, member) => {
                let member = &index.symbols[id].item.members[member];
                Target {
                    name: member.name.clone(),
                    symbols: vec![id],
                    owner: Some(index.symbols[id].path.clone()),
                    shape: if member.is_variant {
                        Shape::Variant
                    } else {
                        Shape::Field
                    },
                    vis: member.vis,
                }
            }
            Found::Module(module) => {
                let _ = writeln!(
                    out,
                    "{} is a module. Ask about an item in it, or use outline.",
                    index.modules[module].path
                );
                return self.finish(out);
            }
            Found::Ambiguous(ids) => {
                self.write_candidates(&mut out, query, &ids);
                self.write_module_note(&mut out, query);
                return self.finish(out);
            }
            Found::Nothing(ids) => {
                self.write_nothing(&mut out, query, &ids);
                return self.finish(out);
            }
        };
        let packages = self.ws.reachable_packages();
        let home = index.symbols[target.symbols[0]].module;
        let home_package = self.ws.crates[index.modules[home].crate_index].package;
        let mut uses: Vec<Use> = (0..index.files.len())
            .into_par_iter()
            .filter(|file| {
                let from = index.modules[index.files[*file].module].crate_index;
                packages[self.ws.crates[from].package].contains(&home_package)
            })
            .flat_map_iter(|file| self.uses_in_file(file, &target))
            .collect();
        // Several uses on one line read as one.
        uses.sort_by_key(|u| (u.file, u.line, u.certainty));
        uses.dedup_by_key(|u| (u.file, u.line));
        self.write_uses(&mut out, &target, uses, limit.max(1));
        if index.symbols[target.symbols[0]].item.kind != Kind::Mod {
            self.write_module_note(&mut out, query);
        }
        self.finish(out)
    }

    fn write_uses(&self, out: &mut String, target: &Target, uses: Vec<Use>, limit: usize) {
        let index = &self.index;
        let title = match target.shape {
            Shape::Field | Shape::Variant => {
                format!("{}::{}", index.symbols[target.symbols[0]].path, target.name)
            }
            _ => index.display(target.symbols[0]),
        };
        let confirmed = uses
            .iter()
            .filter(|u| u.certainty == Certainty::Confirmed)
            .count();
        let possible = uses.len() - confirmed;
        if uses.is_empty() {
            let _ = writeln!(
                out,
                "No uses of {title} found. Uses in macro-generated code are not visible."
            );
            return;
        }
        let _ = writeln!(
            out,
            "{title}: {} use{}",
            uses.len(),
            if uses.len() == 1 { "" } else { "s" }
        );
        if possible > 0 {
            let same = index.by_name.get(&target.name).map_or(0, Vec::len);
            let others = same.saturating_sub(target.symbols.len());
            let _ = write!(
                out,
                "{confirmed} certain. {possible} marked ? match by name only",
            );
            if others > 0 {
                let _ = write!(
                    out,
                    "; {others} other items here are also called `{}`",
                    target.name
                );
            }
            out.push_str(".\n");
        }
        let is_test = |u: &Use| {
            u.inside.map_or_else(
                || {
                    index.modules[u.module]
                        .items
                        .first()
                        .is_some_and(|i| index.is_test(&self.ws, *i))
                },
                |id| index.is_test(&self.ws, id),
            )
        };
        // Certain uses first, then real code before tests; grouped by the item they are in.
        let mut groups: BTreeMap<_, Vec<&Use>> = BTreeMap::new();
        for u in &uses {
            groups
                .entry((u.file, u.module, u.inside))
                .or_default()
                .push(u);
        }
        let mut groups: Vec<_> = groups.into_values().collect();
        let home = index.modules[index.symbols[target.symbols[0]].module].root;
        groups.sort_by_key(|g| {
            let elsewhere = index.modules[g[0].module].root != home;
            let certainty = g.iter().map(|u| u.certainty).min();
            (is_test(g[0]), certainty, elsewhere, g[0].file, g[0].line)
        });
        let mut shown = 0;
        let mut heading = None;
        for group in groups {
            if shown >= limit {
                break;
            }
            let first = group[0];
            // The file and module are named once, above all that follows from there.
            let module = &index.modules[first.module].path;
            let here = (first.file, first.module, is_test(first));
            if heading.replace(here) != Some(here) {
                let test = if here.2 { "  [test]" } else { "" };
                let file = &index.files[first.file].shown;
                let _ = writeln!(out, "{file}  mod {module}{test}");
            }
            let mut indent = "";
            if let Some(id) = first.inside {
                let name = index.display(id);
                // `<demo::Mutex as Debug>::fmt` becomes `<Mutex as Debug>::fmt`.
                let (open, path) = match name.strip_prefix('<') {
                    Some(path) => ("<", path),
                    None => ("", name.as_str()),
                };
                let local = path
                    .strip_prefix(module.as_str())
                    .and_then(|p| p.strip_prefix("::"))
                    .unwrap_or(path);
                let kind = index.symbols[id].item.kind;
                let _ = writeln!(out, "{kind} {open}{local}");
                indent = "  ";
            }
            for u in group.iter().take(limit - shown) {
                let mark = if u.certainty == Certainty::Possible {
                    "?"
                } else {
                    ""
                };
                let _ = writeln!(out, "{indent}{}{mark} {}", u.line, clip(&u.text));
                shown += 1;
            }
        }
        if uses.len() > shown {
            let _ = writeln!(
                out,
                "{} more; raise `limit` to see them.",
                uses.len() - shown
            );
        }
    }

    fn uses_in_file(&self, file: FileId, target: &Target) -> Vec<Use> {
        let f = &self.index.files[file];
        let Ok(text) = std::fs::read_to_string(&f.path) else {
            return vec![];
        };
        // Most files can be ruled out without parsing them.
        if !text.contains(target.name.as_str()) {
            return vec![];
        }
        let tokens = parse::tokens(&text, &f.edition);
        let locals = local_imports(&tokens);
        let mut lines = None;
        let mut out = Vec::new();
        for (i, token) in tokens.iter().enumerate() {
            if token.kind != TokenKind::Word || token.text != target.name {
                continue;
            }
            let module = self.index.module_at(file, token.offset);
            let home = self.index.symbols[target.symbols[0]].module;
            if !self.is_visible(target.vis, home, module) {
                continue;
            }
            let certainty = match self.judge(&tokens, &locals, i, module, target) {
                Verdict::Yes => Certainty::Confirmed,
                Verdict::Maybe => Certainty::Possible,
                Verdict::No => continue,
            };
            let line = lines
                .get_or_insert_with(|| LineIndex::new(&text))
                .line(token.offset);
            let start = text[..token.offset].rfind('\n').map_or(0, |n| n + 1);
            let end = text[token.offset..]
                .find('\n')
                .map_or(text.len(), |n| token.offset + n);
            out.push(Use {
                file,
                line,
                certainty,
                inside: self.item_at(module, token.offset),
                module,
                text: text[start..end].trim().to_string(),
            });
        }
        out
    }

    /// Innermost item, other than a module, containing `offset`.
    fn item_at(&self, module: ModId, offset: usize) -> Option<SymId> {
        let m = &self.index.modules[module];
        for i in &m.impls {
            let block = &self.index.impls[*i];
            if block.block.span.contains(offset) {
                return block
                    .items
                    .iter()
                    .copied()
                    .find(|id| self.index.symbols[*id].item.span.contains(offset));
            }
        }
        let item = m.items.iter().copied().find(|id| {
            let item = &self.index.symbols[*id].item;
            item.kind != Kind::Mod && item.span.contains(offset)
        })?;
        // Trait items are stored right after their trait.
        let count = self.index.symbols[item].item.assoc.len();
        let inner =
            (item + 1..=item + count).find(|id| self.index.symbols[*id].item.span.contains(offset));
        Some(inner.unwrap_or(item))
    }

    /// Type that `Self` means at `offset`.
    fn self_type(&self, module: ModId, offset: usize) -> Option<&str> {
        let m = &self.index.modules[module];
        let in_impl = m.impls.iter().map(|i| &self.index.impls[*i]);
        if let Some(block) = in_impl.into_iter().find(|i| i.block.span.contains(offset)) {
            return Some(&block.type_path);
        }
        m.items
            .iter()
            .map(|id| &self.index.symbols[*id])
            .find(|s| s.item.kind.is_type() && s.item.span.contains(offset))
            .map(|s| s.path.as_str())
    }

    fn judge(
        &self,
        tokens: &[Token<'_>],
        locals: &[LocalImport],
        i: usize,
        module: ModId,
        target: &Target,
    ) -> Verdict {
        let text = |at: Option<usize>| at.and_then(|at| tokens.get(at)).map_or("", |t| t.text);
        let previous = text(i.checked_sub(1));
        let next = text(Some(i + 1));

        if target.shape == Shape::Field && is_shorthand(tokens, i) {
            let ty = self.literal_type(tokens, locals, i, module);
            return if ty.is_some() && ty == target.owner {
                Verdict::Yes
            } else {
                Verdict::No
            };
        }

        // Definitions and bindings.
        let defines = matches!(
            previous,
            "fn" | "struct"
                | "enum"
                | "union"
                | "trait"
                | "type"
                | "mod"
                | "static"
        ) || (previous == "const" && !is_pointer(tokens, i - 1))
            || (previous == "mut" && !is_pointer(tokens, i - 1))
            // `let Foo { .. } = x` and `let Foo(x) = y` use `Foo`.
            || (previous == "let" && !matches!(next, "{" | "(" | "::"))
            || (previous == "!" && text(i.checked_sub(2)) == "macro_rules");
        if defines {
            return Verdict::No;
        }
        let is_macro = next == "!";
        let use_span = self.index.modules[module]
            .use_spans
            .iter()
            .any(|s| s.contains(tokens[i].offset))
            || locals.iter().any(|l| l.statement.contains(&i));
        let is_field_access = previous == ".";

        match target.shape {
            Shape::Macro => {
                if !(is_macro || use_span || previous == "::") {
                    return Verdict::No;
                }
            }
            _ if is_macro => return Verdict::No,
            // `name: value` names a field; `name: Type` binds a parameter.
            Shape::Field => {
                if is_field_access && next != "(" && next != "::" {
                    return self.judge_self_access(tokens, i, module, target);
                }
                let owner = target.owner.as_deref();
                if next == ":" && matches!(previous, "{" | ",") {
                    return match self.literal_type(tokens, locals, i, module) {
                        Some(ty) if Some(ty.as_str()) == owner => Verdict::Yes,
                        _ => Verdict::No,
                    };
                }
                return Verdict::No;
            }
            // `a::Name: Trait`, as some macros take, cannot declare `Name`.
            _ if next == ":" && previous != "::" && !in_where_clause(tokens, i) => {
                return Verdict::No;
            }
            Shape::Method { .. } if is_field_access => {
                // `x.lock` without a call is a field.
                if next != "(" && next != "::" {
                    return Verdict::No;
                }
                return self.judge_self_access(tokens, i, module, target);
            }
            _ if is_field_access => return Verdict::No,
            _ => {}
        }

        let path = if use_span {
            use_path(tokens, i)
        } else {
            plain_path(tokens, i)
        };
        let Some(path) = path else {
            // `<T as Trait>::name`, or a path cut off by something unusual.
            return match target.shape {
                Shape::Free | Shape::Macro => Verdict::No,
                _ => Verdict::Maybe,
            };
        };

        let is_fn = self.index.symbols[target.symbols[0]].item.kind == Kind::Fn;
        let mut shadowed = false;
        if target.shape == Shape::Free && is_fn && path.len() == 1 && !use_span {
            match local_binding(tokens, i) {
                Some(Local::Certain) => return Verdict::No,
                Some(Local::Possible) => shadowed = true,
                None => {}
            }
        }

        if matches!(target.shape, Shape::Free | Shape::Macro) {
            let found = if use_span {
                self.index.resolve(module, &path)
            } else {
                self.resolve_at(locals, i, module, &path)
            };
            // In `foo::bar`, `foo` is a module even if a function shares its name.
            let is_module = is_fn
                && next == "::"
                && text(Some(i + 2)) != "<"
                && found.hits.iter().any(|h| matches!(h, Res::Mod(_)));
            if is_module {
                return Verdict::No;
            }
            if found.rest == 0 && !found.hits.is_empty() {
                let hit = found
                    .hits
                    .iter()
                    .any(|h| matches!(h, Res::Sym(id) if target.symbols.contains(id)));
                return match hit {
                    true if shadowed => Verdict::Maybe,
                    true => Verdict::Yes,
                    false => Verdict::No,
                };
            }
            if found.rest > 0 {
                // An associated item of something in the workspace.
                return Verdict::No;
            }
            if target.shape == Shape::Macro {
                let visible = self.index.macros_in_crate(module, &target.name);
                let hit = path.len() == 1 && visible.iter().any(|id| target.symbols.contains(id));
                return if hit { Verdict::Yes } else { Verdict::Maybe };
            }
            // Lowercase and not called: almost always a local variable.
            if path.len() == 1 && is_fn && next != "(" {
                return Verdict::No;
            }
            return Verdict::Maybe;
        }

        // Associated items need a qualifier: `Mutex::lock`, `Self::lock`.
        if path.len() < 2 {
            let imported = target.shape == Shape::Variant
                && self.has_variant_glob(module, target.owner.as_deref());
            return if imported {
                Verdict::Maybe
            } else {
                Verdict::No
            };
        }
        let qualifier = &path[..path.len() - 1];
        let owner = target.owner.as_deref().unwrap_or("");
        let in_trait = matches!(target.shape, Shape::Method { in_trait: true });
        let ty = if qualifier == ["Self"] {
            self.self_type(module, tokens[i].offset).map(str::to_string)
        } else {
            let found = if use_span {
                self.index.resolve(module, qualifier)
            } else {
                self.resolve_at(locals, i, module, qualifier)
            };
            if found.hits.contains(&Res::External) {
                // Traits can be implemented for outside types.
                return if in_trait {
                    Verdict::Maybe
                } else {
                    Verdict::No
                };
            }
            if found.rest > 0 || found.hits.iter().any(|h| matches!(h, Res::Mod(_))) {
                return Verdict::No;
            }
            let mut types = found.hits.iter().filter_map(|h| match h {
                Res::Sym(id) => Some(*id),
                _ => None,
            });
            types.next().map(|id| {
                if self.index.symbols[id].path == owner {
                    owner.to_string()
                } else {
                    self.index.follow_alias(id)
                }
            })
        };
        match ty {
            Some(ty) if ty == owner => Verdict::Yes,
            Some(_) if in_trait => Verdict::Maybe,
            Some(_) => Verdict::No,
            // A type parameter, a prelude type, or something a macro made.
            None if in_trait => Verdict::Maybe,
            None => {
                let name = qualifier.last().map_or("", String::as_str);
                let same = owner.rsplit("::").next() == Some(name);
                if same { Verdict::Maybe } else { Verdict::No }
            }
        }
    }

    /// `receiver.name`. Only `self` has a type that is known without inference.
    fn judge_self_access(
        &self,
        tokens: &[Token<'_>],
        i: usize,
        module: ModId,
        target: &Target,
    ) -> Verdict {
        let on_self =
            i >= 2 && tokens[i - 2].text == "self" && (i < 3 || tokens[i - 3].text != "::");
        if !on_self {
            return Verdict::Maybe;
        }
        let Some(ty) = self.self_type(module, tokens[i].offset) else {
            return Verdict::Maybe;
        };
        if Some(ty) == target.owner.as_deref() {
            return Verdict::Yes;
        }
        // Another type with its own item of this name.
        let own = self
            .index
            .by_path
            .contains_key(&format!("{ty}::{}", target.name));
        let own_field = self.index.by_path.get(ty).into_iter().flatten().any(|id| {
            self.index.symbols[*id]
                .item
                .members
                .iter()
                .any(|m| m.name == target.name)
        });
        let is_field = target.shape == Shape::Field;
        if (is_field && own_field) || (!is_field && own) {
            Verdict::No
        } else {
            Verdict::Maybe
        }
    }

    /// Whether an item with visibility `vis`, defined in `home`, can be named in `from`.
    fn is_visible(&self, vis: Vis, home: ModId, from: ModId) -> bool {
        let modules = &self.index.modules;
        match vis {
            Vis::Public => true,
            Vis::Restricted => modules[home].root == modules[from].root,
            Vis::Private => {
                // `macro_rules!` and files outside the module tree do not follow this rule.
                let linked = self.index.files[modules[from].file].linked;
                !linked
                    || std::iter::successors(Some(from), |m| modules[*m].parent).any(|m| m == home)
            }
        }
    }

    /// Like `Index::resolve`, for a path at token `i`, where imports inside the function
    /// come before those of the module.
    fn resolve_at(
        &self,
        locals: &[LocalImport],
        i: usize,
        module: ModId,
        path: &[String],
    ) -> Resolved {
        let mut in_scope: Vec<&LocalImport> = locals
            .iter()
            .filter(|l| path.first() == Some(&l.alias) && l.applies_at(i))
            .collect();
        if in_scope.is_empty() {
            return self.index.resolve(module, path);
        }
        // Scopes around `i` are nested, so the one that starts last is the innermost.
        in_scope.sort_by_key(|l| std::cmp::Reverse(l.scope.start));
        // A name can mean a module, a function and a macro at once, and an import hides only
        // what it brings in itself: after `use crate::log;`, `log()` may be a function that
        // the module imports. So look further out for what is still missing.
        let mut hits: Vec<Res> = Vec::new();
        let mut hidden = Names::default();
        for scope in in_scope.chunk_by(|a, b| a.scope == b.scope) {
            let mut here = Names::default();
            for import in scope {
                let found = self.index.resolve(module, &import.path);
                if found.rest > 0 || found.hits.is_empty() {
                    // An enum variant, or something unknown. Go by this import alone.
                    let full = [&import.path[..], &path[1..]].concat();
                    return self.index.resolve(module, &full);
                }
                for hit in found.hits {
                    let names = self.names(hit);
                    if !hidden.covers(names) {
                        hits.push(hit);
                    }
                    here = here.with(names);
                }
            }
            hidden = hidden.with(here);
        }
        if path.len() == 1 {
            let outer = self.index.resolve(module, path);
            if outer.rest == 0 {
                let outer = outer.hits.into_iter();
                hits.extend(outer.filter(|h| !hidden.covers(self.names(*h))));
            }
            return Resolved { hits, rest: 0 };
        }
        // Only modules and types can come before `::`.
        if !hidden.types {
            return self.index.resolve(module, path);
        }
        let mut out = Resolved::default();
        for hit in hits.into_iter().filter(|h| self.names(*h).types) {
            match hit {
                Res::Mod(m) => {
                    let rest = [&["self".to_string()], &path[1..]].concat();
                    let found = self.index.resolve(m, &rest);
                    if out.hits.is_empty() || found.rest < out.rest {
                        out = found;
                    } else if found.rest == out.rest {
                        out.hits.extend(found.hits);
                    }
                }
                _ if out.hits.is_empty() => {
                    out = Resolved {
                        hits: vec![hit],
                        rest: if hit == Res::External {
                            0
                        } else {
                            path.len() - 1
                        },
                    };
                }
                _ => {}
            }
        }
        out
    }

    /// The kinds of name that `hit` takes up.
    fn names(&self, hit: Res) -> Names {
        let kind = match hit {
            Res::Mod(_) => Kind::Mod,
            Res::Sym(id) => self.index.symbols[id].item.kind,
            Res::External => {
                return Names {
                    types: true,
                    values: true,
                    macros: true,
                };
            }
        };
        Names {
            types: !matches!(kind, Kind::Fn | Kind::Const | Kind::Static | Kind::Macro),
            // `struct Foo;` and `struct Foo(u8);` are values too.
            values: matches!(kind, Kind::Fn | Kind::Const | Kind::Static | Kind::Struct),
            macros: kind == Kind::Macro,
        }
    }

    fn has_variant_glob(&self, module: ModId, owner: Option<&str>) -> bool {
        let uses = self.index.modules[module].uses.iter();
        uses.filter(|u| u.glob || u.path.len() > 1).any(|u| {
            let path = if u.glob { &u.path[..] } else { &u.path[..u.path.len() - 1] };
            let found = self.index.resolve(module, path);
            found.rest == 0
                && found.hits.iter().any(|h| {
                    matches!(h, Res::Sym(id) if Some(self.index.symbols[*id].path.as_str()) == owner)
                })
        })
    }

    /// Type named before the `{` that encloses `Type { name: … }`.
    fn literal_type(
        &self,
        tokens: &[Token<'_>],
        locals: &[LocalImport],
        i: usize,
        module: ModId,
    ) -> Option<String> {
        let open = enclosing_brace(tokens, i)?;
        let mut last = open.checked_sub(1)?;
        if tokens[last].text == ">" {
            last = skip_angles(tokens, last)?.checked_sub(1)?;
            if tokens[last].text == "::" {
                last = last.checked_sub(1)?;
            }
        }
        if tokens[last].kind != TokenKind::Word {
            return None;
        }
        // `struct Foo { name: T }` declares the field.
        let path = plain_path(tokens, last)?;
        let before = last
            .checked_sub(1 + 2 * (path.len() - 1))
            .map(|b| tokens[b].text);
        if matches!(before, Some("struct" | "union" | "enum")) {
            return None;
        }
        // `fn f() -> Foo { name }` returns a variable.
        let mut start = last.saturating_sub(2 * (path.len() - 1));
        while start > 0
            && (matches!(tokens[start - 1].text, "&" | "mut" | "dyn")
                || tokens[start - 1].text.starts_with('\''))
        {
            start -= 1;
        }
        if start > 0 && tokens[start - 1].text == "->" {
            return None;
        }
        if path == ["Self"] {
            return self.self_type(module, tokens[i].offset).map(str::to_string);
        }
        let found = self.resolve_at(locals, i, module, &path);
        found.hits.iter().find_map(|h| match h {
            Res::Sym(id) if found.rest == 0 => Some(self.index.follow_alias(*id)),
            _ => None,
        })
    }
}

/// One name from a `use` inside a function or other block. Positions are token indexes.
struct LocalImport {
    alias: String,
    path: Vec<String>,
    statement: Range<usize>,
    /// The block it applies to.
    scope: Range<usize>,
    /// Modules in that block, which do not see its imports.
    modules: Vec<Range<usize>>,
}

/// Rust keeps types, values and macros apart, so one name can stand for one of each.
#[derive(Debug, Default, Clone, Copy)]
struct Names {
    types: bool,
    values: bool,
    macros: bool,
}

impl Names {
    fn with(self, other: Names) -> Names {
        Names {
            types: self.types || other.types,
            values: self.values || other.values,
            macros: self.macros || other.macros,
        }
    }

    fn covers(self, other: Names) -> bool {
        (self.types || !other.types)
            && (self.values || !other.values)
            && (self.macros || !other.macros)
    }
}

impl LocalImport {
    fn applies_at(&self, i: usize) -> bool {
        self.scope.contains(&i) && !self.modules.iter().any(|m| m.contains(&i))
    }
}

/// The imports written inside braces. This includes those of inline modules, where they
/// say the same as the module itself.
fn local_imports(tokens: &[Token<'_>]) -> Vec<LocalImport> {
    let mut out = Vec::new();
    for (i, token) in tokens.iter().enumerate() {
        // Not `impl Trait + use<'a>`.
        if token.kind != TokenKind::Word
            || token.text != "use"
            || tokens.get(i + 1).is_none_or(|t| t.text == "<")
        {
            continue;
        }
        let Some(open) = enclosing_brace(tokens, i) else {
            continue;
        };
        // Without its `;`, as while typing, there is no telling where it ends.
        let in_tree = |t: &Token<'_>| match t.kind {
            TokenKind::Word => !matches!(t.text, "use" | "let" | "fn" | "return"),
            TokenKind::Punct => matches!(t.text, "::" | "{" | "}" | "," | "*"),
            TokenKind::Literal => false,
        };
        let end = (i + 1..tokens.len()).find(|at| !in_tree(&tokens[*at]));
        let Some(end) = end.filter(|end| tokens[*end].text == ";") else {
            continue;
        };
        let statement = i..end;
        let mut names = Vec::new();
        import_tree(&tokens[i + 1..statement.end], &[], &mut names);
        let scope = open..closing_brace(tokens, open);
        let modules: Vec<Range<usize>> = (scope.start + 1..scope.end)
            .filter(|at| tokens[*at].text == "{" && *at >= 2 && tokens[at - 2].text == "mod")
            .map(|at| at..closing_brace(tokens, at))
            .collect();
        out.extend(names.into_iter().map(|(alias, path)| LocalImport {
            alias,
            path,
            statement: statement.clone(),
            scope: scope.clone(),
            modules: modules.clone(),
        }));
    }
    out
}

/// Reads `a::b as c` or `a::{b, c::d}`. Globs are left out.
fn import_tree(tokens: &[Token<'_>], prefix: &[String], out: &mut Vec<(String, Vec<String>)>) {
    let mut path = prefix.to_vec();
    let mut alias = None;
    let mut at = 0;
    while let Some(token) = tokens.get(at) {
        match token.text {
            // `::a::b` starts outside the crate.
            "::" if path.is_empty() => path.push(String::new()),
            "::" => {}
            "as" => {
                alias = tokens.get(at + 1).map(|t| t.text.to_string());
                break;
            }
            "{" => {
                let end = closing_brace(tokens, at);
                let mut depth = 0usize;
                let inside = tokens.get(at + 1..end).unwrap_or_default();
                for part in inside.split(|t| {
                    match t.text {
                        "{" => depth += 1,
                        "}" => depth = depth.saturating_sub(1),
                        _ => {}
                    }
                    depth == 0 && t.text == ","
                }) {
                    import_tree(part, &path, out);
                }
                return;
            }
            text if token.kind == TokenKind::Word => path.push(text.to_string()),
            _ => return,
        }
        at += 1;
    }
    // `a::b::{self}` imports `b`.
    if path.len() > 1 && path.last().is_some_and(|s| s == "self") {
        path.pop();
    }
    if let Some(last) = path.last().filter(|_| !tokens.is_empty()) {
        out.push((alias.unwrap_or_else(|| last.clone()), path));
    }
}

/// Index of the `}` that closes the `{` at `open`, or the end.
fn closing_brace(tokens: &[Token<'_>], open: usize) -> usize {
    let mut depth = 0usize;
    for (at, token) in tokens.iter().enumerate().skip(open) {
        match token.text {
            "{" => depth += 1,
            "}" => {
                depth -= 1;
                if depth == 0 {
                    return at;
                }
            }
            _ => {}
        }
    }
    tokens.len()
}

/// Whether the `const` or `mut` at `i` belongs to a pointer or reference, as in `*const T`,
/// `&mut T`, `&'a mut T` and `&raw const X`, rather than to a new name.
fn is_pointer(tokens: &[Token<'_>], i: usize) -> bool {
    let before = i.checked_sub(1).map_or("", |b| tokens[b].text);
    matches!(before, "&" | "*" | "raw") || before.starts_with('\'')
}

/// Whether `i` is the `name` of `Foo { name }` or `Foo { ref mut name, .. }`. Blocks look the
/// same, so the caller has to check what is before the brace.
fn is_shorthand(tokens: &[Token<'_>], i: usize) -> bool {
    let before = tokens[..i]
        .iter()
        .rfind(|t| !matches!(t.text, "ref" | "mut"))
        .map_or("", |t| t.text);
    let next = tokens.get(i + 1).map_or("", |t| t.text);
    matches!(before, "{" | ",") && matches!(next, "}" | ",")
}

/// Whether `i` comes after a `where` that no body or `;` has ended.
fn in_where_clause(tokens: &[Token<'_>], i: usize) -> bool {
    tokens[..i]
        .iter()
        .rev()
        .take_while(|t| !matches!(t.text, "{" | "}" | ";"))
        .any(|t| t.text == "where")
}

/// A local variable that the name at a token may stand for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Local {
    Certain,
    /// Its scope may have ended before the token.
    Possible,
}

/// Looks back through the function around `i` for a variable with the name at `i`.
fn local_binding(tokens: &[Token<'_>], i: usize) -> Option<Local> {
    let name = tokens[i].text;
    if binding_at(tokens, i).is_some() {
        return Some(Local::Certain);
    }
    let mut possible = None;
    // Blocks that end before `i`; what they declare is out of reach.
    let mut closed = 0usize;
    // A `let` takes effect after its `;`, so `let x = x();` calls the function.
    let mut after_statement = false;
    // Whether the walk has just left a body, so that parameters of its function apply. Those
    // of a function that merely comes earlier in the file do not.
    let mut in_body = false;
    let mut brackets = 0usize;
    for at in (0..i).rev() {
        match tokens[at].text {
            "}" => {
                in_body &= closed > 0;
                closed += 1;
            }
            "{" if closed > 0 => closed -= 1,
            "{" => (after_statement, in_body) = (false, true),
            "]" => brackets += 1,
            "[" => brackets = brackets.saturating_sub(1),
            ";" if closed == 0 && brackets == 0 => (after_statement, in_body) = (true, false),
            // The value of a constant cannot use the variables around it.
            "const" | "static" if closed == 0 && !after_statement && is_constant(tokens, at) => {
                break;
            }
            // The start of the function, unless it is a type such as `fn(u8)`.
            "fn" if closed == 0 && tokens[at + 1].kind == TokenKind::Word => break,
            text if text == name && closed == 0 && tokens[at].kind == TokenKind::Word => {
                match binding_at(tokens, at) {
                    Some(Binding::Let) if after_statement => return Some(Local::Certain),
                    Some(Binding::Parameter) if in_body => return Some(Local::Certain),
                    Some(Binding::Let | Binding::Parameter) | None => {}
                    Some(Binding::Closure | Binding::Pattern) => possible = Some(Local::Possible),
                }
            }
            _ => {}
        }
    }
    possible
}

/// Whether the `const` or `static` at `i` starts an item, unlike those in `*const T`,
/// `const fn` and `const { … }`.
fn is_constant(tokens: &[Token<'_>], i: usize) -> bool {
    let next = tokens.get(i + 1).map_or("", |t| t.text);
    !is_pointer(tokens, i)
        && !matches!(
            next,
            "fn" | "unsafe" | "async" | "extern" | "move" | "{" | "|"
        )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Binding {
    /// `let name` or `let mut name`.
    Let,
    /// `fn f(name: T)`.
    Parameter,
    /// `|name|`.
    Closure,
    /// Part of a pattern after `let` or `for`, or before `=>`.
    Pattern,
}

/// Whether the name at `i` declares a variable rather than using one.
fn binding_at(tokens: &[Token<'_>], i: usize) -> Option<Binding> {
    let text = |at: Option<usize>| at.and_then(|at| tokens.get(at)).map_or("", |t| t.text);
    let previous = text(i.checked_sub(1));
    let next = text(Some(i + 1));
    let is_mut = previous == "mut" && !is_pointer(tokens, i - 1);
    let before = if is_mut {
        text(i.checked_sub(2))
    } else {
        previous
    };
    if before == "let" {
        return Some(Binding::Let);
    }
    if is_closure_parameter(tokens, i) {
        return Some(Binding::Closure);
    }
    // Not `Foo { a: 1, name: 2 }` or the type `fn(name: T)`.
    let opens_parameters = |open: usize| {
        tokens[open].text == "(" && open.checked_sub(1).is_none_or(|b| tokens[b].text != "fn")
    };
    if next == ":"
        && matches!(before, "(" | ",")
        && enclosing_bracket(tokens, i).is_some_and(opens_parameters)
    {
        return Some(Binding::Parameter);
    }
    if is_mut || previous == "ref" || next == "@" {
        return Some(Binding::Pattern);
    }
    if matches!(next, "(" | "::" | ".") {
        return None;
    }
    // `let (a, name) = …` and `for (a, name) in …`
    let mut in_braces = false;
    for at in (0..i).rev() {
        match tokens[at].text {
            "let" => return Some(Binding::Pattern),
            // Not `impl Foo for Bar { fn f() { name } }`.
            "for" if !in_braces => return Some(Binding::Pattern),
            "{" => in_braces = true,
            "=" | "=>" | "==" | ";" | "}" | "in" | "if" | "." | "fn" | "->" | "for" => break,
            _ => {}
        }
    }
    is_arm_pattern(tokens, i).then_some(Binding::Pattern)
}

/// Whether `i` is in `|a, name: T|`, and not in `a | name | b`.
fn is_closure_parameter(tokens: &[Token<'_>], i: usize) -> bool {
    let inside = |t: &Token<'_>| {
        t.kind == TokenKind::Word
            || matches!(t.text, "," | ":" | "::" | "&" | "(" | ")" | "<" | ">")
    };
    let Some(open) = tokens[..i].iter().rposition(|t| !inside(t)) else {
        return false;
    };
    let close = tokens[i + 1..].iter().find(|t| !inside(t));
    if tokens[open].text != "|" || close.is_none_or(|t| t.text != "|") {
        return false;
    }
    // A bitwise or has a value on its left.
    open.checked_sub(1).is_none_or(|b| {
        let t = tokens[b];
        match t.kind {
            TokenKind::Word => matches!(t.text, "move" | "return" | "else" | "async" | "static"),
            TokenKind::Literal => false,
            TokenKind::Punct => !matches!(t.text, ")" | "]" | "}" | "?" | "|"),
        }
    })
}

/// Whether `i` is in the pattern of a match arm, such as `Some(name) =>`.
fn is_arm_pattern(tokens: &[Token<'_>], i: usize) -> bool {
    // How far the brackets around `i` have been closed, and whether the last token closed one.
    let (mut depth, mut outermost, mut closes) = (0i32, 0i32, true);
    let mut rest = tokens[i + 1..].iter();
    while let Some(token) = rest.next() {
        match token.text {
            "=>" => return closes,
            "if" if closes => {
                // A guard leads to `=>`; an `if` after a block leads to another block.
                let end = rest.find(|t| matches!(t.text, "=>" | "{" | ";"));
                return end.is_some_and(|t| t.text == "=>");
            }
            ";" | "=" | "." => return false,
            "(" | "[" | "{" => {
                depth += 1;
                closes = false;
            }
            ")" | "]" | "}" => {
                depth -= 1;
                closes = depth < outermost;
                outermost = outermost.min(depth);
            }
            _ => closes = false,
        }
    }
    false
}

/// Segments of the path ending at token `i`, or `None` when its start is not a plain name.
fn plain_path(tokens: &[Token<'_>], i: usize) -> Option<Vec<String>> {
    let mut out = vec![tokens[i].text.to_string()];
    let mut at = i;
    while at >= 1 && tokens[at - 1].text == "::" {
        let Some(mut before) = at.checked_sub(2) else {
            out.push(String::new());
            break;
        };
        // `Vec::<T>::new` and `Vec<T>::new`
        if tokens[before].text == ">" {
            before = skip_angles(tokens, before)?.checked_sub(1)?;
            if tokens[before].text == "::" {
                before = before.checked_sub(1)?;
            }
            if tokens[before].kind != TokenKind::Word {
                return None;
            }
        }
        // `return ::a::b` and `(::a::b)` start at the root.
        let word = tokens[before];
        if word.kind != TokenKind::Word
            || matches!(
                word.text,
                "return" | "in" | "as" | "use" | "pub" | "impl" | "for" | "dyn"
            )
        {
            out.push(String::new());
            break;
        }
        out.push(word.text.to_string());
        at = before;
    }
    out.reverse();
    Some(out)
}

/// Like `plain_path`, but follows `use a::{b::{name}}` outwards.
fn use_path(tokens: &[Token<'_>], i: usize) -> Option<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    // `use a::b as name` binds a new name.
    if i >= 1 && tokens[i - 1].text == "as" {
        return None;
    }
    let mut at = i;
    loop {
        out.push(tokens[at].text.to_string());
        let mut before = at.checked_sub(1)?;
        if tokens[before].text != "::" {
            if !matches!(tokens[before].text, "{" | ",") {
                break;
            }
            before = enclosing_brace(tokens, at)?.checked_sub(1)?;
            if tokens[before].text != "::" {
                break;
            }
        }
        match before.checked_sub(1) {
            Some(b) if tokens[b].kind == TokenKind::Word && tokens[b].text != "use" => at = b,
            _ => {
                out.push(String::new());
                break;
            }
        }
    }
    out.reverse();
    if out.len() > 1 && out.last().is_some_and(|s| s == "self") {
        out.pop();
    }
    Some(out)
}

/// Index of the `<` matching the `>` at `close`.
fn skip_angles(tokens: &[Token<'_>], close: usize) -> Option<usize> {
    let mut depth = 0;
    for at in (0..=close).rev() {
        match tokens[at].text {
            ">" => depth += 1,
            "<" => {
                depth -= 1;
                if depth == 0 {
                    return Some(at);
                }
            }
            ";" | "{" | "}" => return None,
            _ => {}
        }
    }
    None
}

/// Index of the innermost `{` still open at `i`, unless a `(` or `[` is opened after it.
fn enclosing_brace(tokens: &[Token<'_>], i: usize) -> Option<usize> {
    enclosing_bracket(tokens, i).filter(|open| tokens[*open].text == "{")
}

/// Index of the innermost bracket of any kind still open at `i`.
fn enclosing_bracket(tokens: &[Token<'_>], i: usize) -> Option<usize> {
    let mut depth = 0;
    for at in (0..i).rev() {
        match tokens[at].text {
            "}" | ")" | "]" => depth += 1,
            "{" | "(" | "[" if depth > 0 => depth -= 1,
            "{" | "(" | "[" => return Some(at),
            _ => {}
        }
    }
    None
}
