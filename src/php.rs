//! Helpers around the mago PHP parser and name resolution.

use std::collections::HashMap;

use mago_allocator::LocalArena;
use mago_database::file::FileId;
use mago_names::resolver::NameResolver;
use mago_names::ResolvedNames;
use mago_span::{HasSpan, Span};
use mago_syntax::cst::*;

/// A parsed PHP file: CST, resolved names and source text.
pub struct Parsed<'a> {
    pub program: &'a Program<'a>,
    pub names: ResolvedNames<'a>,
    pub src: &'a str,
}

/// Parses `src` into `arena`.
pub fn parse<'a>(arena: &'a LocalArena, src: &'a str) -> Parsed<'a> {
    let program = mago_syntax::parser::parse_file_content(arena, FileId::new(b"input.php"), src.as_bytes());
    let names = NameResolver::new(arena).resolve(program);
    Parsed { program, names, src }
}

impl<'a> Parsed<'a> {
    pub fn text(&self, span: Span) -> &'a str {
        span_text(self.src, span)
    }

    /// Fully qualified name of a class reference (as resolved by mago).
    pub fn resolve_ident(&self, id: &Identifier<'a>) -> String {
        match self.names.resolve(id) {
            Some(n) => bytes(n).trim_start_matches('\\').to_string(),
            None => bytes(id.value()).trim_start_matches('\\').to_string(),
        }
    }

    /// Resolves a type hint to the first class it mentions. `self`, `static`
    /// are returned as `static`.
    pub fn hint_class(&self, hint: &Hint<'a>) -> Option<String> {
        match hint {
            Hint::Identifier(id) => Some(self.resolve_ident(id)),
            Hint::Parenthesized(p) => self.hint_class(p.hint),
            Hint::Nullable(n) => self.hint_class(n.hint),
            Hint::Union(u) => self.hint_class(u.left).or_else(|| self.hint_class(u.right)),
            Hint::Intersection(i) => self.hint_class(i.left).or_else(|| self.hint_class(i.right)),
            Hint::Static(_) | Hint::Self_(_) => Some("static".to_string()),
            Hint::Parent(_) => Some("parent".to_string()),
            _ => None,
        }
    }

    /// The doc block right before a node.
    pub fn docblock(&self, node: &impl HasSpan) -> Option<String> {
        mago_syntax::comments::docblock::get_docblock_before_position(
            self.program.trivia.as_slice(),
            node.span().start.offset,
        )
        .map(|t| bytes(t.value).to_string())
    }

    /// Namespace and imports visible at `offset` (for docblock types).
    pub fn name_ctx_at(&self, offset: usize) -> NameCtx {
        let mut ctx = NameCtx::default();
        collect_names(self, self.program.statements.as_slice(), offset, &mut ctx);
        ctx
    }
}

pub fn span_text(src: &str, span: Span) -> &str {
    src.get(span.start.offset as usize..span.end.offset as usize)
        .unwrap_or("")
}

pub fn bytes(b: &[u8]) -> &str {
    std::str::from_utf8(b).unwrap_or("")
}

pub fn start(node: &impl HasSpan) -> usize {
    node.span().start.offset as usize
}

pub fn end(node: &impl HasSpan) -> usize {
    node.span().end.offset as usize
}

/// Value of a plain string literal.
pub fn string_value(expr: &Expression) -> Option<String> {
    match expr {
        Expression::Literal(Literal::String(s)) => match s.value {
            Some(v) => Some(bytes(v).to_string()),
            None => {
                let raw = bytes(s.raw);
                if raw.len() >= 2 {
                    Some(raw[1..raw.len() - 1].to_string())
                } else {
                    None
                }
            }
        },
        Expression::Parenthesized(p) => string_value(p.expression),
        _ => None,
    }
}

/// `(name, value)` of every argument of a call.
pub fn call_arguments<'b, 'a>(list: &'b ArgumentList<'a>) -> Vec<(Option<&'a str>, &'b Expression<'a>)> {
    list.arguments
        .iter()
        .map(|arg| match arg {
            Argument::Positional(p) => (None, p.value),
            Argument::Named(n) => (Some(bytes(n.name.value)), n.value),
        })
        .collect()
}

/// Finds an argument by position or by name.
pub fn find_argument<'b, 'a>(
    args: &[(Option<&'a str>, &'b Expression<'a>)],
    index: usize,
    name: &str,
) -> Option<&'b Expression<'a>> {
    if let Some((_, e)) = args.iter().find(|(n, _)| *n == Some(name)) {
        return Some(*e);
    }
    match args.get(index) {
        Some((None, e)) => Some(*e),
        _ => None,
    }
}

/// Elements of an array literal (`[...]` or `array(...)`): `(key, value)`.
pub fn array_elements<'b, 'a>(expr: &'b Expression<'a>) -> Option<Vec<(Option<&'b Expression<'a>>, &'b Expression<'a>)>> {
    let elements = match expr {
        Expression::Array(a) => a.elements.iter().collect::<Vec<_>>(),
        Expression::LegacyArray(a) => a.elements.iter().collect::<Vec<_>>(),
        _ => return None,
    };
    Some(
        elements
            .into_iter()
            .filter_map(|e| match e {
                ArrayElement::KeyValue(kv) => Some((Some(kv.key), kv.value)),
                ArrayElement::Value(v) => Some((None, v.value)),
                _ => None,
            })
            .collect(),
    )
}

/// Name of a member selector (`->name`).
pub fn selector_name<'a>(sel: &ClassLikeMemberSelector<'a>) -> Option<&'a str> {
    match sel {
        ClassLikeMemberSelector::Identifier(id) => Some(bytes(id.value)),
        _ => None,
    }
}

/// `Foo::class` -> the class identifier.
pub fn class_constant_class<'b, 'a>(expr: &'b Expression<'a>) -> Option<&'b Identifier<'a>> {
    if let Expression::Access(Access::ClassConstant(cc)) = expr {
        if let ClassLikeConstantSelector::Identifier(id) = &cc.constant {
            if bytes(id.value).eq_ignore_ascii_case("class") {
                if let Expression::Identifier(cls) = cc.class {
                    return Some(cls);
                }
            }
        }
    }
    None
}

pub fn is_static(modifiers: &Sequence<'_, Modifier<'_>>) -> bool {
    modifiers.iter().any(|m| matches!(m, Modifier::Static(_)))
}

/// Name resolution context built from `namespace` / `use` statements, used
/// for types written in docblocks.
#[derive(Debug, Clone, Default)]
pub struct NameCtx {
    pub namespace: String,
    /// lowercase alias -> fully qualified name
    pub uses: HashMap<String, String>,
}

const PRIMITIVES: &[&str] = &[
    "string", "int", "integer", "float", "double", "bool", "boolean", "array", "mixed", "void",
    "null", "callable", "iterable", "object", "never", "false", "true", "resource", "numeric",
    "scalar", "list", "non-empty-string", "class-string", "positive-int", "array-key",
];

impl NameCtx {
    /// Resolves a class name to its fully qualified form (without leading `\`).
    pub fn resolve_class(&self, name: &str) -> String {
        let name = name.trim();
        if let Some(stripped) = name.strip_prefix('\\') {
            return stripped.to_string();
        }
        if let Some(rest) = name.strip_prefix("namespace\\") {
            return join_ns(&self.namespace, rest);
        }
        let (first, rest) = match name.find('\\') {
            Some(p) => (&name[..p], Some(&name[p + 1..])),
            None => (name, None),
        };
        if let Some(full) = self.uses.get(&first.to_ascii_lowercase()) {
            return match rest {
                Some(r) => format!("{}\\{}", full, r),
                None => full.clone(),
            };
        }
        join_ns(&self.namespace, name)
    }

    /// Resolves a type expression (`?Foo`, `Foo|null`, `\A\B`) to the first
    /// class it mentions. `self`, `static` and `$this` are returned as `static`.
    pub fn resolve_type(&self, ty: &str) -> Option<String> {
        let ty = ty.trim().trim_start_matches('?');
        for part in ty.split(['|', '&']) {
            let part = part.trim().trim_matches(|c| c == '(' || c == ')').trim_start_matches('?');
            if part.is_empty() {
                continue;
            }
            let part = part.split('<').next().unwrap_or(part);
            if part.ends_with("[]") {
                continue;
            }
            let lower = part.to_ascii_lowercase();
            if matches!(lower.as_str(), "self" | "static" | "$this") {
                return Some("static".to_string());
            }
            if PRIMITIVES.contains(&lower.as_str()) {
                continue;
            }
            if !part.chars().all(|c| c == '\\' || c == '_' || c.is_alphanumeric()) {
                continue;
            }
            return Some(self.resolve_class(part));
        }
        None
    }
}

fn join_ns(ns: &str, name: &str) -> String {
    if ns.is_empty() {
        name.to_string()
    } else {
        format!("{}\\{}", ns, name)
    }
}

fn collect_names(p: &Parsed, statements: &[Statement], offset: usize, ctx: &mut NameCtx) {
    for st in statements {
        if start(st) > offset {
            break;
        }
        match st {
            Statement::Namespace(ns) => {
                ctx.namespace = ns
                    .name
                    .as_ref()
                    .map(|n| bytes(n.value()).trim_start_matches('\\').to_string())
                    .unwrap_or_default();
                ctx.uses.clear();
                let body = match &ns.body {
                    NamespaceBody::Implicit(b) => b.statements.as_slice(),
                    NamespaceBody::BraceDelimited(b) => b.statements.as_slice(),
                };
                collect_names(p, body, offset, ctx);
            }
            Statement::Use(u) => add_use(u, ctx),
            _ => {}
        }
    }
}

fn add_use(u: &Use, ctx: &mut NameCtx) {
    let mut add = |prefix: &str, item: &UseItem| {
        let name = bytes(item.name.value()).trim_start_matches('\\');
        let full = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{}\\{}", prefix, name)
        };
        let alias = match &item.alias {
            Some(a) => bytes(a.identifier.value).to_string(),
            None => full.rsplit('\\').next().unwrap_or(&full).to_string(),
        };
        ctx.uses.insert(alias.to_ascii_lowercase(), full);
    };
    match &u.items {
        UseItems::Sequence(s) => {
            for item in s.items.iter() {
                add("", item);
            }
        }
        UseItems::MixedList(l) => {
            let prefix = bytes(l.namespace.value()).trim_start_matches('\\').to_string();
            for item in l.items.iter() {
                if item.r#type.is_none() {
                    add(&prefix, &item.item);
                }
            }
        }
        // `use function` / `use const`
        UseItems::TypedSequence(_) | UseItems::TypedList(_) => {}
    }
}

/// Short class name (`A\B\C` -> `C`).
pub fn short_name(fqcn: &str) -> &str {
    fqcn.rsplit('\\').next().unwrap_or(fqcn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_names() {
        let src = "<?php\nnamespace App;\nuse SergiX44\\Nutgram\\Nutgram;\nuse Foo\\{Bar, Baz as Q};\nuse A\\B as C;\n$x;";
        let arena = LocalArena::new();
        let p = parse(&arena, src);
        let ctx = p.name_ctx_at(src.len());
        assert_eq!(ctx.namespace, "App");
        assert_eq!(ctx.resolve_class("Nutgram"), "SergiX44\\Nutgram\\Nutgram");
        assert_eq!(ctx.resolve_class("Q"), "Foo\\Baz");
        assert_eq!(ctx.resolve_class("Bar"), "Foo\\Bar");
        assert_eq!(ctx.resolve_class("C\\D"), "A\\B\\D");
        assert_eq!(ctx.resolve_class("Other"), "App\\Other");
        assert_eq!(ctx.resolve_class("\\Other"), "Other");
        assert_eq!(ctx.resolve_type("?Nutgram").as_deref(), Some("SergiX44\\Nutgram\\Nutgram"));
        assert_eq!(ctx.resolve_type("string|Nutgram|null").as_deref(), Some("SergiX44\\Nutgram\\Nutgram"));
        assert_eq!(ctx.resolve_type("static").as_deref(), Some("static"));
        assert_eq!(ctx.resolve_type("int"), None);
    }

    #[test]
    fn parses_incomplete_code() {
        let src = "<?php\nfunction x(Nutgram $bot) { $bot->message()->";
        let arena = LocalArena::new();
        let p = parse(&arena, src);
        assert!(!p.program.statements.is_empty());
    }
}
