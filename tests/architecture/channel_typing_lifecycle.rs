//! Detect direct recurring timers in production Channel typing/progress hooks.
//! The turn lifecycle owns refresh scheduling, not transport adapters. This
//! deliberately checks direct loop/while-true timers (including the project's
//! spawn macro) with recognized time::sleep/time::interval and .tick() forms.
//! It does not inspect helper call graphs, arbitrary macros or bounded for-loops.

use std::{fs, path::Path};
use syn::spanned::Spanned;
use syn::visit::{self, Visit};

#[test]
fn channel_typing_hooks_do_not_own_refresh_timers() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut violations = Vec::new();
    scan(&root.join("src"), root, &mut violations);
    for entry in fs::read_dir(root.join("crates")).unwrap() {
        let src = entry.unwrap().path().join("src");
        if src.is_dir() {
            scan(&src, root, &mut violations);
        }
    }
    assert!(
        violations.is_empty(),
        "Channel typing/progress hooks must not schedule recurring refreshes; \
         use the shared reply lifecycle.\n{}",
        violations.join("\n")
    );
}

fn scan(dir: &Path, root: &Path, violations: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            scan(&path, root, violations);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            let source = fs::read_to_string(&path).unwrap();
            if !HOOKS.iter().any(|hook| source.contains(hook)) {
                continue;
            }
            let file = syn::parse_file(&source)
                .unwrap_or_else(|error| panic!("could not parse {}: {error}", path.display()));
            let mut finder = TypingHooks::default();
            finder.visit_file(&file);
            violations.extend(finder.0.into_iter().map(|(hook, line)| {
                format!(
                    "{}:{line}: {hook}",
                    path.strip_prefix(root).unwrap().display()
                )
            }));
        }
    }
}

const HOOKS: &[&str] = &["start_typing", "stop_typing", "update_draft_progress"];

fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr
                .parse_args::<syn::Path>()
                .is_ok_and(|path| path.is_ident("test"))
    })
}

#[derive(Default)]
struct TypingHooks(Vec<(String, usize)>);

impl<'ast> Visit<'ast> for TypingHooks {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if !test_only(&item.attrs) {
            visit::visit_item_mod(self, item);
        }
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        if test_only(&item.attrs)
            || !item.trait_.as_ref().is_some_and(|(_, path, _)| {
                path.segments
                    .last()
                    .is_some_and(|segment| segment.ident == "Channel")
            })
        {
            return;
        }
        for method in &item.items {
            let syn::ImplItem::Fn(method) = method else {
                continue;
            };
            let name = method.sig.ident.to_string();
            if !HOOKS.contains(&name.as_str()) || test_only(&method.attrs) {
                continue;
            }
            let mut finder = RecurringTimers::default();
            finder.visit_block(&method.block);
            self.0
                .extend(finder.0.into_iter().map(|line| (name.clone(), line)));
        }
    }
}

#[derive(Default)]
struct RecurringTimers(Vec<usize>);

impl<'ast> Visit<'ast> for RecurringTimers {
    fn visit_expr_loop(&mut self, expr: &'ast syn::ExprLoop) {
        self.check_loop(&expr.body, expr.span());
    }

    fn visit_expr_while(&mut self, expr: &'ast syn::ExprWhile) {
        if matches!(expr.cond.as_ref(), syn::Expr::Lit(lit)
            if matches!(&lit.lit, syn::Lit::Bool(value) if value.value))
        {
            self.check_loop(&expr.body, expr.span());
        } else {
            visit::visit_expr_while(self, expr);
        }
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if mac.path.segments.last().is_some_and(|s| s.ident == "spawn")
            && let Ok(expr) = syn::parse2::<syn::Expr>(mac.tokens.clone())
        {
            self.visit_expr(&expr);
        }
    }
}

impl RecurringTimers {
    fn check_loop(&mut self, body: &syn::Block, span: proc_macro2::Span) {
        let mut timer = TimerCall::default();
        timer.visit_block(body);
        if timer.0 {
            self.0.push(span.start().line);
        } else {
            self.visit_block(body);
        }
    }
}

#[derive(Default)]
struct TimerCall(bool);

impl<'ast> Visit<'ast> for TimerCall {
    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let syn::Expr::Path(path) = call.func.as_ref() {
            self.0 |= path.path.segments.last().is_some_and(|s| {
                (s.ident == "sleep" || s.ident == "interval")
                    && path.path.segments.iter().any(|s| s.ident == "time")
            });
        }
        visit::visit_expr_call(self, call);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        self.0 |= call.method == "tick";
        visit::visit_expr_method_call(self, call);
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        // select! branches are not Rust expressions as a whole.
        if mac
            .path
            .segments
            .last()
            .is_some_and(|s| s.ident == "select")
        {
            let tokens = mac.tokens.to_string().replace(' ', "");
            self.0 |= tokens.contains(".tick(") || tokens.contains("time::sleep(");
        }
    }
}

#[test]
fn detector_flags_direct_refresh_and_spawned_refresh() {
    let source = r#"
        impl Channel for Adapter {
            async fn start_typing(&self) {
                zeroclaw_spawn::spawn!(async move {
                    loop {
                        send().await;
                        tokio::time::sleep(delay).await;
                    }
                });
            }
            async fn stop_typing(&self) {
                while true { tokio::time::sleep(delay).await; }
            }
            async fn update_draft_progress(&self) {
                loop { tokio::select! { _ = interval.tick() => refresh().await, } }
            }
        }
    "#;
    assert_eq!(hits(source).len(), 3);
}

#[test]
fn detector_ignores_bounded_calls_tests_and_lifecycle_workers() {
    let source = r#"
        async fn scoped_typing_worker() {
            loop { tokio::time::sleep(delay).await; }
        }
        impl Channel for Adapter {
            async fn start_typing(&self) {
                send().await;
                for _ in 0..3 { tokio::time::sleep(delay).await; }
            }
            async fn listen(&self) {
                loop { tokio::time::sleep(delay).await; }
            }
            #[cfg(test)]
            async fn stop_typing(&self) {
                loop { tokio::time::sleep(delay).await; }
            }
        }
        #[cfg(test)]
        mod tests {
            impl Channel for Mock {
                async fn start_typing(&self) {
                    loop { tokio::time::sleep(delay).await; }
                }
            }
        }
    "#;
    assert!(hits(source).is_empty());
}

fn hits(source: &str) -> Vec<(String, usize)> {
    let mut finder = TypingHooks::default();
    finder.visit_file(&syn::parse_file(source).unwrap());
    finder.0
}
