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
fn items_in_labelled_blocks_inside_macros() {
    let engine = Project::new(&[(
        "src/lib.rs",
        "pub struct S;\nimpl S {\n    variants! {\n        stable: {\n            /// Old.\n            fn poll(&self) -> u8 { 1 }\n        },\n        \
         unstable: {\n            fn poll(&self) -> u8 { 2 }\n            cfg_rt! { fn deep(&self) {} }\n        }\n    }\n    \
         fn run(&self) { self.poll(); }\n}\n\
         variants! {\n    stable => { pub fn free() {} mod inner { pub fn leaf() {} } }\n    #[cfg(test)] unstable => { pub fn checked() {} }\n}\n\
         odd! {\n    pub Mock<T> { fn mocked(); }\n    impl<A, B> Trait<A, B> for S where { fn hidden() {} } !\n    code: { let x = 1; fn local() {} }\n    #[cfg(test)] const X: u8 = 1;\n    other: { fn later() {} }\n}\n",
    )])
    .index();
    has(
        &get(&engine, "S::poll"),
        &[
            "2 definitions",
            "src/lib.rs:5-6",
            "src/lib.rs:9-9",
            "inside variants!",
            "            /// Old.\n            fn poll(&self) -> u8 { 1 }",
            "{ 2 }",
        ],
    );
    has(&get(&engine, "S::deep"), &["inside cfg_rt!"]);
    has(&get(&engine, "demo::free"), &["pub fn free() {}"]);
    has(&get(&engine, "demo::inner::leaf"), &["pub fn leaf() {}"]);
    has(&get(&engine, "checked"), &["cfg(test)"]);
    assert_eq!(use_lines(&engine, "S::poll"), (vec![13], vec![]));
    // The attribute belongs to the constant before it.
    lacks(&get(&engine, "later"), &["cfg(", "not found"]);
    // Neither a method of some impl nor a function in a block of code is a free function.
    for name in ["hidden", "local", "mocked"] {
        has(&get(&engine, name), &["was not found"]);
    }
}

#[test]
fn functions_named_like_their_module() {
    let engine = Project::new(&[
        (
            "src/lib.rs",
            "pub mod io;\npub mod time;\nfn time_it() { time::now(); }\n",
        ),
        (
            "src/io/mod.rs",
            "mod flush;\npub use self::flush::{flush, Flush};\nmod seek;\npub use seek::*;\n\
             fn f() {\n    flush();\n    flush::<u8>();\n    flush::helper();\n    seek();\n}\n",
        ),
        (
            "src/io/flush.rs",
            "pub struct Flush;\npub fn flush() {}\npub fn helper() {}\n",
        ),
        ("src/io/seek.rs", "pub fn seek() {}\n"),
        ("src/time.rs", "pub fn now() {}\n"),
        (
            "tests/io.rs",
            "use demo::io::flush;\n#[test]\nfn time() {\n    flush();\n}\n",
        ),
    ])
    .index();
    for path in [
        "flush",
        "io::flush",
        "demo::io::flush",
        "flush::flush",
        "demo::io::flush::flush",
    ] {
        has(&get(&engine, path), &["pub fn flush() {}"]);
        // `flush::helper()` and the `mod` line only name the module.
        assert_eq!(use_lines(&engine, path), (vec![1, 2, 4, 6, 7], vec![]));
    }
    has(&get(&engine, "flush"), &["flush is also a module"]);
    lacks(&get(&engine, "flush::flush"), &["also a module"]);
    assert_eq!(use_lines(&engine, "seek"), (vec![9], vec![]));
    // Neither the module here nor one from an earlier glob hides the function.
    let globs = Project::new(&[(
        "src/lib.rs",
        "mod fs {}\nmod os { pub mod fs {} }\nmod imp { pub fn fs() {} }\n\
         use self::os::*;\nuse self::imp::*;\nfn f() { fs(); }\n",
    )])
    .index();
    assert_eq!(use_lines(&globs, "imp::fs"), (vec![6], vec![]));
    // Outlines are about modules.
    for path in ["flush", "io::flush", "demo::io::flush"] {
        has(&engine.outline(Some(path), false), &["pub fn helper()"]);
    }
    // A test with the module's name does not hide the module.
    has(&get(&engine, "time"), &["demo::time is a module"]);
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
        text.starts_with(
            "// fn demo::parse_glob  src/lib.rs:4-4\npub fn parse_glob(text: &str) {}\n\nstruct demo::GlobParser  src/lib.rs:3\n"
        ),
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
    assert!(text.starts_with("// struct demo::GlobParser"), "{text}");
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
fn search_shows_the_source_of_a_clear_match() {
    let long = "    step();\n".repeat(500);
    let source = format!(
        "pub struct Robot;\nimpl Robot {{\n    /// Moves.\n    pub fn walk(&self) {{ self.step() }}\n    \
         fn step(&self) {{}}\n}}\npub fn walk_far() {{}}\n\
         pub mod a {{ pub fn twin() {{ one() }} }}\npub mod b {{ pub fn twin() {{ two() }} }}\n\
         pub fn endless() {{\n{long}}}\npub mod place {{}}\n\
         const MAX_AGE: u8 = 9;\npub fn maxage() {{}}\n"
    );
    let engine = Project::new(&[("src/lib.rs", &source)]).index();

    // The only item with that name. Others that contain the words keep to one signature.
    let text = search(&engine, "walk");
    assert!(
        text.starts_with(
            "// fn demo::Robot::walk  src/lib.rs:3-4\nimpl Robot {\n    /// Moves.\n    pub fn walk(&self) { self.step() }\n}\n\n"
        ),
        "{text}"
    );
    has(
        &text,
        &["fn demo::walk_far  src/lib.rs:7\n    pub fn walk_far()"],
    );
    // The only match at all.
    has(&search(&engine, "walk far"), &["pub fn walk_far() {}"]);

    // The exact spelling wins.
    has(&search(&engine, "MAX_AGE"), &["MAX_AGE: u8 = 9;"]);
    lacks(&search(&engine, "max age"), &["u8 = 9;"]);

    // Two items share the name, or not every word was found.
    lacks(&search(&engine, "twin"), &["one()", "two()"]);
    has(&search(&engine, "a::twin"), &["one()"]);
    lacks(&search(&engine, "walk zebra"), &["self.step()"]);
    // Too long, or a module.
    lacks(&search(&engine, "endless"), &["step();"]);
    has(
        &search(&engine, "endless"),
        &["fn demo::endless  src/lib.rs:10"],
    );
    has(&search(&engine, "place"), &["mod demo::place  src/lib.rs"]);
}

#[test]
fn search_prefers_an_item_to_a_module_of_the_same_name() {
    let engine = Project::new(&[(
        "src/lib.rs",
        "pub mod parser { pub fn other() {} }\npub struct Parser { depth: u8 }\n",
    )])
    .index();
    let text = search(&engine, "parser");
    assert!(
        text.starts_with("// struct demo::Parser  src/lib.rs:2-2\npub struct Parser { depth: u8 }"),
        "{text}"
    );
}

#[test]
fn search_keeps_the_signature_when_the_file_is_gone() {
    let project = Project::new(&[("src/lib.rs", "pub fn walk(far: bool) {}\n")]);
    let engine = project.open();
    fs::remove_file(project.path().join("src/lib.rs")).unwrap();
    let text = search(&engine, "walk");
    assert!(
        text.starts_with("fn demo::walk  src/lib.rs:1\n    pub fn walk(far: bool)"),
        "{text}"
    );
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
            "\n12     pub fn lock(&self) -> Guard\n",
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
fn file_outlines_are_brief() {
    let engine = Project::new(&[(
        "src/lib.rs",
        "pub struct Dot;\nimpl Dot {\n    pub fn each<F>(f: F) where F: Fn() {}\n}\n\
         impl Iterator for Dot {\n    type Item = u8;\n    fn next(&mut self) -> Option<u8> { None }\n}\n\
         impl Copy for Dot where u8: Copy {}\nconst SQL: &str = \"a where b\";\n\
         #[cfg(test)]\nmod tests {\n    struct Fake;\n    impl Drop for Fake { fn drop(&mut self) {} }\n    \
         mod inner { fn deep() {} }\n    #[test]\n    fn works() {}\n}\n",
    )])
    .index();
    let text = engine.outline(Some("src/lib.rs"), true);
    has(
        &text,
        &[
            "\n3     pub fn each<F>(f: F) where …\n",
            "\n5 impl Iterator for Dot { type Item = u8, next }\n",
            "\n9 impl Copy for Dot where …\n",
            "a where b",
            "mod tests  // 3 items, outline demo::tests  // cfg(test)\n",
        ],
    );
    lacks(&text, &["Fake", "deep", "works"]);
    // What was left out is one call away.
    has(
        &engine.outline(Some("demo::tests"), true),
        &["struct Fake", "mod inner", "fn works()"],
    );
    has(&engine.outline(Some("Dot"), true), &["where F: Fn()"]);
}

#[test]
fn only_the_test_twin_of_a_module_is_folded() {
    let engine = Project::new(&[(
        "src/lib.rs",
        "#[cfg(test)]\nmod imp { fn fake() {} }\n#[cfg(not(test))]\nmod imp { pub fn real() {} }\n",
    )])
    .index();
    let text = engine.outline(Some("src/lib.rs"), true);
    has(
        &text,
        &[
            "2 mod imp  // 1 items, outline demo::imp  // cfg(test)\n",
            "4 mod imp  // cfg(not(test))\n",
            "pub fn real()",
        ],
    );
    lacks(&text, &["fake"]);
}

#[test]
fn files_of_tests_are_listed_in_full() {
    let engine = Project::new(&[
        ("src/lib.rs", "#[cfg(test)]\nmod checks;\n"),
        ("src/checks.rs", "mod inner {\n    fn deep() {}\n}\n"),
        ("tests/it.rs", "mod helpers {\n    fn help() {}\n}\n"),
    ])
    .index();
    has(&engine.outline(Some("src/checks.rs"), true), &["fn deep()"]);
    has(&engine.outline(Some("tests/it.rs"), true), &["fn help()"]);
}

#[test]
fn answers_several_questions_at_once() {
    let engine = Project::new(SYNC).index();
    let ask = |questions: &[&str]| {
        let questions: Vec<String> = questions.iter().map(|q| q.to_string()).collect();
        engine.each(&questions, |q| engine.outline(Some(q), true))
    };
    has(&ask(&[]), &["list is empty"]);
    assert_eq!(ask(&["Mutex"]), engine.outline(Some("Mutex"), true));
    let text = ask(&["Mutex", "gone.rs"]);
    assert!(text.starts_with("## Mutex\nstruct "), "{text}");
    has(&text, &["\n\n## gone.rs\n", "not part of any crate"]);

    let long = vec!["x".to_string(); 3];
    let text = engine.each(&long, |_| "y".repeat(40_000));
    assert_eq!(text.matches("Left out").count(), 2);
}

#[test]
fn outlines_traits() {
    let engine = Project::new(&[(
        "src/lib.rs",
        "pub trait Shape {\n    type Unit;\n    fn area(\n        &self,\n        scale: u32,\n    ) -> f64;\n    fn name(&self) -> String { String::new() }\n}\n\
         struct Dot;\nimpl Shape for Dot { type Unit = u8; fn area(&self, scale: u32) -> f64 { 0.0 } }\n\
         impl Shape for Vec<u8> { type Unit = u8; fn area(&self, scale: u32) -> f64 { 0.0 } }\n\
         #[cfg(test)]\nmod tests { struct A; impl super::Shape for A {} struct B; impl super::Shape for B {} }\n",
    )])
    .index();
    let text = engine.outline(Some("Shape"), true);
    has(
        &text,
        &[
            "fn area(&self, scale: u32) -> f64\n",
            "fn name(&self) -> String  // provided",
            "Implemented by 2 types:\nsrc/lib.rs: 10 Dot, 11 Vec<u8>\nAnd by 2 types in tests.\n",
        ],
    );
    has(
        &engine.outline(Some("Vec"), true),
        &["defined elsewhere", "impl Shape for Vec<u8>"],
    );
}

#[test]
fn implementors_that_share_a_name_or_are_tests() {
    let engine = Project::new(&[
        (
            "src/lib.rs",
            "pub trait Shape {}\nmod a;\nmod b;\npub trait Into2<T> {}\n",
        ),
        (
            "src/a.rs",
            "struct Error;\nimpl crate::Shape for Error {}\n",
        ),
        (
            "src/b.rs",
            "struct Error;\nimpl crate::Shape for Error {}\n\
             mod inner {\n    struct Error;\n    impl crate::Shape for Error {}\n}\n\
             #[cfg(test)] impl crate::Into2<u8> for Error {}\nimpl crate::Into2<u16> for Error {}\n",
        ),
        (
            "tests/it.rs",
            "trait Fake {}\nstruct One;\nimpl Fake for One {}\nimpl demo::Shape for One {}\n",
        ),
    ])
    .index();
    has(
        &engine.outline(Some("Shape"), true),
        &["by 3 types:\nsrc/a.rs: 2 Error\nsrc/b.rs: 2 Error, 5 Error\nAnd by 1 types in tests.\n"],
    );
    has(
        &engine.outline(Some("Into2"), true),
        &["by 1 types:\nsrc/b.rs: 8 Error\n"],
    );
    has(
        &engine.outline(Some("Fake"), true),
        &["by 1 types:\ntests/it.rs: 3 One\n"],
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
            "\n  3 let j = Job::new();",
            "\n  4 let a = a::Alias::new();",
            "println!(\"{}\", Job::new().id)",
            "\nsrc/c.rs  mod demo::c\nfn makes\n",
        ],
    );
    lacks(&text, &["Other::new", "Vec::new", "// Job", "?"]);

    let text = engine.references("Job::run", 50);
    has(
        &text,
        &[
            "\n  7 fn again(&self) { self.run(); }",
            "\n  7? j.run();",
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
        &["1 use\n", "app/src/main.rs  mod app::bin::app\nfn main\n"],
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
    has(
        &search(&engine, "a"),
        &["src/lib.rs:1-4", "pub fn a(\r\n    x: u8,\r\n) {}"],
    );
    has(&get(&engine, "b"), &["src/lib.rs:6-6"]);
}

/// Line numbers of certain and possible uses, in the order of the source.
fn use_lines(engine: &Engine, symbol: &str) -> (Vec<usize>, Vec<usize>) {
    let (mut certain, mut possible) = (vec![], vec![]);
    for line in engine.references(symbol, 200).lines() {
        let number = line.trim_start().split(' ').next().unwrap_or("");
        let (number, is_possible) = match number.strip_suffix('?') {
            Some(number) => (number, true),
            None => (number, false),
        };
        // The heading also counts the uses: "1 certain. 2 marked ?".
        if line.contains(" certain. ") {
            continue;
        }
        if let Ok(number) = number.parse() {
            if is_possible {
                &mut possible
            } else {
                &mut certain
            }
            .push(number);
        }
    }
    certain.sort_unstable();
    possible.sort_unstable();
    (certain, possible)
}

#[test]
fn references_name_each_file_once() {
    let engine = Project::new(&[(
        "src/lib.rs",
        "pub fn go() {}\npub struct Dot;\nimpl Drop for Dot { fn drop(&mut self) { go() } }\n\
         fn a() { go() }\nfn b() { go() }\nstatic X: () = go();\n",
    )])
    .index();
    let text = engine.references("go", 9);
    assert_eq!(text.matches("src/lib.rs").count(), 1, "{text}");
    has(
        &text,
        &[
            "src/lib.rs  mod demo\n",
            "\nfn <Dot as Drop>::drop\n  3 ",
            "\nfn a\n  4 ",
            "\nfn b\n  5 ",
        ],
    );
}

#[test]
fn references_after_ranges_pointers_and_in_bounds() {
    let engine = Project::new(&[(
        "src/lib.rs",
        "pub const MAX: usize = 4;\n\
         pub struct Foo { pub id: u8 }\n\
         pub trait Tr {}\n\
         pub fn make() -> u8 { 0 }\n\
         fn a() { for _ in 0..MAX {} }\n\
         fn b(s: &[u8]) -> &[u8] { &s[..MAX] }\n\
         fn c() { for _ in 0..=MAX {} }\n\
         fn d<'a>(x: &'a mut Foo) {}\n\
         fn e(x: *const Foo) {}\n\
         fn f(x: *mut Foo) {}\n\
         fn g() where u8: Copy, Foo: Tr {}\n\
         fn h(x: Foo) { let Foo { .. } = x; }\n\
         fn i() { let _ = 0..make(); }\n\
         fn j() { let Foo = 1; }\n\
         struct K { Foo: u8 }\n\
         struct L<Foo: Tr>(Foo);\n",
    )])
    .index();
    assert_eq!(use_lines(&engine, "MAX"), (vec![5, 6, 7], vec![]));
    assert_eq!(use_lines(&engine, "make"), (vec![13], vec![]));
    let (foo, _) = use_lines(&engine, "Foo");
    assert_eq!(foo[..5], [8, 9, 10, 11, 12]);
    assert!(!foo.contains(&14) && !foo.contains(&15), "{foo:?}");
}

#[test]
fn references_to_fields_in_shorthand_and_through_aliases() {
    let engine = Project::new(&[(
        "src/lib.rs",
        "pub struct Foo { pub id: u8 }\n\
         pub struct Bar { pub id: u8 }\n\
         pub type Short = Foo;\n\
         fn a(id: u8) -> Foo { let x = Foo { id }; x }\n\
         fn b(x: Foo) { let Foo { id } = x; }\n\
         fn c(x: Foo) { let Foo { ref id, .. } = x; }\n\
         fn d(x: Foo) { let Foo { mut id } = x; }\n\
         fn e() { Short { id: 1 }; }\n\
         fn f(id: u8) { Bar { id }; }\n\
         fn g(id: Foo) -> Foo { id }\n\
         fn h(id: &Foo) -> &Foo { id }\n\
         impl Foo { fn i(id: Self) -> Self { id } }\n\
         impl Foo { fn j(id: u8) -> Self { Self { id } } }\n",
    )])
    .index();
    assert_eq!(
        use_lines(&engine, "Foo::id"),
        (vec![4, 5, 6, 7, 8, 13], vec![])
    );
    assert_eq!(use_lines(&engine, "Bar::id"), (vec![9], vec![]));
}

#[test]
fn local_variables_are_not_uses_of_a_function() {
    let engine = Project::new(&[(
        "src/lib.rs",
        "pub fn count() -> u8 { 1 }\n\
         fn a() { let count = 3; drop(count); }\n\
         fn b(x: u8, count: u8) { drop(count); }\n\
         fn c() { let count = count(); }\n\
         fn d() { { let count = 3; } count(); }\n\
         fn e() { [1].map(count); }\n\
         fn f(x: Option<u8>) { if let Some(count) = x {} }\n\
         fn g(x: Option<u8>) { match x { Some(count) => {} None => {} } }\n\
         fn h() { for count in 0..3 {\n\
         drop(count) } }\n\
         fn i() { [1].map(|count| 1); }\n\
         fn j(x: u8) { match x { 1 => drop(count), 2 => {} _ => {} } }\n\
         fn k() { let mut count = 3;\n\
         { drop(count) } }\n\
         impl Tr for Foo { fn l() { drop(count) } }\n\
         fn m(x: bool) { if x { drop(count) } if x {} }\n\
         fn n() { S { a: 1, count: count() }; }\n\
         fn o(a: u8, b: u8) { a | count | b; }\n\
         fn p(x: u8) { match x { count if x > 1 => {} _ => {} } }\n",
    )])
    .index();
    assert_eq!(
        use_lines(&engine, "count"),
        (vec![4, 5, 6, 12, 15, 16, 17, 18], vec![10])
    );
}

#[test]
fn variables_of_other_functions_do_not_hide_a_function() {
    let engine = Project::new(&[(
        "src/lib.rs",
        "pub const fn count() -> usize { 1 }\n\
         fn a(count: u8) {}\n\
         pub const N: usize = count();\n\
         fn b(count: u8) { const N: usize = count(); }\n\
         fn c(count: u8) {}\n\
         struct D([u8; count()]);\n\
         fn e(count: u8) {}\n\
         mod m { use super::*; static S: usize = count(); }\n\
         fn f(call: fn(count: u8)) { count(); }\n\
         fn g(count: u8, x: [u8; 4]) -> [u8; 4] { drop(count); x }\n\
         fn h<const M: usize>(count: u8) { if true { drop(count); } drop(count); }\n\
         fn i(count: u8) { let n = const { 1 }; drop(count); }\n",
    )])
    .index();
    assert_eq!(use_lines(&engine, "count"), (vec![3, 4, 6, 8, 9], vec![]));
}

#[test]
fn search_understands_crate_and_the_root_folder() {
    let engine = Project::new(&[(
        "src/lib.rs",
        "pub mod a { pub struct Foo; }\npub struct Bar;\n",
    )])
    .index();
    has(&search(&engine, "crate::Bar"), &["struct demo::Bar"]);
    has(&search(&engine, "crate::a::Foo"), &["struct demo::a::Foo"]);
    for within in ["crate", ".", "./"] {
        let options = SearchOptions {
            within: Some(within.into()),
            limit: 10,
            ..SearchOptions::default()
        };
        has(&engine.search("Foo", &options), &["struct demo::a::Foo"]);
    }
}

#[test]
fn modules_that_glob_import_each_other_are_quick_to_index() {
    // Following every route between 16 modules would never finish.
    let mut source = String::new();
    for i in 0..16 {
        source += &format!("pub mod m{i} {{\n");
        for j in (0..16).filter(|j| *j != i) {
            source += &format!("pub use super::m{j}::*;\n");
        }
        source += &format!(
            "pub struct S{i};\nimpl Missing for S{i} {{}}\nmod sys {{}}\nimpl sys::T {{}}\n}}\n"
        );
    }
    source += "pub mod last { use super::m0::*; impl S15 { pub fn hit(&self) {} } }\n";
    let engine = Project::new(&[("src/lib.rs", &source)]).index();
    has(&get(&engine, "S15::hit"), &["// fn demo::m15::S15::hit  "]);
}

#[test]
fn exported_macros_live_at_the_crate_root() {
    let engine = Project::new(&[(
        "src/lib.rs",
        "pub mod macros {\n    #[macro_export]\n    macro_rules! mine { () => {} }\n}\n",
    )])
    .index();
    let text = search(&engine, "mine");
    has(&text, &["macro demo::mine  src/lib.rs:2-3"]);
    lacks(&text, &["exported as"]);
}

#[test]
fn references_through_imports_inside_functions() {
    let engine = Project::new(&[
        (
            "src/lib.rs",
            "mod a;\nmod b;\nmod c;\n",
        ),
        (
            "src/a.rs",
            "pub struct Sep { pub size: u8 }\nimpl Sep { pub fn new() {} }\npub fn run() {}\n",
        ),
        (
            "src/b.rs",
            "pub struct Other;\nimpl Other { pub fn new() {} }\npub fn run() {}\n",
        ),
        (
            "src/c.rs",
            "use crate::b::run;\n\
             fn f() {\n    use crate::a::Sep as S;\n    S::new();\n    S { size: 1 };\n\
             {\n        use crate::b::Other as S;\n        S::new();\n    }\n}\n\
             fn g() {\n    S::new();\n    run();\n}\n\
             fn h() {\n    use crate::{a::{self, run}, b};\n    run();\n    a::run();\n    b::run();\n}\n\
             wrap! { fn i() {\n    use crate::a::Sep as T;\n    T::new();\n} }\n",
        ),
    ])
    .index();
    assert_eq!(use_lines(&engine, "Sep::new"), (vec![4, 23], vec![]));
    assert_eq!(use_lines(&engine, "Other::new"), (vec![8], vec![]));
    assert_eq!(use_lines(&engine, "Sep::size"), (vec![5], vec![]));
    assert_eq!(use_lines(&engine, "a::run"), (vec![16, 17, 18], vec![]));
    assert_eq!(use_lines(&engine, "b::run"), (vec![1, 13, 19], vec![]));
}

#[test]
fn imports_inside_functions_keep_to_their_scope_and_names() {
    let engine = Project::new(&[(
        "src/lib.rs",
        "pub mod a { pub struct Sep; impl Sep { pub fn new() {} } }\n\
         mod outer {\n    use crate::a::Sep as S;\n    mod inner {\n\
         pub struct S; impl S { pub fn new() {} }\n        fn f() { S::new(); }\n    }\n\
         fn g() { S::new(); }\n}\n\
         pub mod log { pub fn log() {} pub fn init() {} }\n\
         fn h() {\n    use crate::log::{self, log};\n    log();\n    log::init();\n}\n\
         fn i() {\n    use crate::log::{log, self};\n    log();\n    log::init();\n}\n",
    )])
    .index();
    assert_eq!(use_lines(&engine, "Sep::new"), (vec![8], vec![]));
    assert_eq!(use_lines(&engine, "inner::S::new"), (vec![6], vec![]));
    assert_eq!(
        use_lines(&engine, "log::log"),
        (vec![12, 13, 17, 18], vec![])
    );
    assert_eq!(use_lines(&engine, "log::init"), (vec![14, 19], vec![]));

    // An import of a module does not hide a function, nor the other way round.
    let engine = Project::new(&[(
        "src/lib.rs",
        "pub mod log { pub fn log() {} }\npub mod a { pub fn run() {} }\n\
         pub mod b {\n    use crate::log::log;\n    mod run { pub fn helper() {} }\n\
         fn f() {\n        use crate::log;\n        log();\n    }\n\
         fn g() {\n        use crate::a::run;\n        run();\n        run::helper();\n    }\n\
         fn h() {\n        use crate::a::run as log;\n        log();\n    }\n}\n",
    )])
    .index();
    assert_eq!(use_lines(&engine, "run::helper"), (vec![13], vec![]));
    assert_eq!(use_lines(&engine, "log::log"), (vec![4, 8], vec![]));
    assert_eq!(use_lines(&engine, "a::run"), (vec![11, 12, 16], vec![]));
    // An unfinished `use` does not take in the code after it.
    let engine = Project::new(&[(
        "src/lib.rs",
        "pub fn count() {}\nfn f(count: u8) {\n    use crate::count as c\n    drop(count);\n}\n",
    )])
    .index();
    assert_eq!(use_lines(&engine, "count"), (vec![3], vec![]));
}

#[test]
fn paths_before_a_colon_in_macros_are_uses() {
    let engine = Project::new(&[(
        "src/lib.rs",
        "pub mod io { pub struct Stdin; }\n\
         check!(crate::io::Stdin: Send & Sync);\n\
         fn f(Stdin: u8) {}\n",
    )])
    .index();
    assert_eq!(use_lines(&engine, "Stdin"), (vec![2], vec![]));
}
