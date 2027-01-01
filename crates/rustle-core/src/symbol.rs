//! What the parser extracts from a file. Nothing here knows about module paths
//! or name resolution; see `index` for that.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Fn,
    Struct,
    Enum,
    Union,
    Trait,
    Type,
    Const,
    Static,
    Macro,
    Mod,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Fn => "fn",
            Kind::Struct => "struct",
            Kind::Enum => "enum",
            Kind::Union => "union",
            Kind::Trait => "trait",
            Kind::Type => "type",
            Kind::Const => "const",
            Kind::Static => "static",
            Kind::Macro => "macro",
            Kind::Mod => "mod",
        }
    }

    /// Items that can have methods or `impl` blocks.
    pub fn is_type(self) -> bool {
        matches!(
            self,
            Kind::Struct | Kind::Enum | Kind::Union | Kind::Type | Kind::Trait
        )
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vis {
    Public,
    /// `pub(crate)`, `pub(super)` or `pub(in …)`.
    Restricted,
    Private,
}

/// A byte range in the file it was parsed from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub fn contains(self, offset: usize) -> bool {
        self.start <= offset && offset < self.end
    }

    pub fn len(self) -> usize {
        self.end - self.start
    }

    pub fn is_empty(self) -> bool {
        self.start == self.end
    }
}

/// A struct field or enum variant.
#[derive(Debug, Clone)]
pub struct Member {
    pub name: String,
    pub is_variant: bool,
    pub vis: Vis,
    pub signature: String,
    pub line: usize,
}

#[derive(Debug, Clone)]
pub struct Item {
    pub kind: Kind,
    pub name: String,
    pub vis: Vis,
    /// The item without attributes, docs or body, on one line.
    pub signature: String,
    pub doc: String,
    pub cfg: Vec<String>,
    pub is_test: bool,
    /// The macro whose arguments this item was written in, e.g. `cfg_rt`.
    pub via_macro: Option<String>,
    pub macro_export: bool,
    pub span: Span,
    /// Line of the item itself, after any docs and attributes.
    pub line: usize,
    pub start_line: usize,
    pub end_line: usize,
    /// For functions, whether there is a body. Trait methods with one are provided.
    pub has_body: bool,
    /// For `type A = B<T>;`, the path of `B`.
    pub alias_of: Option<Vec<String>>,
    pub members: Vec<Member>,
    /// Associated items, for traits.
    pub assoc: Vec<Item>,
}

#[derive(Debug, Clone)]
pub struct ImplBlock {
    pub header: String,
    /// Path of the implementing type, e.g. `["sync", "Mutex"]`. `None` for tuples, slices, etc.
    pub self_path: Option<Vec<String>>,
    pub self_text: String,
    pub trait_path: Option<Vec<String>>,
    pub trait_text: Option<String>,
    pub cfg: Vec<String>,
    pub is_test: bool,
    pub via_macro: Option<String>,
    pub span: Span,
    pub line: usize,
    pub end_line: usize,
    pub items: Vec<Item>,
}

/// One leaf of a `use` tree.
#[derive(Debug, Clone)]
pub struct UseEntry {
    pub path: Vec<String>,
    /// Name it is bound to. Meaningless for globs.
    pub alias: String,
    pub glob: bool,
    pub vis: Vis,
    pub line: usize,
}

#[derive(Debug, Clone)]
pub struct ModDecl {
    pub item: Item,
    /// Contents, for `mod name { … }`.
    pub inline: Option<Scope>,
    /// Values of `#[path = "…"]`, including those inside `cfg_attr`.
    pub path_attrs: Vec<String>,
    pub has_unconditional_path: bool,
}

/// The contents of a file or an inline module.
#[derive(Debug, Clone, Default)]
pub struct Scope {
    pub span: Span,
    pub doc: String,
    pub items: Vec<Item>,
    pub impls: Vec<ImplBlock>,
    pub uses: Vec<UseEntry>,
    pub use_spans: Vec<Span>,
    pub mods: Vec<ModDecl>,
}

#[derive(Debug, Clone, Default)]
pub struct ParsedFile {
    pub scope: Scope,
    pub cfg: Vec<String>,
    pub is_test: bool,
    pub lines: usize,
}

/// A token with trivia dropped and `::`, `..`, `->`, `=>`, `==` and `!=` joined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token<'a> {
    pub kind: TokenKind,
    pub text: &'a str,
    pub offset: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Word,
    Punct,
    Literal,
}
