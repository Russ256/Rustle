//! The four MCP tools.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
};

use anyhow::Result;
use rmcp::{
    ServerHandler, ServiceExt,
    handler::server::{common::schema_for_type, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, JsonObject, MetaObject},
    schemars::JsonSchema,
    tool, tool_handler, tool_router,
    transport::stdio,
};
use rustle_core::{Engine, SearchOptions};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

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
    /// Each a name, part of one, or words describing the item, e.g. ["spawn_blocking", "parse glob"].
    #[serde(alias = "query", deserialize_with = "one_or_more")]
    queries: Vec<String>,
    /// Methods are "fn".
    kind: Option<Vec<Kind>>,
    /// Module or file path to search under, e.g. "tokio::sync" or "src/net/".
    within: Option<String>,
    include_tests: Option<bool>,
    /// Results per query. Default 10, at most 50.
    limit: Option<usize>,
}

#[derive(Deserialize, JsonSchema)]
struct GetArgs {
    /// e.g. ["tokio::sync::Mutex::lock", "Notify"]. Unambiguous endings are enough.
    #[serde(alias = "symbol", deserialize_with = "one_or_more")]
    symbols: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
struct OutlineArgs {
    /// .rs files, modules, types or traits. Omit for a map of the workspace.
    #[serde(default, alias = "target", deserialize_with = "one_or_more")]
    targets: Vec<String>,
    /// Default true.
    include_private: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct RefArgs {
    /// Symbol paths, also of fields and variants, e.g. ["Config::path"].
    #[serde(alias = "symbol", deserialize_with = "one_or_more")]
    symbols: Vec<String>,
    /// Results per symbol. Default 30, at most 200.
    limit: Option<usize>,
}

/// Accepts a bare string, or nothing, where the schema asks for a list. Models send both.
fn one_or_more<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Input {
        Many(Vec<String>),
        One(String),
        Nothing(()),
    }
    Ok(match Input::deserialize(deserializer)? {
        Input::Many(list) => list,
        Input::One(one) => vec![one],
        Input::Nothing(()) => vec![],
    })
}

/// The schema of a tool's input, without the parts that tell a model nothing. Every request a
/// client makes carries these schemas.
fn schema<T: JsonSchema + 'static>() -> Arc<JsonObject> {
    let mut schema = (*schema_for_type::<T>()).clone();
    for key in ["$schema", "title", "description"] {
        schema.remove(key);
    }
    let properties = schema.get_mut("properties").and_then(Value::as_object_mut);
    for property in properties.into_iter().flat_map(|p| p.values_mut()) {
        let Some(property) = property.as_object_mut() else {
            continue;
        };
        property.remove("format");
        property.remove("minimum");
        property.remove("default");
        // Optional arguments are the ones that `required` leaves out.
        if let Some(Value::Array(types)) = property.get_mut("type") {
            types.retain(|t| t != "null");
            if let [only] = types.as_slice() {
                let only = only.clone();
                property.insert("type".into(), only);
            }
        }
    }
    Arc::new(schema)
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
        description = "Find Rust items by name, or by words in their name, signature or docs. Use before grep to find where something is defined or what does a job. Shows the source of a clear match, and the signature and file:line of others.",
        input_schema = schema::<SearchArgs>(),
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
        self.with_engine(move |e| e.each(&a.queries, |q| e.search(q, &options)))
            .await
    }

    #[tool(
        description = "Get the exact source of Rust items by path. Use instead of reading files. Ask for every item you need in one call.",
        input_schema = schema::<GetArgs>(),
        annotations(read_only_hint = true, open_world_hint = false),
        meta = always_load()
    )]
    async fn get_symbols(&self, Parameters(a): Parameters<GetArgs>) -> CallToolResult {
        self.with_engine(move |e| e.get(&a.symbols)).await
    }

    #[tool(
        description = "List the signatures in a Rust file, module, type or trait. A type comes with its methods and trait impls from the whole workspace, a trait with the types that implement it. Use before reading a file.",
        input_schema = schema::<OutlineArgs>(),
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn outline(&self, Parameters(a): Parameters<OutlineArgs>) -> CallToolResult {
        let private = a.include_private.unwrap_or(true);
        self.with_engine(move |e| match a.targets.as_slice() {
            [] => e.outline(None, private),
            targets => e.each(targets, |t| e.outline(Some(t), private)),
        })
        .await
    }

    #[tool(
        description = "Find what uses Rust items, grouped by the function that does. Use before grep to find callers. `?` marks uses matched by name only.",
        input_schema = schema::<RefArgs>(),
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn find_references(&self, Parameters(a): Parameters<RefArgs>) -> CallToolResult {
        let limit = a
            .limit
            .unwrap_or(REFERENCE_LIMIT)
            .clamp(1, MAX_REFERENCE_LIMIT);
        self.with_engine(move |e| e.each(&a.symbols, |s| e.references(s, limit)))
            .await
    }
}

#[tool_handler(
    name = "rustle",
    version = "0.1.0",
    instructions = "Index of this workspace's Rust code, always current with the files on disk. For Rust, use these tools before grep or reading files. Every tool takes a list: look up everything you need in one call. Use grep for text inside function bodies, strings and comments."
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
