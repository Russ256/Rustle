use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use rustle_core::{Engine, SearchOptions};

mod server;

/// Look up Rust symbols instead of reading whole files.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Folder of the Cargo workspace. Defaults to $CLAUDE_PROJECT_DIR, then the current folder.
    #[arg(long, global = true)]
    root: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the MCP server on stdin and stdout.
    Serve,
    /// Find symbols by name or description.
    Search {
        /// Words to look for. Several arguments are joined.
        #[arg(required = true)]
        query: Vec<String>,
        /// Only this kind of item. Can be repeated.
        #[arg(long)]
        kind: Vec<server::Kind>,
        /// Only under this module or file path.
        #[arg(long)]
        within: Option<String>,
        /// Include tests and benches.
        #[arg(long)]
        tests: bool,
        #[arg(long, default_value_t = server::SEARCH_LIMIT)]
        limit: usize,
    },
    /// Print the source of symbols.
    Get {
        #[arg(required = true)]
        symbols: Vec<String>,
    },
    /// List what a module, file or type holds. Without a target, lists the crates.
    Outline {
        target: Option<String>,
        /// Leave out private items.
        #[arg(long)]
        public: bool,
    },
    /// Find uses of a symbol.
    Refs {
        symbol: String,
        #[arg(long, default_value_t = server::REFERENCE_LIMIT)]
        limit: usize,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let root = match cli.root {
        Some(root) => root,
        None => std::env::var_os("CLAUDE_PROJECT_DIR")
            .filter(|dir| !dir.is_empty())
            .map_or_else(std::env::current_dir, |dir| Ok(dir.into()))?,
    };
    let text = match cli.command {
        Command::Serve => return server::serve(root),
        Command::Search {
            query,
            kind,
            within,
            tests,
            limit,
        } => {
            let options = SearchOptions {
                kinds: kind.into_iter().map(Into::into).collect(),
                within,
                include_tests: tests,
                limit,
            };
            Engine::open(&root)?.search(&query.join(" "), &options)
        }
        Command::Get { symbols } => Engine::open(&root)?.get(&symbols),
        Command::Outline { target, public } => {
            Engine::open(&root)?.outline(target.as_deref(), !public)
        }
        Command::Refs { symbol, limit } => Engine::open(&root)?.references(&symbol, limit),
    };
    // `println!` panics when the reader, such as `head`, has gone.
    use std::io::Write;
    let _ = std::io::stdout().write_all(text.as_bytes());
    Ok(())
}
