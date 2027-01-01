//! Talks to the real binary the way an MCP client does.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

use serde_json::{Value, json};

struct Client {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    id: u64,
}

impl Client {
    fn start(dir: &Path) -> Client {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rustle"))
            .arg("serve")
            .env("CLAUDE_PROJECT_DIR", dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut client = Client {
            child,
            stdin,
            stdout,
            id: 0,
        };
        let info = client.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "test", "version": "0"},
            }),
        );
        assert_eq!(info["result"]["serverInfo"]["name"], "rustle");
        client.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        client
    }

    fn send(&mut self, message: Value) {
        writeln!(self.stdin, "{message}").unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": self.id, "method": method, "params": params}));
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "server closed stdout"
            );
            let reply: Value = serde_json::from_str(&line).unwrap();
            if reply["id"] == self.id {
                return reply;
            }
        }
    }

    fn call(&mut self, tool: &str, arguments: Value) -> (String, bool) {
        let reply = self.request("tools/call", json!({"name": tool, "arguments": arguments}));
        let result = &reply["result"];
        let text = result["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{reply}"));
        (text.to_string(), result["isError"] == true)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

const MANIFEST: &str = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";

#[test]
fn serves_all_four_tools() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("Cargo.toml"), MANIFEST).unwrap();
    let source = "pub struct Robot;\nimpl Robot {\n    pub fn walk(&self) {}\n    fn go(&self) { self.walk() }\n}\n";
    fs::write(dir.path().join("src/lib.rs"), source).unwrap();
    let mut client = Client::start(dir.path());

    let tools = client.request("tools/list", json!({}));
    let tools = tools["result"]["tools"].as_array().unwrap().clone();
    let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "find_references",
            "get_symbols",
            "outline",
            "search_symbols"
        ]
    );
    for tool in &tools {
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
        let always = matches!(
            tool["name"].as_str(),
            Some("get_symbols" | "search_symbols")
        );
        assert_eq!(tool["_meta"]["anthropic/alwaysLoad"] == true, always);
        let schema = &tool["inputSchema"];
        assert_eq!(schema["type"], "object");
        assert!(!schema.to_string().contains("null"), "{schema}");
    }

    let (text, _) = client.call(
        "search_symbols",
        json!({"queries": ["walk"], "kind": ["fn"]}),
    );
    assert!(
        text.starts_with("// fn demo::Robot::walk  src/lib.rs:3-3"),
        "{text}"
    );
    let (text, _) = client.call("get_symbols", json!({"symbols": ["Robot::walk"]}));
    assert!(
        text.contains("impl Robot {\n    pub fn walk(&self) {}\n}"),
        "{text}"
    );
    let (text, _) = client.call("outline", json!({}));
    assert!(text.starts_with("lib demo"), "{text}");
    let (text, _) = client.call("find_references", json!({"symbols": ["Robot::walk"]}));
    assert!(text.contains("self.walk()"), "{text}");

    let (text, _) = client.call("search_symbols", json!({"queries": ["walk", "go"]}));
    assert!(
        text.contains("## walk\n") && text.contains("## go\n"),
        "{text}"
    );
    // Models sometimes send a bare string, or the singular name.
    for arguments in [
        json!({"symbols": "Robot::go"}),
        json!({"symbol": "Robot::go"}),
    ] {
        let (text, is_error) = client.call("get_symbols", arguments);
        assert!(!is_error && text.contains("fn go"), "{text}");
    }
    let (text, _) = client.call("outline", json!({"targets": null}));
    assert!(text.starts_with("lib demo"), "{text}");

    // Edits show up in the next call.
    fs::write(dir.path().join("src/lib.rs"), "pub fn replaced() {}\n").unwrap();
    let (text, _) = client.call("get_symbols", json!({"symbols": ["replaced"]}));
    assert!(text.contains("pub fn replaced() {}"), "{text}");
}

#[test]
fn starts_without_a_project_and_recovers() {
    let dir = tempfile::tempdir().unwrap();
    let mut client = Client::start(dir.path());
    let (text, is_error) = client.call("outline", json!({}));
    assert!(is_error && text.contains("no Cargo.toml"), "{text}");

    fs::create_dir(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(dir.path().join("Cargo.toml"), MANIFEST).unwrap();
    let (text, is_error) = client.call("outline", json!({}));
    assert!(!is_error && text.contains("bin demo"), "{text}");
}
