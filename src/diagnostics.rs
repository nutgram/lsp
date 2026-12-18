//! Diagnostics: handlers registered after `$bot->run()`.

use std::collections::HashMap;

use mago_span::HasSpan;
use mago_syntax::cst::*;
use mago_syntax::walker::Walker;
use tower_lsp_server::ls_types::{Diagnostic, DiagnosticSeverity, NumberOrString};

use crate::features::Analysis;
use crate::laravel;
use crate::nutgram;
use crate::php;
use crate::types::chain_from_expr;

pub const SOURCE: &str = "nutgram";

struct Call {
    scope: usize,
    pos: usize,
    receiver: String,
    method: String,
    /// Byte range of the method name.
    name: (usize, usize),
    is_bot: bool,
}

struct CallCollector;

struct Ctx<'x, 'p, 'a> {
    a: &'x Analysis<'p, 'a>,
    scopes: Vec<usize>,
    next_scope: usize,
    calls: Vec<Call>,
    cache: HashMap<String, bool>,
}

impl Ctx<'_, '_, '_> {
    fn enter(&mut self) {
        self.next_scope += 1;
        self.scopes.push(self.next_scope);
    }

    fn leave(&mut self) {
        self.scopes.pop();
    }

    fn scope(&self) -> usize {
        self.scopes.last().copied().unwrap_or(0)
    }
}

impl<'b, 'a, 'x, 'p> Walker<'b, 'a, Ctx<'x, 'p, 'a>> for CallCollector {
    fn walk_in_method(&self, _: &'b Method<'a>, ctx: &mut Ctx<'x, 'p, 'a>) {
        ctx.enter();
    }
    fn walk_out_method(&self, _: &'b Method<'a>, ctx: &mut Ctx<'x, 'p, 'a>) {
        ctx.leave();
    }
    fn walk_in_function(&self, _: &'b Function<'a>, ctx: &mut Ctx<'x, 'p, 'a>) {
        ctx.enter();
    }
    fn walk_out_function(&self, _: &'b Function<'a>, ctx: &mut Ctx<'x, 'p, 'a>) {
        ctx.leave();
    }
    fn walk_in_closure(&self, _: &'b Closure<'a>, ctx: &mut Ctx<'x, 'p, 'a>) {
        ctx.enter();
    }
    fn walk_out_closure(&self, _: &'b Closure<'a>, ctx: &mut Ctx<'x, 'p, 'a>) {
        ctx.leave();
    }
    fn walk_in_arrow_function(&self, _: &'b ArrowFunction<'a>, ctx: &mut Ctx<'x, 'p, 'a>) {
        ctx.enter();
    }
    fn walk_out_arrow_function(&self, _: &'b ArrowFunction<'a>, ctx: &mut Ctx<'x, 'p, 'a>) {
        ctx.leave();
    }

    fn walk_in_method_call(&self, call: &'b MethodCall<'a>, ctx: &mut Ctx<'x, 'p, 'a>) {
        member_call(ctx, call, call.object, &call.method);
    }
    fn walk_in_null_safe_method_call(&self, call: &'b NullSafeMethodCall<'a>, ctx: &mut Ctx<'x, 'p, 'a>) {
        member_call(ctx, call, call.object, &call.method);
    }

    fn walk_in_static_method_call(&self, call: &'b StaticMethodCall<'a>, ctx: &mut Ctx<'x, 'p, 'a>) {
        let ClassLikeMemberSelector::Identifier(name) = &call.method else { return };
        let Expression::Identifier(id) = call.class else { return };
        let class = ctx.a.parsed.resolve_ident(id);
        let is_bot = ctx.a.laravel.installed && nutgram::is_facade(&class);
        ctx.calls.push(Call {
            scope: ctx.scope(),
            pos: php::start(call),
            receiver: format!("{}::", class),
            method: php::bytes(name.value).to_string(),
            name: (php::start(name), php::end(name)),
            is_bot,
        });
    }
}

fn member_call(ctx: &mut Ctx, call: &impl HasSpan, object: &Expression, sel: &ClassLikeMemberSelector) {
    let ClassLikeMemberSelector::Identifier(name) = sel else { return };
    let receiver: String = ctx.a.parsed.text(object.span()).split_whitespace().collect();
    let is_bot = match ctx.cache.get(&receiver) {
        Some(b) => *b,
        None => {
            let b = chain_from_expr(ctx.a.parsed, object)
                .map(|c| ctx.a.resolver().is_bot_chain(&c, php::start(object)))
                .unwrap_or(false);
            ctx.cache.insert(receiver.clone(), b);
            b
        }
    };
    ctx.calls.push(Call {
        scope: ctx.scope(),
        pos: php::start(call),
        receiver,
        method: php::bytes(name.value).to_string(),
        name: (php::start(name), php::end(name)),
        is_bot,
    });
}

pub fn diagnostics(a: &Analysis) -> Vec<Diagnostic> {
    let mut ctx = Ctx { a, scopes: Vec::new(), next_scope: 0, calls: Vec::new(), cache: HashMap::new() };
    CallCollector.walk_program(a.parsed.program, &mut ctx);
    let calls = ctx.calls;

    // First run() per (scope, receiver).
    let mut runs: HashMap<(usize, &str), &Call> = HashMap::new();
    for c in &calls {
        if c.is_bot && c.method == "run" {
            let e = runs.entry((c.scope, c.receiver.as_str())).or_insert(c);
            if c.pos < e.pos {
                *e = c;
            }
        }
    }
    let mut out = Vec::new();
    outside_routes_file(a, &calls, &mut out);
    for c in &calls {
        if !c.is_bot || !nutgram::is_handler_registration(&c.method) {
            continue;
        }
        let Some(run) = runs.get(&(c.scope, c.receiver.as_str())) else { continue };
        if c.pos <= run.pos {
            continue;
        }
        let range = a.line_index.range(a.text, c.name.0, c.name.1);
        let run_line = a.line_index.position(a.text, run.name.0).line + 1;
        let receiver = if c.receiver.ends_with("::") {
            format!("{}::", php::short_name(c.receiver.trim_end_matches("::")))
        } else {
            format!("{}->", c.receiver)
        };
        out.push(Diagnostic {
            range,
            severity: Some(DiagnosticSeverity::ERROR),
            code: Some(NumberOrString::String("handler-after-run".to_string())),
            source: Some(SOURCE.to_string()),
            message: format!(
                "Handler `{}` is registered after `{}run()` (line {}): it will never be triggered. Declare every handler before calling run().",
                c.method, receiver, run_line
            ),
            ..Default::default()
        });
    }
    out
}

/// With nutgram/laravel and `'routes' => true`, handlers belong in
/// routes/telegram.php. Files outside the project, vendor/ and tests/ are
/// not checked.
fn outside_routes_file(a: &Analysis, calls: &[Call], out: &mut Vec<Diagnostic>) {
    if !a.laravel.routes_active() {
        return;
    }
    let (Some(root), Some(path)) = (a.root, a.path) else { return };
    if laravel::is_routes_file(Some(root), path) {
        return;
    }
    let Ok(rel) = path.strip_prefix(root) else { return };
    if matches!(rel.components().next().and_then(|c| c.as_os_str().to_str()), Some("vendor" | "tests")) {
        return;
    }
    for c in calls {
        if !c.is_bot || !nutgram::is_handler_registration(&c.method) {
            continue;
        }
        out.push(Diagnostic {
            range: a.line_index.range(a.text, c.name.0, c.name.1),
            severity: Some(DiagnosticSeverity::ERROR),
            code: Some(NumberOrString::String("handler-outside-routes".to_string())),
            source: Some(SOURCE.to_string()),
            message: format!(
                "Handler `{}` must be declared in routes/telegram.php: `'routes' => true` in config/nutgram.php loads handlers only from that file.",
                c.method
            ),
            ..Default::default()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Workspace;
    use crate::laravel::LaravelInfo;
    use crate::line_index::LineIndex;
    use mago_allocator::LocalArena;
    use tower_lsp_server::ls_types::Uri;

    fn run(src: &str) -> Vec<Diagnostic> {
        run_at(src, None, false)
    }

    fn run_at(src: &str, rel: Option<&str>, routes: bool) -> Vec<Diagnostic> {
        let root = crate::tests::fixture_root();
        let path = rel.map(|r| crate::tests::fixture_path(&root, r));
        let arena = LocalArena::new();
        let parsed = php::parse(&arena, src);
        let ws = Workspace::default();
        let laravel = LaravelInfo { installed: true, routes, ..Default::default() };
        let uri: Uri = "file:///bot.php".parse().unwrap();
        let li = LineIndex::new(src);
        let a = Analysis {
            ws: &ws,
            laravel: &laravel,
            root: Some(&root),
            path: path.as_deref(),
            uri: &uri,
            text: src,
            parsed: &parsed,
            line_index: &li,
            snippets: false,
        };
        diagnostics(&a)
    }

    #[test]
    fn handler_after_run() {
        let d = run(r#"<?php
use SergiX44\Nutgram\Nutgram;
$bot = new Nutgram('token');
$bot->onCommand('start', fn (Nutgram $bot) => $bot->sendMessage('hi'));
$bot->run();
$bot->onCommand('late', fn (Nutgram $bot) => 1)->description('x');
$other->onCommand('x', fn () => 1);
"#);
        assert_eq!(d.len(), 1);
        assert!(d[0].message.contains("onCommand"));
        assert_eq!(d[0].range.start.line, 5);
    }

    #[test]
    fn facade_after_run() {
        let d = run("<?php\nTelegram::onText('a', fn() => 1);\nTelegram::run();\nTelegram::onText('b', fn() => 1);\n");
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].range.start.line, 3);
        assert!(d[0].message.contains("Telegram::run()"));
    }

    #[test]
    fn no_false_positive() {
        let d = run("<?php\n$bot = new SergiX44\\Nutgram\\Nutgram('x');\n$bot->onText('a', function () use ($bot) { $bot->run(); });\n$bot->onText('b', fn() => 1);\n$bot->run();\n");
        assert!(d.is_empty());
    }

    #[test]
    fn handlers_outside_routes_file() {
        let src = "<?php\n$bot->onCommand('start', fn() => 1);\n$bot->middleware(Auth::class);\n$bot->sendMessage('x');\n";
        let d = run_at(src, Some("app/Providers/BotServiceProvider.php"), true);
        assert_eq!(d.len(), 2);
        assert!(d.iter().all(|d| d.code == Some(NumberOrString::String("handler-outside-routes".into()))));
        assert!(run_at(src, Some("routes/telegram.php"), true).is_empty());
        assert!(run_at(src, Some("tests/Feature/BotTest.php"), true).is_empty());
        assert!(run_at(src, Some("app/Providers/BotServiceProvider.php"), false).is_empty());
    }
}
