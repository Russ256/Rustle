//! Turns Rust source into items. The only module that uses `ra_ap_syntax`.

use ra_ap_syntax::{
    AstNode, Edition, NodeOrToken, SourceFile, SyntaxElement, SyntaxKind, SyntaxNode,
    ast::{self, HasAttrs, HasModuleItem, HasName, HasVisibility},
};

use crate::symbol::*;

const MAX_MACRO_DEPTH: usize = 8;

pub fn parse_file(text: &str, edition: &str) -> ParsedFile {
    let edition = parse_edition(edition);
    let tree = SourceFile::parse(text, edition).tree();
    let lines = LineIndex::new(text);
    let mut ctx = Ctx {
        lines: &lines,
        edition,
        base: 0,
        file_end: text.len(),
        depth: 0,
    };
    let attrs = Attrs::read(tree.attrs(), true);
    let mut scope = Scope {
        span: Span {
            start: 0,
            end: text.len(),
        },
        ..Scope::default()
    };
    scope.doc = docs(tree.doc_comments(), true);
    let inherited = Inherited {
        is_test: attrs.is_test,
        via_macro: None,
        cfg: vec![],
    };
    ctx.items(tree.items(), &mut scope, &inherited);
    ParsedFile {
        scope,
        cfg: attrs.cfg,
        is_test: attrs.is_test,
        lines: lines.starts.len(),
    }
}

/// All tokens of a file, looking inside macro arguments too.
pub fn tokens<'a>(text: &'a str, edition: &str) -> Vec<Token<'a>> {
    let edition = parse_edition(edition);
    let root = SourceFile::parse(text, edition).syntax_node();
    let mut out: Vec<Token<'a>> = Vec::new();
    for token in root
        .descendants_with_tokens()
        .filter_map(NodeOrToken::into_token)
    {
        let kind = token.kind();
        if kind.is_trivia() {
            continue;
        }
        let start = usize::from(token.text_range().start());
        let end = usize::from(token.text_range().end());
        let Some(slice) = text.get(start..end) else {
            continue;
        };
        if kind == SyntaxKind::IDENT || kind.is_keyword(edition) {
            let slice = slice.strip_prefix("r#").unwrap_or(slice);
            out.push(Token {
                kind: TokenKind::Word,
                text: slice,
                offset: end - slice.len(),
            });
        } else if kind.is_punct() {
            // Macro arguments hold single-character tokens where parsed code holds
            // joined ones, so split everything and join the few that matter.
            for (i, c) in slice.char_indices() {
                let offset = start + i;
                if let Some(prev) = out.last_mut()
                    && prev.kind == TokenKind::Punct
                    && prev.text.len() == 1
                    && prev.offset + 1 == offset
                    && matches!(
                        (prev.text, c),
                        (":", ':') | (".", '.') | ("-", '>') | ("=", '>') | ("=", '=') | ("!", '=')
                    )
                {
                    prev.text = &text[prev.offset..offset + 1];
                    continue;
                }
                out.push(Token {
                    kind: TokenKind::Punct,
                    text: &text[offset..offset + c.len_utf8()],
                    offset,
                });
            }
        } else {
            out.push(Token {
                kind: TokenKind::Literal,
                text: slice,
                offset: start,
            });
        }
    }
    out
}

fn parse_edition(edition: &str) -> Edition {
    match edition {
        "2015" => Edition::Edition2015,
        "2018" => Edition::Edition2018,
        "2021" => Edition::Edition2021,
        _ => Edition::Edition2024,
    }
}

pub struct LineIndex {
    starts: Vec<usize>,
}

impl LineIndex {
    pub fn new(text: &str) -> Self {
        let mut starts = vec![0];
        starts.extend(
            text.bytes()
                .enumerate()
                .filter(|(_, b)| *b == b'\n')
                .map(|(i, _)| i + 1),
        );
        // A trailing newline ends the last line; it does not start another.
        if starts.len() > 1 && starts.last() == Some(&text.len()) {
            starts.pop();
        }
        LineIndex { starts }
    }

    /// 1-based line number.
    pub fn line(&self, offset: usize) -> usize {
        self.starts.partition_point(|s| *s <= offset).max(1)
    }
}

/// What an item takes from the module, impl or macro around it.
#[derive(Clone)]
struct Inherited {
    is_test: bool,
    via_macro: Option<String>,
    cfg: Vec<String>,
}

struct Ctx<'a> {
    lines: &'a LineIndex,
    edition: Edition,
    /// Added to node offsets; non-zero when parsing the inside of a macro call.
    base: usize,
    file_end: usize,
    depth: usize,
}

impl Ctx<'_> {
    fn span(&self, node: &SyntaxNode) -> Span {
        let range = node.text_range();
        self.offset_span(range.start().into(), range.end().into())
    }

    fn offset_span(&self, start: usize, end: usize) -> Span {
        Span {
            start: (self.base + start).min(self.file_end),
            end: (self.base + end).min(self.file_end),
        }
    }

    fn line(&self, offset: usize) -> usize {
        self.lines.line((self.base + offset).min(self.file_end))
    }

    fn items(
        &mut self,
        items: impl Iterator<Item = ast::Item>,
        scope: &mut Scope,
        inherited: &Inherited,
    ) {
        for item in items {
            self.item(item, scope, inherited);
        }
    }

    fn item(&mut self, item: ast::Item, scope: &mut Scope, inherited: &Inherited) {
        match item {
            ast::Item::Fn(it) => scope.items.extend(self.function(&it, inherited)),
            ast::Item::Const(it) => scope.items.extend(self.constant(&it, inherited)),
            ast::Item::TypeAlias(it) => scope.items.extend(self.type_alias(&it, inherited)),
            ast::Item::Static(it) => {
                let sig = value_signature(it.syntax());
                scope
                    .items
                    .extend(self.make(Kind::Static, &it, sig, inherited));
            }
            ast::Item::Struct(it) => {
                let sig = signature(it.syntax(), &[SyntaxKind::RECORD_FIELD_LIST]);
                let mut made = self.make(Kind::Struct, &it, sig, inherited);
                if let Some(item) = &mut made
                    && let Some(ast::FieldList::RecordFieldList(list)) = it.field_list()
                {
                    item.members = self.fields(&list);
                }
                scope.items.extend(made);
            }
            ast::Item::Union(it) => {
                let sig = signature(it.syntax(), &[SyntaxKind::RECORD_FIELD_LIST]);
                let mut made = self.make(Kind::Union, &it, sig, inherited);
                if let Some(item) = &mut made
                    && let Some(list) = it.record_field_list()
                {
                    item.members = self.fields(&list);
                }
                scope.items.extend(made);
            }
            ast::Item::Enum(it) => {
                let sig = signature(it.syntax(), &[SyntaxKind::VARIANT_LIST]);
                let mut made = self.make(Kind::Enum, &it, sig, inherited);
                if let Some(item) = &mut made {
                    item.members = it
                        .variant_list()
                        .into_iter()
                        .flat_map(|list| list.variants())
                        .filter_map(|v| self.member(&v, Vis::Public, true))
                        .collect();
                }
                scope.items.extend(made);
            }
            ast::Item::Trait(it) => {
                let sig = signature(it.syntax(), &[SyntaxKind::ASSOC_ITEM_LIST]);
                let mut made = self.make(Kind::Trait, &it, sig, inherited);
                if let Some(item) = &mut made
                    && let Some(list) = it.assoc_item_list()
                {
                    let inner = Inherited {
                        is_test: item.is_test,
                        via_macro: item.via_macro.clone(),
                        cfg: item.cfg.clone(),
                    };
                    item.assoc = self.assoc_items(&list, &inner);
                    for assoc in &mut item.assoc {
                        assoc.vis = item.vis;
                    }
                }
                scope.items.extend(made);
            }
            ast::Item::MacroRules(it) => {
                let sig = it
                    .name()
                    .map(|n| format!("macro_rules! {}", n.text()))
                    .unwrap_or_default();
                let mut made = self.make(Kind::Macro, &it, sig, inherited);
                if let Some(item) = &mut made
                    && item.macro_export
                {
                    item.vis = Vis::Public;
                }
                scope.items.extend(made);
            }
            ast::Item::MacroDef(it) => {
                let sig = it
                    .name()
                    .map(|n| format!("macro {}", n.text()))
                    .unwrap_or_default();
                scope
                    .items
                    .extend(self.make(Kind::Macro, &it, sig, inherited));
            }
            ast::Item::Module(it) => self.module(&it, scope, inherited),
            ast::Item::Impl(it) => {
                let made = self.impl_block(&it, inherited);
                scope.impls.push(made);
            }
            ast::Item::Use(it) => {
                scope.use_spans.push(self.span(it.syntax()));
                let vis = visibility(&it);
                if let Some(tree) = it.use_tree() {
                    self.use_tree(&tree, &[], vis, scope);
                }
            }
            ast::Item::ExternCrate(it) => {
                let Some(name) = it.name_ref().map(|n| clean_ident(n.text())) else {
                    return;
                };
                let alias = it
                    .rename()
                    .and_then(|r| r.name())
                    .map(|n| clean_ident(n.text()));
                scope.uses.push(UseEntry {
                    alias: alias.unwrap_or_else(|| name.clone()),
                    path: if name == "self" {
                        vec!["crate".into()]
                    } else {
                        vec!["".into(), name]
                    },
                    glob: false,
                    vis: visibility(&it),
                    line: self.line(it.syntax().text_range().start().into()),
                });
            }
            ast::Item::ExternBlock(it) => {
                let attrs = Attrs::read(it.attrs(), false);
                let inner = inherit(inherited, &attrs);
                for item in it
                    .extern_item_list()
                    .into_iter()
                    .flat_map(|l| l.extern_items())
                {
                    let item = match item {
                        ast::ExternItem::Fn(it) => ast::Item::Fn(it),
                        ast::ExternItem::Static(it) => ast::Item::Static(it),
                        ast::ExternItem::TypeAlias(it) => ast::Item::TypeAlias(it),
                        ast::ExternItem::MacroCall(it) => ast::Item::MacroCall(it),
                    };
                    self.item(item, scope, &inner);
                }
            }
            ast::Item::MacroCall(it) => self.macro_call(&it, scope, inherited),
            ast::Item::AsmExpr(_) => {}
        }
    }

    fn function(&self, it: &ast::Fn, inherited: &Inherited) -> Option<Item> {
        let sig = signature(it.syntax(), &[SyntaxKind::BLOCK_EXPR]);
        let mut item = self.make(Kind::Fn, it, sig, inherited)?;
        item.has_body = it.body().is_some();
        Some(item)
    }

    fn constant(&self, it: &ast::Const, inherited: &Inherited) -> Option<Item> {
        self.make(Kind::Const, it, value_signature(it.syntax()), inherited)
    }

    fn type_alias(&self, it: &ast::TypeAlias, inherited: &Inherited) -> Option<Item> {
        let mut item = self.make(Kind::Type, it, signature(it.syntax(), &[]), inherited)?;
        // Not through references: `type A = &B` does not have `B`'s associated items.
        item.alias_of = it
            .ty()
            .filter(|t| matches!(t, ast::Type::PathType(_)))
            .as_ref()
            .and_then(type_path);
        Some(item)
    }

    fn make<N: HasName + HasAttrs + HasVisibility>(
        &self,
        kind: Kind,
        node: &N,
        signature: String,
        inherited: &Inherited,
    ) -> Option<Item> {
        // `const _: () = …` has no name.
        let name = clean_ident(node.name()?.text());
        let attrs = Attrs::read(node.attrs(), false);
        let inner = inherit(inherited, &attrs);
        let range = node.syntax().text_range();
        let head = head_offset(node.syntax());
        Some(Item {
            kind,
            name,
            vis: visibility(node),
            signature,
            doc: docs(node.doc_comments(), false),
            cfg: inner.cfg,
            is_test: inner.is_test || (kind == Kind::Fn && attrs.test_fn),
            via_macro: inner.via_macro,
            macro_export: attrs.macro_export,
            span: self.span(node.syntax()),
            line: self.line(head),
            start_line: self.line(range.start().into()),
            end_line: self.line(usize::from(range.end()).saturating_sub(1)),
            has_body: false,
            alias_of: None,
            members: vec![],
            assoc: vec![],
        })
    }

    fn fields(&self, list: &ast::RecordFieldList) -> Vec<Member> {
        list.fields()
            .filter_map(|f| self.member(&f, visibility(&f), false))
            .collect()
    }

    fn member<N: HasName>(&self, node: &N, vis: Vis, is_variant: bool) -> Option<Member> {
        Some(Member {
            name: clean_ident(node.name()?.text()),
            is_variant,
            vis,
            signature: signature(node.syntax(), &[]),
            line: self.line(head_offset(node.syntax())),
        })
    }

    fn module(&mut self, it: &ast::Module, scope: &mut Scope, inherited: &Inherited) {
        let sig = signature(it.syntax(), &[SyntaxKind::ITEM_LIST]);
        let Some(mut item) = self.make(Kind::Mod, it, sig, inherited) else {
            return;
        };
        let mut attrs = Attrs::read(it.attrs(), false);
        let inline = it.item_list().map(|list| {
            // `#![cfg(test)]` can also sit inside the braces.
            let inner_attrs = Attrs::read(list.attrs(), true);
            item.is_test |= inner_attrs.is_test;
            item.cfg.extend(inner_attrs.cfg);
            attrs.paths.extend(inner_attrs.paths);
            let mut inner = Scope {
                span: item.span,
                ..Scope::default()
            };
            inner.doc = docs(list.doc_comments(), true);
            let inherited = Inherited {
                is_test: item.is_test,
                via_macro: item.via_macro.clone(),
                // The module's own cfg is added when the module tree is built.
                cfg: vec![],
            };
            self.items(list.items(), &mut inner, &inherited);
            inner
        });
        scope.mods.push(ModDecl {
            item,
            inline,
            path_attrs: attrs.paths,
            has_unconditional_path: attrs.has_unconditional_path,
        });
    }

    fn impl_block(&mut self, it: &ast::Impl, inherited: &Inherited) -> ImplBlock {
        let attrs = Attrs::read(it.attrs(), false);
        let inner = inherit(inherited, &attrs);
        let items = it
            .assoc_item_list()
            .map(|list| self.assoc_items(&list, &inner))
            .unwrap_or_default();
        let self_ty = it.self_ty();
        let trait_ = it.trait_();
        let range = it.syntax().text_range();
        ImplBlock {
            header: signature(it.syntax(), &[SyntaxKind::ASSOC_ITEM_LIST]),
            self_path: self_ty.as_ref().and_then(type_path),
            self_text: self_ty.map(|t| flat_text(t.syntax())).unwrap_or_default(),
            trait_path: trait_.as_ref().and_then(type_path),
            trait_text: trait_.map(|t| flat_text(t.syntax())),
            cfg: inner.cfg,
            is_test: inner.is_test,
            via_macro: inner.via_macro,
            span: self.span(it.syntax()),
            line: self.line(head_offset(it.syntax())),
            end_line: self.line(usize::from(range.end()).saturating_sub(1)),
            items,
        }
    }

    fn assoc_items(&mut self, list: &ast::AssocItemList, inherited: &Inherited) -> Vec<Item> {
        let mut out = Vec::new();
        for item in list.assoc_items() {
            match item {
                ast::AssocItem::Fn(it) => out.extend(self.function(&it, inherited)),
                ast::AssocItem::Const(it) => out.extend(self.constant(&it, inherited)),
                ast::AssocItem::TypeAlias(it) => out.extend(self.type_alias(&it, inherited)),
                ast::AssocItem::MacroCall(it) => {
                    let Some((name, body, start)) = macro_parts(&it) else {
                        continue;
                    };
                    if self.depth >= MAX_MACRO_DEPTH {
                        continue;
                    }
                    let attrs = Attrs::read(it.attrs(), false);
                    let inherited = via(&inherit(inherited, &attrs), &name, None);
                    if let Some(items) = self.assoc_body(&body, start, &inherited) {
                        out.extend(items);
                        continue;
                    }
                    let Some(tree) = it.token_tree() else {
                        continue;
                    };
                    for block in blocks(&name, &inside(&tree)) {
                        let inherited = via(&inherited, &name, block.cfg);
                        let items = self.assoc_body(&block.body, block.start, &inherited);
                        out.extend(items.into_iter().flatten());
                    }
                }
            }
        }
        out
    }

    /// Reads `body`, found at `start`, as the inside of an impl. `None` if it is something else.
    fn assoc_body(&mut self, body: &str, start: usize, inherited: &Inherited) -> Option<Vec<Item>> {
        const WRAP: &str = "impl X{";
        let parsed = SourceFile::parse(&format!("{WRAP}{body}}}"), self.edition);
        if !parsed.errors().is_empty() {
            return None;
        }
        let list = parsed.tree().items().find_map(|item| match item {
            ast::Item::Impl(it) => it.assoc_item_list(),
            _ => None,
        })?;
        // The body always follows at least `name!{`, but guard the subtraction.
        let base = (self.base + start).checked_sub(WRAP.len())?;
        Some(self.nested(base, |ctx| ctx.assoc_items(&list, inherited)))
    }

    fn nested<T>(&mut self, base: usize, f: impl FnOnce(&mut Self) -> T) -> T {
        let old = std::mem::replace(&mut self.base, base);
        self.depth += 1;
        let out = f(self);
        self.depth -= 1;
        self.base = old;
        out
    }

    /// Items written inside a macro's arguments, as in `cfg_rt! { pub fn spawn() {} }`.
    fn macro_call(&mut self, it: &ast::MacroCall, scope: &mut Scope, inherited: &Inherited) {
        if self.depth >= MAX_MACRO_DEPTH {
            return;
        }
        let Some((name, body, start)) = macro_parts(it) else {
            return;
        };
        let attrs = Attrs::read(it.attrs(), false);
        let inherited = via(&inherit(inherited, &attrs), &name, None);

        // Most such macros take plain items.
        let parsed = SourceFile::parse(&body, self.edition);
        if parsed.errors().is_empty() {
            self.nested(self.base + start, |ctx| {
                ctx.items(parsed.tree().items(), scope, &inherited)
            });
            return;
        }

        let Some(tree) = it.token_tree() else { return };
        let elements = inside(&tree);
        for block in blocks(&name, &elements) {
            let parsed = SourceFile::parse(&block.body, self.edition);
            // Other macros can hold anything in braces, so only believe what is clearly items.
            if name != "cfg_if" && !parsed.errors().is_empty() {
                continue;
            }
            let inherited = via(&inherited, &name, block.cfg);
            self.nested(self.base + block.start, |ctx| {
                ctx.items(parsed.tree().items(), scope, &inherited)
            });
        }
        if name == "cfg_if" {
            return;
        }

        // `bitflags! { pub struct Flags: u32 { … } }`, `lazy_static! { static ref X: T = …; }`
        self.scan_declarations(&elements, scope, &inherited);
    }

    /// Finds `keyword Name` pairs in macro input that is not valid Rust.
    fn scan_declarations(
        &self,
        elements: &[SyntaxElement],
        scope: &mut Scope,
        inherited: &Inherited,
    ) {
        let mut statement: Vec<&SyntaxElement> = Vec::new();
        let mut has_equals = false;
        for element in elements {
            let kind = element.kind();
            if statement.is_empty() && kind == SyntaxKind::WHITESPACE {
                continue;
            }
            statement.push(element);
            has_equals |= kind == SyntaxKind::EQ;
            let is_braces = element
                .as_node()
                .is_some_and(|n| n.text().char_at(0.into()) == Some('{'));
            // In `static X: T = { … };` the braces do not end the declaration.
            if kind == SyntaxKind::SEMICOLON || (is_braces && !has_equals) {
                scope.items.extend(self.declaration(&statement, inherited));
                statement.clear();
                has_equals = false;
            }
        }
    }

    fn declaration(&self, statement: &[&SyntaxElement], inherited: &Inherited) -> Option<Item> {
        // Skip docs and attributes to find where the declaration itself begins.
        let mut doc = String::new();
        let mut cfg = inherited.cfg.clone();
        let mut head = 0;
        while let Some(element) = statement.get(head) {
            match element.kind() {
                SyntaxKind::WHITESPACE | SyntaxKind::POUND => {}
                SyntaxKind::COMMENT => push_doc_line(&mut doc, &element.to_string()),
                _ => {
                    let text = element.to_string();
                    if !text.starts_with('[') {
                        // Comments may be their own token kinds; recognise them by text.
                        if text.starts_with("//") || text.starts_with("/*") {
                            push_doc_line(&mut doc, &text);
                        } else {
                            break;
                        }
                    } else {
                        cfg.extend(cfg_predicate(text.trim_matches(['[', ']']).trim()));
                    }
                }
            }
            head += 1;
        }
        let words: Vec<(usize, SyntaxKind)> = statement
            .iter()
            .enumerate()
            .skip(head)
            .filter(|(_, e)| !e.kind().is_trivia())
            .map(|(i, e)| (i, e.kind()))
            .collect();
        let (kind, name_at) = words.iter().enumerate().find_map(|(i, (_, kind))| {
            let kind = match kind {
                SyntaxKind::STRUCT_KW => Kind::Struct,
                SyntaxKind::ENUM_KW => Kind::Enum,
                SyntaxKind::UNION_KW => Kind::Union,
                SyntaxKind::TRAIT_KW => Kind::Trait,
                SyntaxKind::TYPE_KW => Kind::Type,
                SyntaxKind::CONST_KW => Kind::Const,
                SyntaxKind::STATIC_KW => Kind::Static,
                SyntaxKind::FN_KW => Kind::Fn,
                _ => return None,
            };
            let mut next = i + 1;
            if matches!(words.get(next)?.1, SyntaxKind::REF_KW | SyntaxKind::MUT_KW) {
                next += 1;
            }
            (words.get(next)?.1 == SyntaxKind::IDENT).then_some((kind, words[next].0))
        })?;
        let mut sig = String::new();
        for (i, element) in statement.iter().enumerate().skip(head) {
            let text = element.to_string();
            if i > name_at && (text.starts_with('{') || text == "=" || text == ";") {
                break;
            }
            sig.push_str(&text);
        }
        let start = usize::from(statement.first()?.text_range().start());
        let end = usize::from(statement.last()?.text_range().end());
        let is_pub = statement.get(head)?.kind() == SyntaxKind::PUB_KW;
        let restricted = is_pub
            && words
                .get(1)
                .is_some_and(|(i, _)| statement[*i].to_string().starts_with('('));
        let is_test = inherited.is_test
            || cfg.iter().any(|c| cfg_implies_test(c))
            || statement[..head].iter().any(|e| e.to_string() == "[test]");
        Some(Item {
            kind,
            name: clean_ident(&statement[name_at].to_string()),
            vis: match (is_pub, restricted) {
                (true, false) => Vis::Public,
                (true, true) => Vis::Restricted,
                _ => Vis::Private,
            },
            signature: collapse(&sig),
            doc,
            cfg,
            is_test,
            via_macro: inherited.via_macro.clone(),
            macro_export: false,
            span: self.offset_span(start, end),
            line: self.line(statement[head].text_range().start().into()),
            start_line: self.line(start),
            end_line: self.line(end.saturating_sub(1)),
            has_body: false,
            alias_of: None,
            members: vec![],
            assoc: vec![],
        })
    }

    fn use_tree(&self, tree: &ast::UseTree, prefix: &[String], vis: Vis, scope: &mut Scope) {
        let mut path = prefix.to_vec();
        if let Some(p) = tree.path() {
            if p.syntax().text().char_at(0.into()) == Some(':') {
                path.push(String::new());
            }
            path.extend(
                p.segments()
                    .map(|s| clean_ident(&s.syntax().text().to_string())),
            );
        }
        if let Some(list) = tree.use_tree_list() {
            for child in list.use_trees() {
                self.use_tree(&child, &path, vis, scope);
            }
            return;
        }
        let glob = tree.star_token().is_some();
        // `use a::b::{self}` imports `b`.
        if !glob && path.len() > 1 && path.last().is_some_and(|s| s == "self") {
            path.pop();
        }
        let Some(last) = path.last().cloned() else {
            return;
        };
        let alias = tree.rename().map(|r| {
            r.name()
                .map_or_else(|| "_".to_string(), |n| clean_ident(n.text()))
        });
        scope.uses.push(UseEntry {
            path,
            alias: alias.unwrap_or(last),
            glob,
            vis,
            line: self.line(tree.syntax().text_range().start().into()),
        });
    }
}

/// A `{ … }` of items in the arguments of a macro, such as `stable: { … }`.
struct Block {
    body: String,
    start: usize,
    cfg: Option<String>,
}

/// The blocks of `cfg_if! { if #[cfg(a)] { items } else { items } }` and
/// `variants! { stable: { items }, unstable: { items } }`.
fn blocks(name: &str, elements: &[SyntaxElement]) -> Vec<Block> {
    let mut out = Vec::new();
    let mut cfg = None;
    // Whether the braces to come belong to something like `struct Foo` or `impl Foo`.
    let mut in_declaration = false;
    // The two elements before this one.
    let mut before = [None, None];
    for element in elements.iter().filter(|e| !e.kind().is_trivia()) {
        let [second, first] = before;
        before = [first, Some(element)];
        // Not `mock! { pub Foo<T> { fn method(); } }`, where the braces belong to a name.
        let is_labelled = match first.map(SyntaxElement::kind) {
            Some(SyntaxKind::R_ANGLE) => {
                second.is_some_and(|e: &SyntaxElement| e.kind() == SyntaxKind::EQ)
            }
            Some(kind) => matches!(
                kind,
                SyntaxKind::COLON
                    | SyntaxKind::COMMA
                    | SyntaxKind::SEMICOLON
                    | SyntaxKind::FAT_ARROW
                    | SyntaxKind::ELSE_KW
                    | SyntaxKind::TOKEN_TREE
            ),
            None => true,
        };
        let node = match element {
            NodeOrToken::Node(node) => node,
            NodeOrToken::Token(token) => {
                match token.kind() {
                    SyntaxKind::SEMICOLON => (in_declaration, cfg) = (false, None),
                    SyntaxKind::STRUCT_KW
                    | SyntaxKind::ENUM_KW
                    | SyntaxKind::UNION_KW
                    | SyntaxKind::TRAIT_KW
                    | SyntaxKind::IMPL_KW
                    | SyntaxKind::MOD_KW
                    | SyntaxKind::EXTERN_KW
                    | SyntaxKind::FN_KW
                    | SyntaxKind::CONST_KW
                    | SyntaxKind::STATIC_KW => in_declaration = true,
                    _ => {}
                }
                continue;
            }
        };
        let text = node.text().to_string();
        if text.starts_with('[') {
            cfg = cfg_predicate(text.trim_matches(['[', ']']).trim()).or(cfg);
        } else if text.starts_with('{') && text.len() >= 2 {
            let cfg = cfg
                .take()
                .or_else(|| (name == "cfg_if").then(|| "else".into()));
            if !std::mem::take(&mut in_declaration) && is_labelled {
                out.push(Block {
                    body: text[1..text.len() - 1].to_string(),
                    start: usize::from(node.text_range().start()) + 1,
                    cfg,
                });
            }
        }
    }
    out
}

/// What is between the delimiters of a macro call.
fn inside(tree: &ast::TokenTree) -> Vec<SyntaxElement> {
    let mut out: Vec<SyntaxElement> = tree.syntax().children_with_tokens().collect();
    if out.len() < 2 {
        return vec![];
    }
    out.pop();
    out.remove(0);
    out
}

/// Name, contents and content offset of a macro call.
fn macro_parts(it: &ast::MacroCall) -> Option<(String, String, usize)> {
    let name = it.path()?.segment()?.name_ref()?.text().to_string();
    let tree = it.token_tree()?;
    let text = tree.syntax().text().to_string();
    // An unclosed call while the user is typing has no closing delimiter.
    if text.len() < 2 || !text.ends_with(['}', ')', ']']) {
        return None;
    }
    let start = usize::from(tree.syntax().text_range().start()) + 1;
    Some((name, text[1..text.len() - 1].to_string(), start))
}

fn inherit(outer: &Inherited, attrs: &Attrs) -> Inherited {
    let mut cfg = outer.cfg.clone();
    cfg.extend(attrs.cfg.iter().cloned());
    Inherited {
        is_test: outer.is_test || attrs.is_test,
        via_macro: outer.via_macro.clone(),
        cfg,
    }
}

fn via(outer: &Inherited, name: &str, cfg: Option<String>) -> Inherited {
    let mut inner = outer.clone();
    inner.via_macro = Some(name.to_string());
    inner.is_test |= cfg.as_deref().is_some_and(cfg_implies_test);
    inner.cfg.extend(cfg);
    inner
}

#[derive(Default)]
struct Attrs {
    cfg: Vec<String>,
    /// Under `#[cfg(test)]` or similar.
    is_test: bool,
    /// Has `#[test]`, `#[tokio::test]` or similar.
    test_fn: bool,
    macro_export: bool,
    paths: Vec<String>,
    has_unconditional_path: bool,
}

impl Attrs {
    fn read(attrs: impl Iterator<Item = ast::Attr>, inner: bool) -> Attrs {
        let mut out = Attrs::default();
        for attr in attrs.filter(|a| a.kind().is_inner() == inner) {
            let Some(meta) = attr.meta() else { continue };
            let text = collapse(&meta.syntax().text().to_string());
            if let Some(cfg) = cfg_predicate(&text) {
                out.is_test |= cfg_implies_test(&cfg);
                out.cfg.push(cfg);
                continue;
            }
            let conditional = text.starts_with("cfg_attr");
            for meta in attr.skip_cfg_attrs() {
                let text = meta.syntax().text().to_string();
                let path = text.split(['(', '=', '[']).next().unwrap_or("").trim();
                let last = path.rsplit("::").next().unwrap_or("").trim();
                match last {
                    "test" | "rstest" | "test_case" | "quickcheck" | "bench" => out.test_fn = true,
                    "macro_export" => out.macro_export = true,
                    "path" if path == "path" => {
                        if let Some(value) = text.split('"').nth(1) {
                            out.paths.push(value.replace('\\', "/"));
                            out.has_unconditional_path |= !conditional;
                        }
                    }
                    _ => {}
                }
            }
        }
        out
    }
}

/// `cfg(unix)` gives `unix`.
fn cfg_predicate(meta: &str) -> Option<String> {
    let rest = meta.strip_prefix("cfg")?.trim_start();
    let inner = rest.strip_prefix('(')?.strip_suffix(')')?;
    Some(collapse(inner))
}

/// Whether a cfg predicate can only hold in test builds.
fn cfg_implies_test(cfg: &str) -> bool {
    let cfg = cfg.trim();
    if cfg == "test" {
        return true;
    }
    let args = |name: &str| {
        cfg.strip_prefix(name)
            .and_then(|r| r.trim_start().strip_prefix('('))
            .and_then(|r| r.strip_suffix(')'))
            .map(split_args)
    };
    if let Some(args) = args("all") {
        return args.iter().any(|a| cfg_implies_test(a));
    }
    if let Some(args) = args("any") {
        return !args.is_empty() && args.iter().all(|a| cfg_implies_test(a));
    }
    false
}

fn split_args(text: &str) -> Vec<&str> {
    let (mut depth, mut start, mut out) = (0usize, 0, Vec::new());
    for (i, c) in text.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                out.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&text[start..]);
    out.retain(|a| !a.trim().is_empty());
    out
}

fn visibility(node: &impl HasVisibility) -> Vis {
    match node.visibility().map(|v| v.kind()) {
        None => Vis::Private,
        Some(ast::VisibilityKind::Pub) => Vis::Public,
        Some(ast::VisibilityKind::PubSelf) => Vis::Private,
        Some(_) => Vis::Restricted,
    }
}

fn docs(comments: impl Iterator<Item = ast::DocComment>, inner: bool) -> String {
    let mut out = String::new();
    for comment in comments.filter(|c| c.kind().is_inner() == inner) {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(comment.text().trim());
    }
    out
}

fn push_doc_line(doc: &mut String, comment: &str) {
    if let Some(line) = comment.strip_prefix("///") {
        if !doc.is_empty() {
            doc.push('\n');
        }
        doc.push_str(line.trim());
    }
}

fn clean_ident(text: &str) -> String {
    text.strip_prefix("r#").unwrap_or(text).to_string()
}

/// Path of a type without generics, looking through references and pointers.
fn type_path(ty: &ast::Type) -> Option<Vec<String>> {
    match ty {
        ast::Type::RefType(it) => type_path(&it.ty()?),
        ast::Type::PtrType(it) => type_path(&it.ty()?),
        ast::Type::ParenType(it) => type_path(&it.ty()?),
        ast::Type::DynTraitType(it) => type_path(&it.type_bound_list()?.bounds().next()?.ty()?),
        ast::Type::PathType(it) => {
            let path = it.path()?;
            let mut out = Vec::new();
            if path.syntax().text().char_at(0.into()) == Some(':') {
                out.push(String::new());
            }
            for segment in path.segments() {
                let text = segment.syntax().first_token().filter(|t| t.text() != "::");
                let name = match (segment.name_ref(), text) {
                    (Some(name), _) => name.text().to_string(),
                    (None, Some(token)) => token.text().to_string(),
                    _ => return None,
                };
                if name == "<" {
                    return None;
                }
                out.push(clean_ident(&name));
            }
            Some(out)
        }
        _ => None,
    }
}

fn is_attr(element: &SyntaxElement) -> bool {
    match element {
        NodeOrToken::Node(node) => {
            ast::Attr::can_cast(node.kind()) || ast::DocComment::can_cast(node.kind())
        }
        NodeOrToken::Token(token) => token.kind().is_trivia(),
    }
}

/// Offset of the item proper, past its docs and attributes.
fn head_offset(node: &SyntaxNode) -> usize {
    node.children_with_tokens()
        .find(|e| !is_attr(e))
        .map_or(node.text_range().start(), |e| e.text_range().start())
        .into()
}

/// The node's text on one line, up to a child of one of the `stop` kinds.
fn signature(node: &SyntaxNode, stop: &[SyntaxKind]) -> String {
    let mut out = String::new();
    for element in node
        .children_with_tokens()
        .skip_while(is_attr)
        .take_while(|e| !stop.contains(&e.kind()))
    {
        push_text(&element, &mut out);
    }
    let out = collapse(&out);
    out.strip_suffix(';').unwrap_or(&out).trim_end().to_string()
}

/// Signature of a const or static. Keeps the value only when it is short.
fn value_signature(node: &SyntaxNode) -> String {
    let full = signature(node, &[]);
    if full.len() <= 100 {
        full
    } else {
        signature(node, &[SyntaxKind::EQ])
    }
}

fn flat_text(node: &SyntaxNode) -> String {
    let mut out = String::new();
    push_text(&NodeOrToken::Node(node.clone()), &mut out);
    collapse(&out)
}

/// Appends source text without comments, doc comments or attributes.
fn push_text(element: &SyntaxElement, out: &mut String) {
    match element {
        NodeOrToken::Token(token) if token.kind().is_trivia() => out.push(' '),
        NodeOrToken::Token(token) => out.push_str(token.text()),
        NodeOrToken::Node(_) if is_attr(element) => out.push(' '),
        NodeOrToken::Node(node) => {
            for child in node.children_with_tokens() {
                push_text(&child, out);
            }
        }
    }
}

/// Joins lines, undoing rustfmt's one-argument-per-line layout.
fn collapse(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !out.is_empty() && !out.ends_with(['(', '[']) && !word.starts_with([')', ']']) {
            out.push(' ');
        }
        if word.starts_with([')', ']']) && out.ends_with(',') {
            out.pop();
        }
        out.push_str(word);
    }
    out
}
