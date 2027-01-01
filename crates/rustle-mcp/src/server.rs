//! The four MCP tools.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
};

use anyhow::Result;
use rmcp::{
    ServerHandler, ServiceExt,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock, MetaObject},
    schemars::JsonSchema,
    tool, tool_handler, tool_router,
    transport::stdio,
};
use rustle_core::{Engine, SearchOptions};
use serde::Deserialize;

pub const SEARCH_LIMIT: usize = 10;
const MAX_SEARCH_LIMIT: usize = 50;
pub const REFERENCE_LIMIT: usize = 30;
const MAX_REFERENCE_LIMIT: usize = 200;

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
#[schemars(inline)]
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

impl From<Kind> for rustle_core::Kind {
    fn from(kind: Kind) -> Self {
        match kind {
            Kind::Fn => Self::Fn,
            Kind::Struct => Self::Struct,
            Kind::Enum => Self::Enum,
            Kind::Union => Self::Union,
            Kind::Trait => Self::Trait,
            Kind::Type => Self::Type,
            Kind::Const => Self::Const,
            Kind::Static => Self::Static,
            Kind::Macro => Self::Macro,
            Kind::Mod => Self::Mod,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
struct SearchArgs {
    /// Name, part of a name, or words describing the item, e.g. "spawn_blocking" or "parse glob".
    query: String,
    /// Only return these kinds of item. Methods are "fn".
    kind: Option<Vec<Kind>>,
    /// Only search under this module path or file path, e.g. "tokio::sync" or "src/net/".
    within: Option<String>,
    /// Include tests and benches. Default false.
    include_tests: Option<bool>,
    /// Maximum results. Default 10, at most 50.
    limit: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
struct GetArgs {
    /// One or more symbol paths, e.g. ["tokio::sync::Mutex::lock"]. A shorter suffix such as
    /// "Mutex::lock" works when it is unambiguous.
    symbols: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
struct OutlineArgs {
    /// Module path, type or trait path, or .rs file path. Omit for a map of the workspace's
    /// crates and top-level modules.
    target: Option<String>,
    /// Include private items. Default true.
    include_private: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct RefArgs {
    /// Symbol path, as returned by search_symbols. Fields and enum variants work too, e.g.
    /// "Config::path".
    symbol: String,
    /// Maximum results. Default 30, at most 200.
    limit: Option<usize>,
}

#[derive(Clone)]
struct Rustle {
    root: PathBuf,
    /// `None` until the workspace first loads.
    engine: Arc<Mutex<Option<Engine>>>,
}

/// Asks Claude Code to show the tool without a search step.
fn always_load() -> MetaObject {
    let mut meta = serde_json::Map::new();
    meta.insert("anthropic/alwaysLoad".into(), true.into());
    MetaObject(meta)
}

impl Rustle {
    /// Runs `f` on an index that matches the files on disk.
    async fn with_engine(
        &self,
        f: impl FnOnce(&Engine) -> String + Send + 'static,
    ) -> CallToolResult {
        let this = self.clone();
        let result = tokio::task::spawn_blocking(move || {
            // A panic leaves the engine unlocked but possibly half-updated, so start over.
            let mut guard = this.engine.lock().unwrap_or_else(|poisoned| {
                this.engine.clear_poison();
                let mut guard = PoisonError::into_inner(poisoned);
                *guard = None;
                guard
            });
            match guard.as_mut() {
                Some(engine) => {
                    engine.refresh();
                }
                None => *guard = Some(Engine::open(&this.root)?),
            }
            anyhow::Ok(f(guard.as_ref().expect("set above")))
        })
        .await;
        let error = match result {
            Ok(Ok(text)) => return CallToolResult::success(vec![ContentBlock::text(text)]),
            Ok(Err(error)) => format!("Could not index {}: {error:#}", self.root.display()),
            Err(_) => "Rustle hit a bug on this request. Read the file directly instead.".into(),
        };
        CallToolResult::error(vec![ContentBlock::text(error)])
    }
}

#[tool_router]
impl Rustle {
    #[tool(
        description = "Find Rust functions, methods, structs, enums, traits, macros and other items by name or by words in their name, signature or doc comment. Returns each match's path, signature and file:line. If one match is clearly meant, its source is included, so there is no need to call get_symbols for it. Use this instead of grep to find where something is defined.",
        annotations(read_only_hint = true, open_world_hint = false),
        meta = always_load()
    )]
    async fn search_symbols(&self, Parameters(a): Parameters<SearchArgs>) -> CallToolResult {
        let options = SearchOptions {
            kinds: a
                .kind
                .unwrap_or_default()
                .into_iter()
                .map(Into::into)
                .collect(),
            within: a.within,
            include_tests: a.include_tests.unwrap_or(false),
            limit: a.limit.unwrap_or(SEARCH_LIMIT).clamp(1, MAX_SEARCH_LIMIT),
        };
        self.with_engine(move |e| e.search(&a.query, &options))
            .await
    }

    #[tool(
        description = "Get the exact source of one or more Rust items by path, with their doc comments, attributes and enclosing impl header. Use this instead of reading a whole file. Pass several paths in one call when you need several items.",
        annotations(read_only_hint = true, open_world_hint = false),
        meta = always_load()
    )]
    async fn get_symbols(&self, Parameters(a): Parameters<GetArgs>) -> CallToolResult {
        self.with_engine(move |e| e.get(&a.symbols)).await
    }

    #[tool(
        description = "List what a Rust module, file, type or trait contains, as signatures without bodies. For a type, gathers its fields and the methods from every impl block in the workspace. Use this to understand an API or a file before reading any of it.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn outline(&self, Parameters(a): Parameters<OutlineArgs>) -> CallToolResult {
        self.with_engine(move |e| e.outline(a.target.as_deref(), a.include_private.unwrap_or(true)))
            .await
    }

    #[tool(
        description = "Find where a Rust item is used, grouped by the function that uses it. Follows imports but does not infer types, so uses that match by name only are marked with a question mark.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn find_references(&self, Parameters(a): Parameters<RefArgs>) -> CallToolResult {
        let limit = a
            .limit
            .unwrap_or(REFERENCE_LIMIT)
            .clamp(1, MAX_REFERENCE_LIMIT);
        self.with_engine(move |e| e.references(&a.symbol, limit))
            .await
    }
}

#[tool_handler(
    name = "rustle",
    version = "0.1.0",
    instructions = "Symbol index of this Rust workspace, always current with the files on disk. To find or read Rust code, use search_symbols, then get_symbols, instead of grep and whole-file reads. Use outline to see a module's or type's API. Read a file directly only when you need text that is not inside an item."
)]
impl ServerHandler for Rustle {}

#[tokio::main]
pub async fn serve(root: PathBuf) -> Result<()> {
    let rustle = Rustle {
        root,
        engine: Arc::default(),
    };
    // Index now, so that the first question does not wait for it.
    let warm = rustle.clone();
    tokio::spawn(async move { warm.with_engine(|_| String::new()).await });
    rustle.serve(stdio()).await?.waiting().await?;
    Ok(())
}
