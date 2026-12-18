//! Analysis of the code before the cursor, based on tokens.

use crate::lexer::{tokenize, Tok, Token};
use crate::php::NameCtx;
use crate::types::{Base, Chain, Seg, SegKind};

#[derive(Debug, Clone, PartialEq)]
pub enum Callee {
    /// `$recv->name(` - `recv_end` is the index of the last receiver token.
    Method { name: String, recv_end: usize },
    /// `Class::name(`
    Static { class: String, name: String },
    /// `new Class(`
    New { class: String },
    /// `name(`
    Function { name: String },
    /// `function (` / `fn (`
    ClosureParams,
    /// `function name(` (functions and methods)
    FunctionDeclParams { name: String },
    /// `[` or `array(`
    Array,
    /// Grouping parentheses, blocks, subscripts...
    Other,
}

#[derive(Debug, Clone)]
pub struct ClassDecl {
    pub name: String,
    pub extends: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Frame {
    pub open: char,
    pub callee: Callee,
    pub arg_index: usize,
    pub arg_name: Option<String>,
    /// Value of the first argument, when it is a plain string literal.
    pub first_str: Option<String>,
    /// Tokens seen in the current argument / element.
    pub arg_tokens: usize,
    /// Arrays: `=>` seen in the current element.
    pub elem_has_arrow: bool,
    /// Arrays: the key this array is the value of (`'config' => [`).
    pub key: Option<String>,
    pub class_decl: Option<ClassDecl>,
    pub namespace_block: bool,
    /// Index of the opening token.
    pub start_tok: usize,
}

impl Frame {
    fn new(open: char, callee: Callee, start_tok: usize) -> Self {
        Frame {
            open,
            callee,
            arg_index: 0,
            arg_name: None,
            first_str: None,
            arg_tokens: 0,
            elem_has_arrow: false,
            key: None,
            class_decl: None,
            namespace_block: false,
            start_tok,
        }
    }

    pub fn is_call(&self) -> bool {
        self.open == '('
            && matches!(
                self.callee,
                Callee::Method { .. } | Callee::Static { .. } | Callee::New { .. } | Callee::Function { .. }
            )
    }

    /// Argument position check (positional index or named argument).
    pub fn at_arg(&self, index: usize, name: &str) -> bool {
        match &self.arg_name {
            Some(n) => n == name,
            None => self.arg_index == index,
        }
    }

    pub fn method_name(&self) -> Option<&str> {
        match &self.callee {
            Callee::Method { name, .. } | Callee::Static { name, .. } => Some(name.as_str()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct StrCtx {
    /// Content between the opening quote and the cursor.
    pub value: String,
    /// Byte offset of the first character after the opening quote.
    pub content_start: usize,
    #[allow(dead_code)]
    pub quote: char,
}

#[derive(Debug, Clone)]
pub struct Cursor {
    pub offset: usize,
    /// Tokens before the cursor. The string containing the cursor is not
    /// included; a partially typed identifier/variable is.
    pub tokens: Vec<Token>,
    pub frames: Vec<Frame>,
    pub string: Option<StrCtx>,
    pub names: NameCtx,
}

impl Cursor {
    pub fn analyze(src: &str, offset: usize) -> Cursor {
        let offset = offset.min(src.len());
        let mut end = offset;
        while end > 0 && !src.is_char_boundary(end) {
            end -= 1;
        }
        let mut tokens = tokenize(&src[..end]);
        let mut string = None;
        if let Some(last) = tokens.last() {
            if let Tok::Str { value, quote, closed: false } = &last.tok {
                if *quote == '\'' || *quote == '"' {
                    string = Some(StrCtx {
                        value: value.clone(),
                        content_start: last.start + 1,
                        quote: *quote,
                    });
                }
                tokens.pop();
            }
        }
        let (frames, names) = build_frames(&tokens);
        Cursor { offset: end, tokens, frames, string, names }
    }

    pub fn innermost(&self) -> Option<&Frame> {
        self.frames.last()
    }

    /// The token ending exactly at the cursor, if it is an identifier or a
    /// variable being typed.
    pub fn partial(&self) -> Option<&Token> {
        let last = self.tokens.last()?;
        if last.end == self.offset && matches!(last.tok, Tok::Ident(_) | Tok::Var(_)) {
            Some(last)
        } else {
            None
        }
    }

    /// Current class declaration (innermost).
    pub fn class_decl(&self) -> Option<&ClassDecl> {
        self.frames.iter().rev().find_map(|f| f.class_decl.as_ref())
    }

    pub fn class_fqcn(&self) -> Option<String> {
        let c = self.class_decl()?;
        Some(if self.names.namespace.is_empty() {
            c.name.clone()
        } else {
            format!("{}\\{}", self.names.namespace, c.name)
        })
    }

    /// Member access right before the cursor: `expr->` / `expr::`
    /// (optionally followed by a partial name).
    pub fn member_access(&self) -> Option<MemberAccess> {
        let n = self.tokens.len();
        if n == 0 {
            return None;
        }
        let (op_idx, partial) = match self.partial() {
            Some(t) if matches!(t.tok, Tok::Ident(_)) && n >= 2 => (n - 2, t.ident().unwrap_or("").to_string()),
            _ => (n - 1, String::new()),
        };
        let op = &self.tokens[op_idx];
        let is_static = if op.is_arrow() {
            false
        } else if op.is_punct("::") {
            true
        } else {
            return None;
        };
        if op_idx == 0 {
            return None;
        }
        Some(MemberAccess { op_idx, is_static, partial, replace_start: op.end })
    }
}

#[derive(Debug, Clone)]
pub struct MemberAccess {
    /// Index of the `->` / `::` token.
    pub op_idx: usize,
    pub is_static: bool,
    pub partial: String,
    pub replace_start: usize,
}

const NON_CALL_KEYWORDS: &[&str] = &[
    "if", "elseif", "while", "for", "foreach", "switch", "match", "catch", "isset", "empty",
    "list", "return", "echo", "print", "unset", "and", "or", "xor", "declare", "exit", "die",
    "include", "include_once", "require", "require_once", "yield", "throw", "clone", "instanceof",
];

fn build_frames(tokens: &[Token]) -> (Vec<Frame>, NameCtx) {
    let mut frames: Vec<Frame> = Vec::new();
    let mut names = NameCtx::default();
    let mut pending_class: Option<ClassDecl> = None;
    let mut pending_namespace_block = false;
    let mut i = 0usize;
    while i < tokens.len() {
        let t = &tokens[i];
        let prev = if i > 0 { Some(&tokens[i - 1]) } else { None };
        let prev2 = if i > 1 { Some(&tokens[i - 2]) } else { None };

        // Named argument `name:` at the start of an argument.
        if let (Tok::Ident(id), Some(next)) = (&t.tok, tokens.get(i + 1)) {
            if next.is_punct(":") {
                if let Some(f) = frames.last_mut() {
                    if f.open == '(' && f.arg_tokens == 0 {
                        f.arg_name = Some(id.clone());
                        i += 2;
                        continue;
                    }
                }
            }
        }

        let at_top = frames.iter().all(|f| f.namespace_block);

        match &t.tok {
            Tok::Ident(id) => {
                let lower = id.to_ascii_lowercase();
                let after_member = prev.map(|p| p.is_arrow() || p.is_punct("::")).unwrap_or(false);
                if !after_member {
                    match lower.as_str() {
                        "class" | "trait" | "interface" | "enum" => {
                            let anonymous = prev.map(|p| p.is_ident("new")).unwrap_or(false);
                            if !anonymous {
                                if let Some(name) = tokens.get(i + 1).and_then(|n| n.ident()) {
                                    pending_class = Some(ClassDecl { name: name.to_string(), extends: None });
                                }
                            }
                        }
                        "extends" => {
                            if let (Some(pc), Some(name)) =
                                (pending_class.as_mut(), tokens.get(i + 1).and_then(|n| n.ident()))
                            {
                                if pc.extends.is_none() {
                                    pc.extends = Some(name.to_string());
                                }
                            }
                        }
                        "namespace" if at_top => {
                            if let Some(name) = tokens.get(i + 1).and_then(|n| n.ident()) {
                                names.namespace = name.trim_start_matches('\\').to_string();
                                names.uses.clear();
                                if tokens.get(i + 2).map(|n| n.is_punct("{")).unwrap_or(false) {
                                    pending_namespace_block = true;
                                }
                            } else if tokens.get(i + 1).map(|n| n.is_punct("{")).unwrap_or(false) {
                                names.namespace.clear();
                                pending_namespace_block = true;
                            }
                        }
                        "use" if at_top && !tokens.get(i + 1).map(|n| n.is_punct("(")).unwrap_or(false) => {
                            i = parse_use(tokens, i + 1, &mut names);
                            continue;
                        }
                        _ => {}
                    }
                }
                count_token(&mut frames);
            }
            Tok::Str { value, .. } => {
                if let Some(f) = frames.last_mut() {
                    if f.open == '(' && f.arg_index == 0 && f.arg_name.is_none() {
                        if f.arg_tokens == 0 {
                            f.first_str = Some(value.clone());
                        } else {
                            f.first_str = None;
                        }
                    }
                }
                count_token(&mut frames);
            }
            Tok::Punct("(") => {
                count_token(&mut frames);
                let callee = callee_for_paren(tokens, i);
                frames.push(Frame::new('(', callee, i));
            }
            Tok::Punct("[") => {
                let key = array_key_before(tokens, i);
                let is_subscript = prev
                    .map(|p| {
                        matches!(p.tok, Tok::Var(_))
                            || p.is_punct("]")
                            || p.is_punct(")")
                            || p.is_punct("}")
                            || (matches!(p.tok, Tok::Ident(_)) && !p.is_ident("return") && !p.is_ident("yield"))
                    })
                    .unwrap_or(false);
                count_token(&mut frames);
                let mut f = Frame::new('[', if is_subscript { Callee::Other } else { Callee::Array }, i);
                f.key = key;
                frames.push(f);
            }
            Tok::Punct("{") => {
                count_token(&mut frames);
                let mut f = Frame::new('{', Callee::Other, i);
                // `$x->{'a'}` and `"{$x}"` are rare enough to be ignored.
                if let Some(pc) = pending_class.take() {
                    f.class_decl = Some(pc);
                }
                if pending_namespace_block {
                    f.namespace_block = true;
                    pending_namespace_block = false;
                }
                frames.push(f);
            }
            Tok::Punct(p @ (")" | "]" | "}")) => {
                let want = match *p {
                    ")" => '(',
                    "]" => '[',
                    _ => '{',
                };
                // Pop until the matching opener (tolerates broken code).
                if frames.iter().any(|f| f.open == want) {
                    while let Some(f) = frames.pop() {
                        if f.open == want {
                            break;
                        }
                    }
                }
                count_token(&mut frames);
            }
            Tok::Punct(",") => {
                if let Some(f) = frames.last_mut() {
                    f.arg_index += 1;
                    f.arg_name = None;
                    f.arg_tokens = 0;
                    f.elem_has_arrow = false;
                }
            }
            Tok::Punct(";") => {
                if let Some(f) = frames.last_mut() {
                    if f.open == '{' {
                        f.arg_tokens = 0;
                    }
                }
                if pending_class.is_some()
                    && prev.map(|p| !p.is_punct(")")).unwrap_or(true)
                {
                    // `class` used as a constant name, e.g. `Foo::class;`
                    pending_class = None;
                }
            }
            Tok::Punct("=>") => {
                if let Some(f) = frames.last_mut() {
                    f.elem_has_arrow = true;
                }
                count_token(&mut frames);
            }
            _ => count_token(&mut frames),
        }
        let _ = prev2;
        i += 1;
    }
    (frames, names)
}

fn count_token(frames: &mut [Frame]) {
    if let Some(f) = frames.last_mut() {
        f.arg_tokens += 1;
    }
}

/// `'key' => [` -> `key`
fn array_key_before(tokens: &[Token], open: usize) -> Option<String> {
    if open < 2 {
        return None;
    }
    if !tokens[open - 1].is_punct("=>") {
        return None;
    }
    tokens[open - 2].str_value().map(|s| s.to_string())
}

fn callee_for_paren(tokens: &[Token], open: usize) -> Callee {
    if open == 0 {
        return Callee::Other;
    }
    let prev = &tokens[open - 1];
    let Some(id) = prev.ident() else {
        return Callee::Other;
    };
    let lower = id.to_ascii_lowercase();
    let before = if open >= 2 { Some(&tokens[open - 2]) } else { None };
    if lower == "function" || lower == "fn" {
        return Callee::ClosureParams;
    }
    if lower == "array" {
        return Callee::Array;
    }
    if lower == "use" {
        return Callee::Other;
    }
    if let Some(b) = before {
        if b.is_arrow() {
            return Callee::Method { name: id.to_string(), recv_end: open - 3 };
        }
        if b.is_punct("::") {
            let class = if open >= 3 {
                match &tokens[open - 3].tok {
                    Tok::Ident(c) => c.clone(),
                    Tok::Var(v) => format!("${}", v),
                    _ => String::new(),
                }
            } else {
                String::new()
            };
            return Callee::Static { class, name: id.to_string() };
        }
        if b.is_ident("new") {
            return Callee::New { class: id.to_string() };
        }
        if b.is_ident("function") || b.is_ident("fn") {
            return Callee::FunctionDeclParams { name: id.to_string() };
        }
    }
    if NON_CALL_KEYWORDS.contains(&lower.as_str()) {
        return Callee::Other;
    }
    Callee::Function { name: id.to_string() }
}

/// Parses `use A\B as C, D;` starting at `i` (token after `use`).
/// Returns the index after the statement.
fn parse_use(tokens: &[Token], mut i: usize, names: &mut NameCtx) -> usize {
    if tokens
        .get(i)
        .map(|t| t.is_ident("function") || t.is_ident("const"))
        .unwrap_or(false)
    {
        while i < tokens.len() && !tokens[i].is_punct(";") {
            i += 1;
        }
        return i + 1;
    }
    let mut prefix = String::new();
    let mut current: Option<String> = None;
    let mut alias: Option<String> = None;
    let mut expect_alias = false;
    let flush = |current: &mut Option<String>, alias: &mut Option<String>, prefix: &str, names: &mut NameCtx| {
        if let Some(c) = current.take() {
            let full = format!("{}{}", prefix, c.trim_start_matches('\\'));
            let a = alias
                .take()
                .unwrap_or_else(|| full.rsplit('\\').next().unwrap_or(&full).to_string());
            names.uses.insert(a.to_ascii_lowercase(), full);
        }
        *alias = None;
    };
    while i < tokens.len() {
        let t = &tokens[i];
        match &t.tok {
            Tok::Ident(id) if id.eq_ignore_ascii_case("as") => expect_alias = true,
            Tok::Ident(id) => {
                if expect_alias {
                    alias = Some(id.clone());
                    expect_alias = false;
                } else if id.ends_with('\\') && tokens.get(i + 1).map(|n| n.is_punct("{")).unwrap_or(false) {
                    prefix = id.trim_start_matches('\\').to_string();
                } else {
                    current = Some(id.clone());
                }
            }
            Tok::Punct(",") => flush(&mut current, &mut alias, &prefix, names),
            Tok::Punct("}") => {
                flush(&mut current, &mut alias, &prefix, names);
                prefix.clear();
            }
            Tok::Punct(";") => {
                flush(&mut current, &mut alias, &prefix, names);
                return i + 1;
            }
            Tok::Punct("{") => {}
            _ => {
                flush(&mut current, &mut alias, &prefix, names);
                return i;
            }
        }
        i += 1;
    }
    flush(&mut current, &mut alias, &prefix, names);
    i
}

/// Index of the token opening the group closed at `close`.
pub fn matching_open(tokens: &[Token], close: usize) -> Option<usize> {
    let (open, closep) = match &tokens[close].tok {
        Tok::Punct(")") => ("(", ")"),
        Tok::Punct("]") => ("[", "]"),
        Tok::Punct("}") => ("{", "}"),
        _ => return None,
    };
    let mut depth = 0i32;
    let mut i = close as isize;
    while i >= 0 {
        let t = &tokens[i as usize];
        if t.is_punct(closep) {
            depth += 1;
        } else if t.is_punct(open) {
            depth -= 1;
            if depth == 0 {
                return Some(i as usize);
            }
        }
        i -= 1;
    }
    None
}

/// Builds the expression chain ending at token `end` (inclusive).
pub fn chain_from_tokens(tokens: &[Token], end: usize) -> Option<Chain> {
    let mut segs: Vec<Seg> = Vec::new();
    let mut i = end as isize;
    let base;
    loop {
        if i < 0 {
            return None;
        }
        let t = &tokens[i as usize];
        match &t.tok {
            Tok::Punct(")") => {
                let open = matching_open(tokens, i as usize)?;
                if open == 0 {
                    // `(expr)` at the very beginning.
                    let inner = chain_from_tokens(&tokens[1..i as usize], (i as usize).checked_sub(2)?)?;
                    base = inner.base;
                    let mut inner_segs = inner.segs;
                    segs.reverse();
                    inner_segs.extend(segs);
                    return Some(Chain { base, segs: inner_segs });
                }
                let p = open - 1;
                match &tokens[p].tok {
                    Tok::Ident(name)
                        if !matches!(name.to_ascii_lowercase().as_str(), "fn" | "function" | "array" | "if" | "while" | "foreach" | "for" | "switch" | "match" | "return") =>
                    {
                        if p >= 1 && tokens[p - 1].is_arrow() {
                            segs.push(Seg { name: name.clone(), kind: SegKind::Method });
                            i = p as isize - 2;
                            continue;
                        }
                        if p >= 1 && tokens[p - 1].is_punct("::") {
                            segs.push(Seg { name: name.clone(), kind: SegKind::StaticMethod });
                            if p < 2 {
                                return None;
                            }
                            base = match &tokens[p - 2].tok {
                                Tok::Ident(c) => Base::Class(c.clone()),
                                _ => return None,
                            };
                            break;
                        }
                        if p >= 1 && tokens[p - 1].is_ident("new") {
                            base = Base::New(name.clone());
                            break;
                        }
                        base = Base::Func(name.clone());
                        break;
                    }
                    _ => {
                        // Parenthesized expression: `(new Foo)` / `($a)`.
                        if i as usize - open < 2 {
                            return None;
                        }
                        let inner_tokens = &tokens[open + 1..i as usize];
                        let inner = if inner_tokens.first().map(|t| t.is_ident("new")).unwrap_or(false) {
                            let cls = inner_tokens.get(1)?.ident()?.to_string();
                            Chain { base: Base::New(cls), segs: vec![] }
                        } else {
                            chain_from_tokens(inner_tokens, inner_tokens.len() - 1)?
                        };
                        segs.reverse();
                        let mut all = inner.segs;
                        all.extend(segs);
                        return Some(Chain { base: inner.base, segs: all });
                    }
                }
            }
            Tok::Var(name) => {
                base = if name == "this" { Base::This } else { Base::Var(name.clone()) };
                break;
            }
            Tok::Ident(name) => {
                if i >= 1 && tokens[i as usize - 1].is_arrow() {
                    segs.push(Seg { name: name.clone(), kind: SegKind::Prop });
                    i -= 2;
                    continue;
                }
                if i >= 1 && tokens[i as usize - 1].is_punct("::") {
                    return None;
                }
                base = Base::Class(name.clone());
                break;
            }
            _ => return None,
        }
    }
    segs.reverse();
    Some(Chain { base, segs })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cur(src: &str) -> Cursor {
        let off = src.find('|').unwrap();
        let s = src.replacen('|', "", 1);
        Cursor::analyze(&s, off)
    }

    #[test]
    fn string_in_call() {
        let c = cur("<?php $bot->getTag('ad|')");
        let s = c.string.as_ref().unwrap();
        assert_eq!(s.value, "ad");
        let f = c.innermost().unwrap();
        assert_eq!(f.method_name(), Some("getTag"));
        assert_eq!(f.arg_index, 0);
    }

    #[test]
    fn named_argument_nested() {
        let c = cur("<?php $this->addButtonRow(InlineKeyboardButton::make('A', callback_data: 'x@|'));");
        let f = c.innermost().unwrap();
        assert_eq!(f.arg_name.as_deref(), Some("callback_data"));
        assert!(matches!(&f.callee, Callee::Static { class, name } if class == "InlineKeyboardButton" && name == "make"));
        let outer = &c.frames[c.frames.len() - 2];
        assert_eq!(outer.method_name(), Some("addButtonRow"));
        assert_eq!(c.string.unwrap().value, "x@");
    }

    #[test]
    fn closure_params() {
        let c = cur("<?php $bot->onCommand('start {name}', function (Nutgram $bot, $|) {});");
        let f = c.innermost().unwrap();
        assert_eq!(f.callee, Callee::ClosureParams);
        assert_eq!(f.arg_index, 1);
        let outer = &c.frames[c.frames.len() - 2];
        assert_eq!(outer.first_str.as_deref(), Some("start {name}"));
        assert_eq!(outer.arg_index, 1);
        assert!(c.partial().is_some());
    }

    #[test]
    fn class_and_namespace() {
        let c = cur("<?php\nnamespace App\\Conv;\nuse Foo\\Bar as Baz;\nclass A extends InlineMenu {\n public function x() { $this->next('|'); }\n}");
        assert_eq!(c.class_fqcn().as_deref(), Some("App\\Conv\\A"));
        assert_eq!(c.class_decl().unwrap().extends.as_deref(), Some("InlineMenu"));
        assert_eq!(c.names.resolve_class("Baz"), "Foo\\Bar");
    }

    #[test]
    fn member_chain() {
        let c = cur("<?php $bot->onCommand('a', fn() => 1)->tag('x')->|");
        let m = c.member_access().unwrap();
        assert!(!m.is_static);
        let chain = chain_from_tokens(&c.tokens, m.op_idx - 1).unwrap();
        assert_eq!(chain.base, Base::Var("bot".into()));
        assert_eq!(chain.segs.len(), 2);
        assert_eq!(chain.segs[0].name, "onCommand");

        let c = cur("<?php Telegram::onCommand('a', 'x')->de|");
        let m = c.member_access().unwrap();
        assert_eq!(m.partial, "de");
        let chain = chain_from_tokens(&c.tokens, m.op_idx - 1).unwrap();
        assert_eq!(chain.base, Base::Class("Telegram".into()));
        assert_eq!(chain.segs[0].kind, SegKind::StaticMethod);

        let c = cur("<?php (new Foo())->bar->|");
        let m = c.member_access().unwrap();
        let chain = chain_from_tokens(&c.tokens, m.op_idx - 1).unwrap();
        assert_eq!(chain.base, Base::New("Foo".into()));
        assert_eq!(chain.segs[0].kind, SegKind::Prop);
    }

    #[test]
    fn config_array_keys() {
        let c = cur("<?php return ['config' => ['polling' => ['|']]];");
        let keys: Vec<_> = c.frames.iter().map(|f| f.key.clone()).collect();
        assert_eq!(keys, vec![None, Some("config".into()), Some("polling".into())]);
    }
}
