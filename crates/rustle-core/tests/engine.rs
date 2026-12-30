//! End-to-end tests on small workspaces written to a temporary folder.

use std::{fs, path::Path};

use rustle_core::{Engine, Kind, SearchOptions};
use tempfile::TempDir;

struct Project {
    dir: TempDir,
}

impl Project {
    /// A single package called `demo`.
    fn new(files: &[(&str, &str)]) -> Project {
        let project = Project {
            dir: tempfile::tempdir().unwrap(),
        };
        if !files.iter().any(|(path, _)| *path == "Cargo.toml") {
            project.write("Cargo.toml", &manifest("demo", ""));
        }
        for (path, text) in files {
            project.write(path, text);
        }
        project
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn open(&self) -> Engine {
        Engine::open(self.path()).unwrap()
    }

    /// For tests that only read. Keeps the files alive as long as the engine.
    fn index(self) -> Opened {
        Opened {
            engine: self.open(),
            _project: self,
        }
    }
}

struct Opened {
    engine: Engine,
    _project: Project,
}

impl std::ops::Deref for Opened {
    type Target = Engine;

    fn deref(&self) -> &Engine {
        &self.engine
    }
}

fn manifest(name: &str, rest: &str) -> String {
    format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n{rest}")
}

fn get(engine: &Engine, symbol: &str) -> String {
    engine.get(&[symbol.to_string()])
}

fn search(engine: &Engine, query: &str) -> String {
    engine.search(
        query,
        &SearchOptions {
            limit: 10,
            ..Default::default()
        },
    )
}

/// Asserts that `text` contains every one of `parts`.
#[track_caller]
fn has(text: &str, parts: &[&str]) {
    for part in parts {
        assert!(text.contains(part), "missing {part:?} in:\n{text}");
    }
}

#[track_caller]
fn lacks(text: &str, parts: &[&str]) {
    for part in parts {
        assert!(!text.contains(part), "unexpected {part:?} in:\n{text}");
    }
}

const SYNC: &[(&str, &str)] = &[
    ("src/lib.rs", "pub mod sync;\nmod fmt;\n"),
    (
        "src/sync/mod.rs",
        "mod mutex;\npub use mutex::Mutex;\npub use mutex::Guard as MutexGuard;\n",
    ),
    (
        "src/sync/mutex.rs",
        "/// Protects a value.\npub struct Mutex<T> {\n    value: T,\n    pub name: String,\n}\n\n\
         pub struct Guard;\n\n\
         impl<T> Mutex<T> {\n    /// Waits for the lock.\n    #[inline]\n    pub fn lock(&self) -> Guard {\n        self.raw();\n        Guard\n    }\n\n    fn raw(&self) {}\n}\n\n\
         impl<T> Drop for Mutex<T> {\n    fn drop(&mut self) {}\n}\n",
    ),
    (
        "src/fmt.rs",
        "use crate::sync::Mutex;\nuse std::fmt::{Debug, Display};\n\
         impl<T> Debug for Mutex<T> { fn fmt(&self) { todo!(\"debug\") } }\n\
         impl<T> Display for Mutex<T> { fn fmt(&self) { todo!(\"display\") } }\n",
    ),
];

#[test]
fn gets_a_method_by_any_reasonable_path() {
    let engine = Project::new(SYNC).index();
    for path in [
        "demo::sync::mutex::Mutex::lock",
        "demo::sync::Mutex::lock",
        "crate::sync::Mutex::lock",
        "sync::Mutex::lock",
        "Mutex::lock",
        "Mutex.lock()",
        "Mutex<T>::lock",
        "lock",
    ] {
        let text = get(&engine, path);
        has(
            &text,
            &[
                "// fn demo::sync::mutex::Mutex::lock  src/sync/mutex.rs:10-15",
                "impl<T> Mutex<T> {\n    /// Waits for the lock.\n    #[inline]\n    pub fn lock",
                "        Guard\n    }\n}\n",
            ],
        );
        lacks(&text, &["fn raw(&self) {}"]);
    }
}

#[test]
fn follows_renamed_reexports() {
    let engine = Project::new(SYNC).index();
    has(
        &get(&engine, "demo::sync::MutexGuard"),
        &[
            "struct demo::sync::mutex::Guard",
            "exported as demo::sync::MutexGuard",
        ],
    );
}

#[test]
fn trait_impls_from_other_modules_belong_to_the_type() {
    let engine = Project::new(SYNC).index();
    let text = get(&engine, "Mutex::fmt");
    has(
        &text,
        &[
            "matches 2 items",
            "<demo::sync::mutex::Mutex as Debug>::fmt",
            "<demo::sync::mutex::Mutex as Display>::fmt",
        ],
    );
    // What it printed must work as input.
    let text = get(&engine, "<demo::sync::mutex::Mutex as Display>::fmt");
    has(&text, &["todo!(\"display\")"]);
    lacks(&text, &["todo!(\"debug\")"]);
}

#[test]
fn several_symbols_in_one_call() {
    let engine = Project::new(SYNC).index();
    let text = engine.get(&["Mutex::raw".into(), "Nope".into(), "Guard".into()]);
    has(
        &text,
        &[
            "fn raw(&self) {}",
            "`Nope` was not found",
            "pub struct Guard;",
        ],
    );
}

#[test]
fn misspelled_names_get_suggestions() {
    let engine = Project::new(SYNC).index();
    has(
        &get(&engine, "Mutx"),
        &["Closest names", "struct demo::sync::mutex::Mutex"],
    );
    has(
        &get(&engine, "Qwertyuiop"),
        &["was not found in this workspace"],
    );
}

#[test]
fn fields_and_variants_lead_to_their_type() {
    let engine = Project::new(&[(
        "src/lib.rs",
        "pub enum Mode { Fast, Slow(u8) }\nstruct S { width: u8 }",
    )])
    .index();
    has(
        &get(&engine, "Mode::Slow"),
        &["`Slow` is a variant, line 1", "pub enum Mode"],
    );
    has(&get(&engine, "S::width"), &["`width` is a field, line 2"]);
}

#[test]
fn items_inside_macros() {
    let engine = Project::new(&[(
        "src/lib.rs",
        "macro_rules! cfg_rt { ($($i:item)*) => { $($i)* } }\n\
         cfg_rt! {\n    mod rt;\n    /// Starts it.\n    pub fn start() {}\n}\n\
         cfg_if::cfg_if! {\n    if #[cfg(unix)] {\n        fn sys() -> u8 { 1 }\n    } else {\n        fn sys() -> u8 { 2 }\n    }\n}\n\
         bitflags! {\n    /// Some flags.\n    #[derive(Debug)]\n    pub struct Flags: u32 {\n        const A = 1;\n    }\n}\n\
         lazy_static! {\n    static ref TABLE: Vec<u8> = { vec![] };\n    pub static ref OTHER: u8 = 1;\n}\n\
         struct S;\nimpl S {\n    cfg_rt! {\n        fn inner(&self) { let _ = \"é\"; }\n    }\n}\n",
    ), ("src/rt.rs", "pub fn go() {}")])
    .index();
    has(
        &get(&engine, "start"),
        &[
            "inside cfg_rt!",
            "    /// Starts it.\n    pub fn start() {}",
        ],
    );
    has(&get(&engine, "demo::rt::go"), &["src/rt.rs:1-1"]);
    has(
        &get(&engine, "sys"),
        &["2 definitions", "cfg(unix)", "{ 1 }", "cfg(else)", "{ 2 }"],
    );
    let flags = get(&engine, "Flags");
    has(
        &flags,
        &[
            "struct demo::Flags",
            "/// Some flags.",
            "const A = 1;\n    }\n",
        ],
    );
    lacks(&flags, &["bitflags! {"]);
    has(
        &get(&engine, "TABLE"),
        &["static ref TABLE: Vec<u8> = { vec![] };"],
    );
    lacks(&get(&engine, "TABLE"), &["OTHER: u8"]);
    has(
        &get(&engine, "S::inner"),
        &["impl S {\n        fn inner(&self) { let _ = \"é\"; }\n}"],
    );
}

#[test]
fn module_files_are_found_the_way_rustc_finds_them() {
    let engine = Project::new(&[
        (
            "src/lib.rs",
            "mod a;\nmod outer { mod deep; }\n#[path = \"odd/place.rs\"] mod renamed;\n\
             #[cfg_attr(unix, path = \"unix.rs\")]\n#[cfg_attr(windows, path = \"windows.rs\")]\nmod imp;\nmod r#type;\n",
        ),
        ("src/a.rs", "mod b;"),
        ("src/a/b.rs", "fn in_b() {}"),
        ("src/outer/deep/mod.rs", "mod er; fn in_deep() {}"),
        ("src/outer/deep/er.rs", "fn in_deeper() {}"),
        ("src/odd/place.rs", "mod next_door; fn in_place() {}"),
        ("src/odd/next_door.rs", "fn in_next_door() {}"),
        ("src/unix.rs", "fn os() {}"),
        ("src/windows.rs", "fn os() {}"),
        ("src/type.rs", "fn in_type() {}"),
    ])
    .index();
    for path in [
        "demo::a::b::in_b",
        "demo::outer::deep::in_deep",
        "demo::outer::deep::er::in_deeper",
        "demo::renamed::in_place",
        "demo::renamed::next_door::in_next_door",
        "demo::type::in_type",
    ] {
        has(&get(&engine, path), &[&format!("// fn {path}  ")]);
    }
    has(
        &get(&engine, "demo::imp::os"),
        &["2 definitions", "src/unix.rs", "src/windows.rs"],
    );
}

#[test]
fn search_ranks_names_first_and_hides_tests() {
    let engine = Project::new(&[(
        "src/lib.rs",
        "/// Talks about how to parse a glob.\npub fn unrelated() {}\n\
         pub struct GlobParser;\npub fn parse_glob(text: &str) {}\nfn parse() {}\n\
         #[cfg(test)]\nmod tests {\n    fn helper_parse_glob() {}\n    #[test]\n    fn parse_glob_works() {}\n}\n",
    )])
    .index();
    let text = search(&engine, "parse_glob");
    assert!(
        text.starts_with("fn demo::parse_glob  src/lib.rs:4\n    pub fn parse_glob"),
        "{text}"
    );
    has(
        &text,
        &["demo::GlobParser", "demo::unrelated", "2 more in tests"],
    );
    lacks(&text, &["fn demo::parse  ", "helper_parse_glob"]);

    let options = SearchOptions {
        kinds: vec![Kind::Struct],
        limit: 5,
        ..Default::default()
    };
    let text = engine.search("parsing globs", &options);
    assert!(text.starts_with("struct demo::GlobParser"), "{text}");
    lacks(&text, &["fn "]);

    let options = SearchOptions {
        include_tests: true,
        limit: 10,
        ..Default::default()
    };
    has(
        &engine.search("parse_glob", &options),
        &["demo::tests::parse_glob_works"],
    );
    has(
        &search(&engine, "parse zebra"),
        &["No symbol matches every word", "demo::parse"],
    );
    has(&search(&engine, "zebra"), &["No symbols match"]);
    has(&search(&engine, ""), &["No symbols match"]);
}

#[test]
fn search_within() {
    let engine = Project::new(SYNC).index();
    let within = |w: &str| {
        engine.search(
            "fmt",
            &SearchOptions {
                within: Some(w.into()),
                limit: 10,
                ..Default::default()
            },
        )
    };
    has(&within("src/fmt.rs"), &["as Debug>::fmt"]);
    has(&within("src\\fmt.rs"), &["as Debug>::fmt"]);
    has(&within("src"), &["as Debug>::fmt"]);
    has(&within("demo::sync"), &["as Debug>::fmt"]);
    has(
        &within("src/sync/"),
        &["No symbols match", "3 more outside `src/sync/`"],
    );
    has(
        &search(&engine, "Mutex::lock"),
        &["fn demo::sync::mutex::Mutex::lock"],
    );
}

#[test]
fn outlines() {
    let engine = Project::new(SYNC).index();
    let text = engine.outline(None, true);
    has(&text, &["lib demo  src/lib.rs", "mods: sync, fmt"]);

    let text = engine.outline(Some("demo::sync"), true);
    has(
        &text,
        &["pub use mutex::{Mutex, Guard as MutexGuard}", "mod mutex"],
    );

    let text = engine.outline(Some("Mutex"), true);
    has(
        &text,
        &[
            "/// Protects a value.",
            "value: T",
            "   12      pub fn lock(&self) -> Guard\n",
            "fn raw(&self)",
            "impl<T> Debug for Mutex<T>  // src/fmt.rs:3",
            "impl<T> Drop for Mutex<T>",
        ],
    );
    let public = engine.outline(Some("Mutex"), false);
    has(&public, &["pub fn lock", "pub name: String"]);
    lacks(&public, &["fn raw", "value: T"]);

    let text = engine.outline(Some("src/sync/mutex.rs"), true);
    has(
        &text,
        &[
            "mod demo::sync::mutex",
            "impl<T> Mutex<T>",
            "    pub fn lock",
        ],
    );
    has(
        &engine.outline(Some("mutex.rs"), true),
        &["src/sync/mutex.rs"],
    );
    has(
        &engine.outline(Some("gone.rs"), true),
        &["not part of any crate"],
    );
}

#[test]
fn outlines_traits() {
    let engine = Project::new(&[(
        "src/lib.rs",
        "pub trait Shape {\n    type Unit;\n    fn area(\n        &self,\n        scale: u32,\n    ) -> f64;\n    fn name(&self) -> String { String::new() }\n}\n\
         struct Dot;\nimpl Shape for Dot { type Unit = u8; fn area(&self, scale: u32) -> f64 { 0.0 } }\n\
         impl Shape for Vec<u8> { type Unit = u8; fn area(&self, scale: u32) -> f64 { 0.0 } }\n",
    )])
    .index();
    let text = engine.outline(Some("Shape"), true);
    has(
        &text,
        &[
            "fn area(&self, scale: u32) -> f64\n",
            "fn name(&self) -> String  // provided",
            "Implemented by 2 types: Dot, Vec<u8>",
        ],
    );
    has(
        &engine.outline(Some("Vec"), true),
        &["defined elsewhere", "impl Shape for Vec<u8>"],
    );
}

#[test]
fn references_use_what_the_source_proves() {
    let engine = Project::new(&[
        ("src/lib.rs", "pub mod a;\npub mod b;\nmod c;\n"),
        (
            "src/a.rs",
            "pub struct Job { pub id: u8 }\npub type Alias = Job;\n\
             impl Job {\n    pub fn new() -> Self { Self::build() }\n    fn build() -> Self { Job { id: 1 } }\n    pub fn run(&self) -> u8 { self.id }\n    fn again(&self) { self.run(); }\n}\n\
             pub enum Mode { On }\npub fn free() {}\n",
        ),
        (
            "src/b.rs",
            "pub struct Other { id: u8 }\n\
             impl Other {\n    pub fn new() -> Self { Self::new() }\n    pub fn run(&self) { self.run() }\n    fn build() {}\n}\n",
        ),
        (
            "src/c.rs",
            "use crate::{a::{self, Job, Mode, free}, b::Other};\n\
             fn makes() {\n    let j = Job::new();\n    let a = a::Alias::new();\n    let o = Other::new();\n    let v: Vec<u8> = Vec::new();\n    \
             j.run();\n    let run = 1;\n    let _ = (run, Mode::On);\n    free();\n    // Job::new()\n    let _ = \"Job::new\";\n    println!(\"{}\", Job::new().id);\n}\n",
        ),
    ])
    .index();

    let text = engine.references("Job::new", 50);
    has(
        &text,
        &[
            "demo::a::Job::new: 3 uses",
            "    3  let j = Job::new();",
            "    4  let a = a::Alias::new();",
            "println!(\"{}\", Job::new().id)",
            "fn demo::c::makes  src/c.rs",
        ],
    );
    lacks(&text, &["Other::new", "Vec::new", "// Job", "?"]);

    let text = engine.references("Job::run", 50);
    has(
        &text,
        &[
            "    7  fn again(&self) { self.run(); }",
            "    7? j.run();",
            "1 certain",
        ],
    );
    lacks(&text, &["let run", "src/b.rs"]);

    // Private, so nothing outside `a` can be meant.
    let text = engine.references("Job::build", 50);
    has(&text, &["1 use\n", "Self::build()"]);

    has(&engine.references("Mode::On", 50), &["1 use\n", "Mode::On"]);
    let text = engine.references("Job::id", 50);
    has(&text, &["{ self.id }", "Job { id: 1 }", "? println!"]);
    lacks(&text, &["src/b.rs"]);
    let text = engine.references("free", 50);
    has(&text, &["2 uses", "free();", "use crate::"]);
    let text = engine.references("demo::a::Job", 1);
    has(&text, &["more; raise `limit`"]);
}

#[test]
fn references_to_macros() {
    let engine = Project::new(&[(
        "src/lib.rs",
        "macro_rules! log { ($x:expr) => {} }\nfn log() {}\nfn f() { log!(1); log(); }\nmod m {\n    fn g() { log!(2) }\n}\n",
    )])
    .index();
    let ids = engine.index().by_name["log"].len();
    assert_eq!(ids, 2);
    let text = engine.references("log!", 10);
    has(&text, &["2 uses", "log!(1)", "log!(2)"]);
    let text = engine.references("log", 10);
    has(&text, &["1 use\n", "log();"]);
}

#[test]
fn crates_see_each_other_and_only_their_dependencies() {
    let project = Project::new(&[
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"core\", \"app\", \"solo\"]\nresolver = \"2\"\n",
        ),
        ("core/Cargo.toml", &manifest("my-core", "")),
        ("core/src/lib.rs", "mod inner;\npub use inner::Thing;\n"),
        (
            "core/src/inner.rs",
            "pub struct Thing;\nimpl Thing { pub fn go(&self) {} }\n",
        ),
        (
            "app/Cargo.toml",
            &manifest(
                "app",
                "[dependencies]\nrenamed = { package = \"my-core\", path = \"../core\" }\n",
            ),
        ),
        (
            "app/src/main.rs",
            "use renamed::Thing;\nfn main() { app::helper(); Thing.go() }\n",
        ),
        (
            "app/src/lib.rs",
            "pub fn helper() {}\nimpl std::ops::Not for renamed::Thing { fn not(self) {} }\n",
        ),
        ("solo/Cargo.toml", &manifest("solo", "")),
        ("solo/src/lib.rs", "fn f(x: X) { x.go() }\n"),
    ]);
    let engine = project.open();
    has(
        &get(&engine, "my_core::Thing::go"),
        &["my_core::inner::Thing::go"],
    );
    has(
        &engine.outline(Some("Thing"), true),
        &["impl std::ops::Not for renamed::Thing"],
    );
    has(&get(&engine, "main"), &["// fn app::bin::app::main"]);
    has(
        &engine.references("helper", 9),
        &["1 use\n", "fn app::bin::app::main"],
    );
    let text = engine.references("Thing::go", 9);
    has(&text, &["app/src/main.rs"]);
    lacks(&text, &["solo/"]);
}

#[test]
fn picks_up_changes() {
    let project = Project::new(&[("src/lib.rs", "pub fn old() {}\n")]);
    let mut engine = project.open();
    assert!(!engine.refresh());

    project.write("src/lib.rs", "mod extra;\npub fn renamed_now() {}\n");
    assert!(engine.refresh());
    has(&get(&engine, "renamed_now"), &["src/lib.rs:2-2"]);
    has(&get(&engine, "demo::old"), &["was not found"]);

    // The file appears after the `mod` that names it.
    project.write("src/extra.rs", "fn late() {}\n");
    assert!(engine.refresh());
    has(&get(&engine, "demo::extra::late"), &["src/extra.rs"]);

    // Cargo discovers this target by its location.
    project.write("src/bin/tool.rs", "fn main() {}\n");
    assert!(engine.refresh());
    has(&get(&engine, "tool::main"), &["src/bin/tool.rs"]);

    fs::remove_file(project.path().join("src/extra.rs")).unwrap();
    assert!(engine.refresh());
    has(&get(&engine, "late"), &["was not found"]);
    assert!(!engine.refresh());
}

#[test]
fn survives_a_broken_manifest_and_broken_code() {
    let project = Project::new(&[("src/lib.rs", "pub fn fine() {}\npub fn broken( {\n")]);
    let mut engine = project.open();
    has(&get(&engine, "fine"), &["pub fn fine() {}"]);

    project.write("Cargo.toml", "[package\n");
    assert!(engine.refresh());
    has(
        &get(&engine, "fine"),
        &[
            "pub fn fine() {}",
            "Warning: the workspace could not be reloaded",
        ],
    );

    project.write("Cargo.toml", &manifest("demo", ""));
    assert!(engine.refresh());
    lacks(&get(&engine, "fine"), &["Warning"]);
}

#[test]
fn finds_workspaces_below_the_folder() {
    let project = Project::new(&[
        ("Cargo.toml", "x"),
        ("backend/Cargo.toml", &manifest("backend", "")),
        ("backend/src/lib.rs", "pub fn serve() {}\n"),
        ("tools/cli/Cargo.toml", &manifest("cli", "")),
        ("tools/cli/src/main.rs", "fn main() {}\n"),
    ]);
    fs::remove_file(project.path().join("Cargo.toml")).unwrap();
    let engine = project.open();
    has(&get(&engine, "serve"), &["backend/src/lib.rs"]);
    has(&get(&engine, "cli::main"), &["tools/cli/src/main.rs"]);
}

#[test]
fn explains_a_folder_without_rust() {
    let dir = tempfile::tempdir().unwrap();
    let error = Engine::open(dir.path()).err().unwrap();
    has(&format!("{error:#}"), &["no Cargo.toml"]);
}

#[test]
fn includes_files_no_mod_leads_to() {
    let engine = Project::new(&[
        ("src/lib.rs", ""),
        ("src/forgotten.rs", "fn orphan() {}\n"),
        ("fixtures/broken.rs", "fn not_ours() {}\n"),
    ])
    .index();
    has(
        &get(&engine, "orphan"),
        &["demo::forgotten::orphan", "file not reached by any `mod`"],
    );
    has(&get(&engine, "not_ours"), &["was not found"]);
}

#[test]
fn cuts_very_long_items_with_directions() {
    let body: String = (0..2000)
        .map(|i| format!("    let x{i} = {i}; // é\n"))
        .collect();
    let source = format!("fn small() {{}}\nfn huge() {{\n{body}}}\n");
    let engine = Project::new(&[("src/lib.rs", &source)]).index();
    let text = get(&engine, "huge");
    assert!(text.len() < 26_000);
    // The line it says to continue from must be the first one it left out.
    let next: usize = text
        .split("from line ")
        .nth(1)
        .unwrap()
        .split(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let line = source.lines().nth(next - 1).unwrap();
    let previous = source.lines().nth(next - 2).unwrap();
    assert!(!text.contains(line) && text.contains(previous), "{next}");
    let many: Vec<String> = vec!["huge".into(); 10];
    assert!(engine.get(&many).len() < 66_000);
}

#[test]
fn windows_line_endings() {
    let engine = Project::new(&[(
        "src/lib.rs",
        "/// Doc.\r\npub fn a(\r\n    x: u8,\r\n) {}\r\n\r\nfn b() {}\r\n",
    )])
    .index();
    has(&search(&engine, "a"), &["src/lib.rs:2", "pub fn a(x: u8)"]);
    has(&get(&engine, "b"), &["src/lib.rs:6-6"]);
}
