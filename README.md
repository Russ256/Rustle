# Rustle

An MCP server that lets an LLM fetch Rust symbols instead of whole files.

For example, `Mutex::lock` in tokio is about 2 KB with its docs, and `mutex.rs` is 46 KB.

| Tool | Answers |
| --- | --- |
| `search_symbols` | Where is the thing that does X? |
| `get_symbols` | Show me this code |
| `outline` | What is in this module, file or type? |
| `find_references` | What uses this? |

Every tool takes a list, so that a model can look up everything it needs in one call.

Rustle indexes the workspace in memory when it starts and checks for changed files on every
call, so there is nothing to build, save or refresh by hand. It only reads files.

## Install

Needs Rust 1.98 or later. `cargo` must be on the `PATH` when Rustle runs, too, because
Rustle asks it which crates the workspace has.

```sh
cargo install --locked --git https://github.com/Russ256/Rustle rustle-mcp
```

Then, from the root of the Rust project you want to index:

```sh
claude mcp add rustle -- rustle serve
```

Or, to share the setup with everyone who works on the project, commit a `.mcp.json` file in its
root:

```json
{
  "mcpServers": {
    "rustle": {
      "type": "stdio",
      "command": "rustle",
      "args": ["serve"]
    }
  }
}
```

Rustle indexes the project that Claude Code is open in. Other clients should start it in the
project's folder, or pass `--root <folder>`.

Models often reach for grep out of habit. A line in the project's `CLAUDE.md` helps:

```text
For Rust code, use the rustle tools before grep or reading files, and look up several items in one call.
```

### Claude Code cloud sessions

1. Commit the `.mcp.json` shown above to your Rust repository.
2. Install Rustle in the cloud environment's setup script:

   ```sh
   cargo install --locked --root /usr/local --git https://github.com/Russ256/Rustle rustle-mcp || true
   ```

Threads in a Claude project, and sessions with several repositories, do not load `.mcp.json`.
The command line below still works there.

## Command line

The same answers, without a client:

```sh
rustle search parse glob --kind fn
rustle get Mutex::lock sync::Notify
rustle outline src/lib.rs
rustle refs Config::path
```

## Symbol paths

A symbol is named by its Rust path, such as `tokio::sync::Mutex::lock`. Re-exported paths and
unambiguous endings such as `Mutex::lock` work too. Methods from trait impls are written
`<Mutex as Debug>::fmt`.

Items in tests, benches and examples are listed under their package, as in
`tokio::tests::fs_file::name`. A binary with the same name as its library is `name::bin::name`.

## What it does not see

- **Types.** `x.lock()` could be any `lock`, so `find_references` marks such uses with `?`.
  Uses that the imports settle, such as `Mutex::new()`, are certain.
- **Generated code.** Items written inside a macro call, such as `cfg_rt! { … }`, are indexed.
  Items that a derive, `macro_rules!` or procedural macro creates are not.
- **Items inside function bodies**, and dependencies outside the workspace.

## Development

`crates/rustle-core` is the index and has no knowledge of MCP. `crates/rustle-mcp` is the
binary. Only `parse.rs` uses `ra_ap_syntax`, rust-analyzer's parser. That crate promises no
stability between releases, so its version is pinned exactly.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.

Unless you say otherwise, any contribution you intentionally submit for inclusion in Rustle, as
defined in the Apache-2.0 license, is dual licensed as above, without any additional terms.
