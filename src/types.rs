//! Lightweight type inference: enough to know which class an expression
//! (`$bot`, `$bot->message()`, `Telegram::onCommand(...)`) evaluates to.

use mago_span::HasSpan;
use mago_syntax::cst::*;
use mago_syntax::walker::Walker;

use crate::index::{doc_tag_type, Workspace};
use crate::nutgram;
use crate::php::{self, bytes, Parsed};

#[derive(Debug, Clone, PartialEq)]
pub enum Base {
    Var(String),
    This,
    /// Class name used in a static call (`Foo::bar()`), may be self/static/parent.
    /// Names already resolved by the parser start with `\`.
    Class(String),
    New(String),
    Func(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SegKind {
    Method,
    Prop,
    StaticMethod,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Seg {
    pub name: String,
    pub kind: SegKind,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Chain {
    pub base: Base,
    pub segs: Vec<Seg>,
}

const MAX_DEPTH: usize = 12;

pub struct Resolver<'p, 'a> {
    pub ws: &'p Workspace,
    pub p: &'p Parsed<'a>,
    /// Whether the Laravel facade must be understood.
    pub laravel: bool,
    /// Whether Laravel mixins are enabled (macros of the package).
    pub laravel_mixins: bool,
}

/// A function-like scope.
#[derive(Clone, Copy)]
enum Scope<'b, 'a> {
    Method(&'b Method<'a>),
    Function(&'b Function<'a>),
    Closure(&'b Closure<'a>),
    Arrow(&'b ArrowFunction<'a>),
}

impl<'b, 'a> Scope<'b, 'a> {
    fn params(&self) -> &'b FunctionLikeParameterList<'a> {
        match self {
            Scope::Method(m) => &m.parameter_list,
            Scope::Function(f) => &f.parameter_list,
            Scope::Closure(c) => &c.parameter_list,
            Scope::Arrow(a) => &a.parameter_list,
        }
    }

    fn start(&self) -> usize {
        match self {
            Scope::Method(m) => php::start(*m),
            Scope::Function(f) => php::start(*f),
            Scope::Closure(c) => php::start(*c),
            Scope::Arrow(a) => php::start(*a),
        }
    }

    fn end(&self) -> usize {
        match self {
            Scope::Method(m) => php::end(*m),
            Scope::Function(f) => php::end(*f),
            Scope::Closure(c) => php::end(*c),
            Scope::Arrow(a) => php::end(*a),
        }
    }
}

/// Collects the function-like scopes containing an offset (outermost first)
/// and the class declaring it.
struct ScopeFinder;

struct ScopeCtx<'b, 'a> {
    offset: usize,
    scopes: Vec<Scope<'b, 'a>>,
    class: Option<(usize, &'b LocalIdentifier<'a>)>,
}

fn contains(node: &impl HasSpan, offset: usize) -> bool {
    php::start(node) <= offset && offset <= php::end(node)
}

impl<'b, 'a> Walker<'b, 'a, ScopeCtx<'b, 'a>> for ScopeFinder {
    fn walk_in_method(&self, m: &'b Method<'a>, ctx: &mut ScopeCtx<'b, 'a>) {
        if contains(m, ctx.offset) {
            ctx.scopes.push(Scope::Method(m));
        }
    }
    fn walk_in_function(&self, f: &'b Function<'a>, ctx: &mut ScopeCtx<'b, 'a>) {
        if contains(f, ctx.offset) {
            ctx.scopes.push(Scope::Function(f));
        }
    }
    fn walk_in_closure(&self, c: &'b Closure<'a>, ctx: &mut ScopeCtx<'b, 'a>) {
        if contains(c, ctx.offset) {
            ctx.scopes.push(Scope::Closure(c));
        }
    }
    fn walk_in_arrow_function(&self, f: &'b ArrowFunction<'a>, ctx: &mut ScopeCtx<'b, 'a>) {
        if contains(f, ctx.offset) {
            ctx.scopes.push(Scope::Arrow(f));
        }
    }
    fn walk_in_class(&self, c: &'b Class<'a>, ctx: &mut ScopeCtx<'b, 'a>) {
        if contains(c, ctx.offset) {
            ctx.class = Some((php::start(c), &c.name));
        }
    }
    fn walk_in_trait(&self, c: &'b Trait<'a>, ctx: &mut ScopeCtx<'b, 'a>) {
        if contains(c, ctx.offset) {
            ctx.class = Some((php::start(c), &c.name));
        }
    }
    fn walk_in_enum(&self, c: &'b Enum<'a>, ctx: &mut ScopeCtx<'b, 'a>) {
        if contains(c, ctx.offset) {
            ctx.class = Some((php::start(c), &c.name));
        }
    }
    fn walk_in_interface(&self, c: &'b Interface<'a>, ctx: &mut ScopeCtx<'b, 'a>) {
        if contains(c, ctx.offset) {
            ctx.class = Some((php::start(c), &c.name));
        }
    }
}

/// Collects assignments to a variable inside a scope (nested functions excluded).
struct AssignFinder;

struct AssignCtx<'b, 'a> {
    name: String,
    offset: usize,
    nested: usize,
    /// (position, rhs)
    found: Vec<(usize, &'b Expression<'a>)>,
}

impl<'b, 'a> Walker<'b, 'a, AssignCtx<'b, 'a>> for AssignFinder {
    fn walk_in_closure(&self, _: &'b Closure<'a>, ctx: &mut AssignCtx<'b, 'a>) {
        ctx.nested += 1;
    }
    fn walk_out_closure(&self, _: &'b Closure<'a>, ctx: &mut AssignCtx<'b, 'a>) {
        ctx.nested -= 1;
    }
    fn walk_in_arrow_function(&self, _: &'b ArrowFunction<'a>, ctx: &mut AssignCtx<'b, 'a>) {
        ctx.nested += 1;
    }
    fn walk_out_arrow_function(&self, _: &'b ArrowFunction<'a>, ctx: &mut AssignCtx<'b, 'a>) {
        ctx.nested -= 1;
    }
    fn walk_in_function(&self, _: &'b Function<'a>, ctx: &mut AssignCtx<'b, 'a>) {
        ctx.nested += 1;
    }
    fn walk_out_function(&self, _: &'b Function<'a>, ctx: &mut AssignCtx<'b, 'a>) {
        ctx.nested -= 1;
    }
    fn walk_in_method(&self, _: &'b Method<'a>, ctx: &mut AssignCtx<'b, 'a>) {
        ctx.nested += 1;
    }
    fn walk_out_method(&self, _: &'b Method<'a>, ctx: &mut AssignCtx<'b, 'a>) {
        ctx.nested -= 1;
    }
    fn walk_in_assignment(&self, a: &'b Assignment<'a>, ctx: &mut AssignCtx<'b, 'a>) {
        if ctx.nested > 0 || php::end(a) > ctx.offset {
            return;
        }
        if !matches!(a.operator, AssignmentOperator::Assign(_)) {
            return;
        }
        if let Expression::Variable(Variable::Direct(v)) = a.lhs {
            if bytes(v.name).trim_start_matches('$') == ctx.name {
                ctx.found.push((php::start(a), a.rhs));
            }
        }
    }
}

impl<'p, 'a> Resolver<'p, 'a> {
    fn scopes_at(&self, offset: usize) -> ScopeCtx<'p, 'a> {
        let mut ctx = ScopeCtx { offset, scopes: Vec::new(), class: None };
        ScopeFinder.walk_program(self.p.program, &mut ctx);
        ctx
    }

    /// Fully qualified name of the class (or trait) declaring `offset`.
    pub fn current_class(&self, offset: usize) -> Option<String> {
        let (start, name) = self.scopes_at(offset).class?;
        if let Some(n) = self.p.names.resolve(name) {
            return Some(bytes(n).trim_start_matches('\\').to_string());
        }
        let ns = self.p.name_ctx_at(start).namespace;
        let short = bytes(name.value);
        Some(if ns.is_empty() { short.to_string() } else { format!("{}\\{}", ns, short) })
    }

    /// Resolves a class reference, handling self/static/parent.
    pub fn class_name(&self, raw: &str, offset: usize) -> Option<String> {
        match raw.to_ascii_lowercase().as_str() {
            "self" | "static" => self.current_class(offset),
            "parent" => {
                let cur = self.current_class(offset)?;
                self.ws.class(&cur).and_then(|c| c.parent.clone())
            }
            _ => Some(self.p.name_ctx_at(offset).resolve_class(raw)),
        }
    }

    pub fn is_facade(&self, fqcn: &str) -> bool {
        self.laravel && nutgram::is_facade(fqcn)
    }

    pub fn resolve_chain(&self, chain: &Chain, offset: usize) -> Option<String> {
        self.resolve_chain_d(chain, offset, 0)
    }

    fn resolve_chain_d(&self, chain: &Chain, offset: usize, depth: usize) -> Option<String> {
        if depth > MAX_DEPTH {
            return None;
        }
        let mut segs = chain.segs.iter();
        let mut cur = match &chain.base {
            Base::This => self.current_class(offset),
            Base::Var(name) => self.var_type_d(name, offset, depth + 1),
            Base::New(raw) => self.class_name(raw, offset),
            Base::Func(name) => match name.trim_start_matches('\\') {
                "bot" => Some(nutgram::NUTGRAM.to_string()),
                _ => None,
            },
            Base::Class(raw) => {
                let class = self.class_name(raw, offset)?;
                match segs.next() {
                    Some(seg) if seg.kind == SegKind::StaticMethod => {
                        let target = if self.is_facade(&class) { nutgram::NUTGRAM.to_string() } else { class };
                        self.method_type(&target, &seg.name)
                    }
                    _ => return None,
                }
            }
        };
        for seg in segs {
            let c = cur?;
            cur = match seg.kind {
                SegKind::Method | SegKind::StaticMethod => self.method_type(&c, &seg.name),
                SegKind::Prop => self.ws.find_property(&c, &seg.name).and_then(|p| p.class),
            };
        }
        cur
    }

    fn method_type(&self, class: &str, method: &str) -> Option<String> {
        let ret = match self.ws.find_method(class, method) {
            Some((_, m)) => m.return_class,
            None => self
                .ws
                .macros_for(class, self.laravel_mixins)
                .into_iter()
                .find(|m| m.name.eq_ignore_ascii_case(method))
                .and_then(|m| m.return_class),
        }?;
        if ret == "static" {
            Some(class.to_string())
        } else {
            Some(ret)
        }
    }

    /// Type of a variable as seen at `offset`.
    #[cfg(test)]
    pub fn var_type(&self, name: &str, offset: usize) -> Option<String> {
        self.var_type_d(name, offset, 0)
    }

    fn var_type_d(&self, name: &str, offset: usize, depth: usize) -> Option<String> {
        if depth > MAX_DEPTH {
            return None;
        }
        if name == "this" {
            return self.current_class(offset);
        }
        let scopes = self.scopes_at(offset).scopes;
        let scope = scopes.last().copied();
        let (scope_start, scope_end) = match scope {
            Some(s) => (s.start(), s.end()),
            None => (0, self.p.src.len()),
        };

        // Assignments before the cursor.
        let mut actx = AssignCtx { name: name.to_string(), offset, nested: 0, found: Vec::new() };
        match scope {
            Some(Scope::Method(m)) => {
                if let MethodBody::Concrete(b) = &m.body {
                    AssignFinder.walk_block(b, &mut actx);
                }
            }
            Some(Scope::Function(f)) => AssignFinder.walk_block(&f.body, &mut actx),
            Some(Scope::Closure(c)) => AssignFinder.walk_block(&c.body, &mut actx),
            Some(Scope::Arrow(a)) => AssignFinder.walk_expression(a.expression, &mut actx),
            None => AssignFinder.walk_program(self.p.program, &mut actx),
        }
        let assignment = actx.found.into_iter().max_by_key(|(pos, _)| *pos);

        // `/** @var Type $name */` annotations before the cursor.
        let annotation = self
            .p
            .program
            .trivia
            .iter()
            .filter(|t| {
                matches!(t.kind, mago_syntax::cst::TriviaKind::DocBlockComment)
                    && (t.span.start.offset as usize) >= scope_start
                    && (t.span.end.offset as usize) <= offset.min(scope_end)
            })
            .filter_map(|t| {
                let doc = bytes(t.value);
                let ty = doc_tag_type(doc, "@var")?;
                // A docblock right before `$name = ...` annotates that assignment.
                let attached = assignment.as_ref().and_then(|next| {
                    let between = self.p.src.get(t.span.end.offset as usize..next.0)?;
                    between.trim().is_empty().then_some(next.0)
                });
                match (doc_var_name(doc), attached) {
                    (Some(v), Some(pos)) if v == name => Some((pos, ty)),
                    (Some(v), None) if v == name => Some((t.span.end.offset as usize, ty)),
                    (None, Some(pos)) => Some((pos, ty)),
                    _ => None,
                }
            })
            .max_by_key(|(pos, _)| *pos);

        let annotation_wins = match (&annotation, &assignment) {
            (Some((a, _)), Some((b, _))) => a >= b,
            (Some(_), None) => true,
            _ => false,
        };
        if annotation_wins {
            let (pos, ty) = annotation.unwrap();
            if let Some(c) = self.p.name_ctx_at(pos).resolve_type(&ty) {
                return if c == "static" { self.current_class(pos) } else { Some(c) };
            }
        } else if let Some((_, rhs)) = assignment {
            if let Some(t) = self.expr_type_d(rhs, depth + 1) {
                return Some(t);
            }
            if let Some((pos, ty)) = &annotation {
                if let Some(c) = self.p.name_ctx_at(*pos).resolve_type(ty) {
                    return if c == "static" { self.current_class(*pos) } else { Some(c) };
                }
            }
        }

        if let Some(s) = scope {
            // Parameters.
            for param in s.params().parameters.iter() {
                if bytes(param.variable.name).trim_start_matches('$') != name {
                    continue;
                }
                if let Some(h) = &param.hint {
                    if let Some(c) = self.p.hint_class(h) {
                        return match c.as_str() {
                            "static" => self.current_class(php::start(param)),
                            "parent" => self.class_name("parent", php::start(param)),
                            _ => Some(c),
                        };
                    }
                }
                let doc = match s {
                    Scope::Method(m) => self.p.docblock(m),
                    Scope::Function(f) => self.p.docblock(f),
                    _ => None,
                };
                if let Some(t) = doc.and_then(|d| doc_param_type(&d, name)) {
                    return self.p.name_ctx_at(s.start()).resolve_type(&t);
                }
                return fallback_var(name);
            }
            // Variables inherited from the parent scope.
            let inherits = match s {
                Scope::Arrow(_) => true,
                Scope::Closure(c) => c.use_clause.as_ref().is_some_and(|u| {
                    u.variables
                        .iter()
                        .any(|v| bytes(v.variable.name).trim_start_matches('$') == name)
                }),
                _ => false,
            };
            if inherits && s.start() > 0 {
                if let Some(t) = self.var_type_d(name, s.start() - 1, depth + 1) {
                    return Some(t);
                }
            }
        }
        fallback_var(name)
    }

    fn expr_type_d(&self, expr: &Expression<'a>, depth: usize) -> Option<String> {
        if depth > MAX_DEPTH {
            return None;
        }
        match expr {
            Expression::Parenthesized(p) => self.expr_type_d(p.expression, depth + 1),
            Expression::Clone(c) => self.expr_type_d(c.object, depth + 1),
            Expression::Binary(b) if matches!(b.operator, BinaryOperator::NullCoalesce(_)) => {
                self.expr_type_d(b.lhs, depth + 1)
            }
            _ => {
                let chain = chain_from_expr(self.p, expr)?;
                self.resolve_chain_d(&chain, php::start(expr), depth + 1)
            }
        }
    }

    /// Returns true if the expression evaluates to a Nutgram instance
    /// (or is the Laravel facade).
    pub fn is_bot_chain(&self, chain: &Chain, offset: usize) -> bool {
        if chain.segs.is_empty() {
            if let Base::Class(raw) = &chain.base {
                return self.class_name(raw, offset).map(|c| self.is_facade(&c)).unwrap_or(false);
            }
        }
        match self.resolve_chain(chain, offset) {
            Some(c) => nutgram::is_nutgram_class(&c) || self.ws.is_subclass_of(&c, nutgram::NUTGRAM),
            None => false,
        }
    }
}

fn fallback_var(name: &str) -> Option<String> {
    if name == "bot" {
        Some(nutgram::NUTGRAM.to_string())
    } else {
        None
    }
}

/// `@var Type $name` -> `name`
fn doc_var_name(doc: &str) -> Option<String> {
    for line in doc.lines() {
        let line = line.trim().trim_start_matches("/**").trim_start_matches('*').trim();
        if let Some(rest) = line.strip_prefix("@var") {
            let mut parts = rest.split_whitespace();
            parts.next()?;
            return parts
                .next()
                .and_then(|v| v.strip_prefix('$'))
                .map(|v| v.trim_end_matches("*/").to_string());
        }
    }
    None
}

/// `@param Type $name` -> `Type`
fn doc_param_type(doc: &str, name: &str) -> Option<String> {
    for line in doc.lines() {
        let line = line.trim().trim_start_matches('*').trim();
        if let Some(rest) = line.strip_prefix("@param") {
            let mut parts = rest.split_whitespace();
            let ty = parts.next()?;
            if parts.next().map(|v| v.trim_start_matches("...").to_string()) == Some(format!("${}", name)) {
                return Some(ty.to_string());
            }
        }
    }
    None
}

/// Builds a chain from an expression.
pub fn chain_from_expr(p: &Parsed, expr: &Expression) -> Option<Chain> {
    let push = |object: &Expression, name: Option<&str>, kind: SegKind| -> Option<Chain> {
        let mut chain = chain_from_expr(p, object)?;
        chain.segs.push(Seg { name: name?.to_string(), kind });
        Some(chain)
    };
    match expr {
        Expression::Call(Call::Method(c)) => push(c.object, php::selector_name(&c.method), SegKind::Method),
        Expression::Call(Call::NullSafeMethod(c)) => push(c.object, php::selector_name(&c.method), SegKind::Method),
        Expression::Access(Access::Property(a)) => push(a.object, php::selector_name(&a.property), SegKind::Prop),
        Expression::Access(Access::NullSafeProperty(a)) => {
            push(a.object, php::selector_name(&a.property), SegKind::Prop)
        }
        Expression::Call(Call::StaticMethod(c)) => {
            let base = match c.class {
                Expression::Identifier(id) => Base::Class(format!("\\{}", p.resolve_ident(id))),
                Expression::Self_(_) => Base::Class("self".to_string()),
                Expression::Static(_) => Base::Class("static".to_string()),
                Expression::Parent(_) => Base::Class("parent".to_string()),
                _ => return None,
            };
            Some(Chain {
                base,
                segs: vec![Seg { name: php::selector_name(&c.method)?.to_string(), kind: SegKind::StaticMethod }],
            })
        }
        Expression::Variable(Variable::Direct(v)) => {
            let name = bytes(v.name).trim_start_matches('$');
            Some(Chain {
                base: if name == "this" { Base::This } else { Base::Var(name.to_string()) },
                segs: vec![],
            })
        }
        Expression::Instantiation(i) => match i.class {
            Expression::Identifier(id) => Some(Chain { base: Base::New(format!("\\{}", p.resolve_ident(id))), segs: vec![] }),
            Expression::Self_(_) | Expression::Static(_) => Some(Chain { base: Base::New("static".to_string()), segs: vec![] }),
            _ => None,
        },
        Expression::Parenthesized(inner) => chain_from_expr(p, inner.expression),
        Expression::Call(Call::Function(f)) => match f.function {
            Expression::Identifier(id) => Some(Chain { base: Base::Func(bytes(id.value()).to_string()), segs: vec![] }),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{index_file, Origin};
    use mago_allocator::LocalArena;
    use tower_lsp_server::ls_types::Uri;

    fn ws_with(files: &[(&str, &str)]) -> Workspace {
        let mut ws = Workspace::default();
        for (name, src) in files {
            let uri: Uri = format!("file:///{}", name).parse().unwrap();
            ws.update(index_file(&uri, src, Origin::Project));
        }
        ws
    }

    #[test]
    fn resolves_variables_and_chains() {
        let vendor = r#"<?php
namespace SergiX44\Nutgram;
use SergiX44\Nutgram\Telegram\Types\Message\Message;
use SergiX44\Nutgram\Handlers\Type\InternalCommand;
class Nutgram {
    public function message(): ?Message {}
    public function onCommand($c, $cb): InternalCommand {}
}
"#;
        let src = r#"<?php
use SergiX44\Nutgram\Nutgram;
$b = new Nutgram('x');
$m = $b->message();
$f = function (Nutgram $bot) use ($m) {
    $x = $bot->onCommand('a', fn() => 1);
    $x;
    $m;
};
"#;
        let ws = ws_with(&[("vendor.php", vendor)]);
        let arena = LocalArena::new();
        let p = php::parse(&arena, src);
        let r = Resolver { ws: &ws, p: &p, laravel: false, laravel_mixins: false };
        let at = src.find("$x;").unwrap() + 1;
        assert_eq!(r.var_type("x", at).as_deref(), Some("SergiX44\\Nutgram\\Handlers\\Type\\InternalCommand"));
        assert_eq!(r.var_type("bot", at).as_deref(), Some("SergiX44\\Nutgram\\Nutgram"));
        let at = src.find("$m;").unwrap() + 1;
        assert_eq!(r.var_type("m", at).as_deref(), Some("SergiX44\\Nutgram\\Telegram\\Types\\Message\\Message"));
    }
}
