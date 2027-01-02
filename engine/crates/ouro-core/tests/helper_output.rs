use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};
use syn::{Attribute, Meta, Token};

fn needs_test(meta: &Meta) -> bool {
    match meta {
        Meta::Path(path) => path.is_ident("test"),
        Meta::List(list) => {
            let args = list
                .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                .unwrap_or_default();
            if list.path.is_ident("all") {
                args.iter().any(needs_test)
            } else if list.path.is_ident("any") {
                !args.is_empty() && args.iter().all(needs_test)
            } else {
                false
            }
        }
        _ => false,
    }
}

fn test_only(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("test")
            || (a.path().is_ident("cfg") && a.parse_args::<Meta>().is_ok_and(|m| needs_test(&m)))
    })
}

#[derive(Default)]
struct Calls {
    function: String,
    found: BTreeMap<String, usize>,
}

impl Calls {
    fn record(&mut self, method: &str) {
        if matches!(method, "output" | "wait_with_output") {
            *self
                .found
                .entry(format!("{}:{method}", self.function))
                .or_default() += 1;
        }
    }

    fn scan_macro_tokens(&mut self, tokens: proc_macro2::TokenStream) {
        use proc_macro2::{Delimiter, TokenTree};
        let tokens: Vec<_> = tokens.into_iter().collect();
        for window in tokens.windows(3) {
            if let [
                TokenTree::Punct(prefix),
                TokenTree::Ident(method),
                TokenTree::Group(args),
            ] = window
                && matches!(prefix.as_char(), '.' | ':')
                && args.delimiter() == Delimiter::Parenthesis
            {
                self.record(&method.to_string());
            }
        }
        for token in tokens {
            if let TokenTree::Group(group) = token {
                self.scan_macro_tokens(group.stream());
            }
        }
    }
}

impl<'ast> Visit<'ast> for Calls {
    fn visit_macro(&mut self, item: &'ast syn::Macro) {
        self.scan_macro_tokens(item.tokens.clone());
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if !test_only(&item.attrs) {
            visit::visit_item_mod(self, item);
        }
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        if !test_only(&item.attrs) {
            visit::visit_item_impl(self, item);
        }
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if !test_only(&item.attrs) {
            let previous = std::mem::replace(&mut self.function, item.sig.ident.to_string());
            visit::visit_item_fn(self, item);
            self.function = previous;
        }
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if !test_only(&item.attrs) {
            let previous = std::mem::replace(&mut self.function, item.sig.ident.to_string());
            visit::visit_impl_item_fn(self, item);
            self.function = previous;
        }
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        self.record(&call.method.to_string());
        visit::visit_expr_method_call(self, call);
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let syn::Expr::Path(path) = &*call.func
            && path.path.segments.len() > 1
            && let Some(last) = path.path.segments.last()
        {
            self.record(&last.ident.to_string());
        }
        visit::visit_expr_call(self, call);
    }
}

/// Where the test-only `mod name;` lines at the top of a file keep their code, without `.rs`.
/// One with a `#[path]` or inside another module isn't followed, so its calls are still reported.
fn test_only_modules(path: &Path, file: &syn::File) -> Vec<PathBuf> {
    let inside = match path.file_stem().and_then(|name| name.to_str()) {
        Some("lib" | "main" | "mod") => path.with_file_name(""),
        _ => path.with_extension(""),
    };
    file.items
        .iter()
        .filter_map(|item| match item {
            syn::Item::Mod(item)
                if item.content.is_none()
                    && test_only(&item.attrs)
                    && !item.attrs.iter().any(|a| a.path().is_ident("path")) =>
            {
                Some(inside.join(item.ident.to_string()))
            }
            _ => None,
        })
        .collect()
}

fn sources(path: &Path, files: &mut Vec<(PathBuf, syn::File)>) {
    for entry in std::fs::read_dir(path).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, files);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let source = std::fs::read_to_string(&path).unwrap();
            files.push((path, syn::parse_file(&source).unwrap()));
        }
    }
}

fn scan(root: &Path, path: &Path, found: &mut BTreeMap<String, usize>) {
    let mut files = Vec::new();
    sources(path, &mut files);
    let tests: Vec<_> = files
        .iter()
        .flat_map(|(path, file)| test_only_modules(path, file))
        .collect();
    for (path, file) in &files {
        if !tests
            .iter()
            .any(|test| path.with_extension("").starts_with(test))
        {
            let mut calls = Calls::default();
            calls.visit_file(file);
            let file = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            for (call, count) in calls.found {
                found.insert(format!("{file}:{call}"), count);
            }
        }
    }
}

#[test]
fn runtime_adds_no_eof_dependent_helper_waits() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut found = BTreeMap::new();
    for group in ["crates", "senses"] {
        for entry in std::fs::read_dir(root.join(group)).unwrap() {
            let src = entry.unwrap().path().join("src");
            if src.is_dir() {
                scan(&root, &src, &mut found);
            }
        }
    }
    // Audited by the #5167 author, 2026-12-30. These are existing sites, not permission
    // for another wait. #5085's completed migrations are excluded; #4965 owns procinfo.
    let approved: BTreeMap<String, usize> = [
        ("crates/ouro-sandbox/src/procinfo.rs:inspect:output", 1),
        // The non-Linux/non-macOS fallback added on main; macOS now reads the kernel.
        ("crates/ouro-sandbox/src/procinfo.rs:processes:output", 1),
        // Main's xz-to-tar pipeline owns stdin and both children; not migrated by #5167.
        ("crates/ouro-core/src/tools.rs:unpack:output", 1),
        ("crates/ouro-core/src/tools.rs:unpack:wait_with_output", 1),
        // These send voice tool replies, not process output (audited 2027-01-02).
        ("senses/sense-voice/src/talk.rs:tool:output", 10),
        ("senses/sense-voice/src/talk.rs:stays:output", 1),
        ("senses/sense-voice/src/talk.rs:keys_sent:output", 2),
        // Windows backends cannot inherit unrelated processes' handles on macOS.
        ("crates/ouro-core/src/turn.rs:is_os_pid_alive:output", 1),
        (
            "crates/ouro-daemon/src/heart/copies.rs:os_machine_id:output",
            1,
        ),
        (
            "crates/ouro-core/src/ouro_cli.rs:capture:wait_with_output",
            1,
        ),
        (
            "crates/ouro-core/src/process.rs:output_once_ended:output",
            1,
        ),
        (
            "senses/sense-a2a/src/keystore/sealed.rs:host_machine_id:output",
            1,
        ),
        // Standalone build/terminal/benchmark readers, not helpers a turn waits for.
        ("crates/ouro-cli/src/chat_render.rs:stty:output", 1),
        ("crates/ouro-cli/src/memory.rs:read:output", 1),
        ("crates/ouro-cli/src/serve_v1.rs:ancestors:output", 1),
        (
            "crates/ouro-eval/src/bench.rs:read_process_rss_bytes:output",
            2,
        ),
        ("crates/ouro-eval/src/bench.rs:run_budget_bench:output", 1),
    ]
    .map(|(site, count)| (site.to_string(), count))
    .into_iter()
    .collect();
    let new: Vec<_> = found
        .iter()
        .filter(|(site, count)| approved.get(*site).copied().unwrap_or(0) < **count)
        .collect();
    assert!(
        new.is_empty(),
        "new EOF-dependent helper waits; use OutputOnceEnded or a deadline: {new:#?}"
    );
}

#[test]
fn helper_wait_guard_sees_formatted_and_associated_calls_but_not_test_fixtures() {
    let mut calls = Calls::default();
    calls.visit_file(
        &syn::parse_file(
            r#"
            fn run() {
                command
                    .output ();
                Command::output(&mut command);
                child.wait_with_output();
                let _ = format!("{:?}", Command::new("helper").output());
                some_macro!({ child.wait_with_output() });
                let text = ".output()";
            }
            #[cfg(all(unix, test))]
            mod fixture { fn run() { command.output(); } }
            #[cfg(any(test, target_os = "macos"))]
            fn also_runtime() { command.output(); }
            #[test]
            fn fixture() { command.output(); }
            "#,
        )
        .unwrap(),
    );
    assert_eq!(
        calls.found,
        BTreeMap::from([
            ("also_runtime:output".into(), 1),
            ("run:output".into(), 3),
            ("run:wait_with_output".into(), 2),
        ])
    );
}

#[test]
fn helper_wait_guard_skips_a_test_module_in_its_own_file_and_nothing_beside_it() {
    let dir = tempfile::tempdir().unwrap();
    let waits = "fn run() { command.output(); }";
    for (file, source) in [
        ("lib.rs", "mod calls; #[cfg(test)] mod checks;"),
        ("checks/mod.rs", "mod deeper;"),
        ("checks/deeper.rs", waits),
        ("calls.rs", "mod live; #[cfg(test)] mod held;"),
        ("calls/held.rs", waits),
        ("calls/live.rs", waits),
        ("held.rs", waits),
    ] {
        let path = dir.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, source).unwrap();
    }
    let mut found = BTreeMap::new();
    scan(dir.path(), dir.path(), &mut found);
    assert_eq!(
        found,
        BTreeMap::from([
            ("calls/live.rs:run:output".into(), 1),
            ("held.rs:run:output".into(), 1),
        ])
    );
}
