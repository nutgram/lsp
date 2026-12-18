//! Completion, hover and go-to-definition.

use std::collections::HashSet;
use std::path::Path;

use tower_lsp_server::ls_types::*;

use crate::context::{chain_from_tokens, Callee, Cursor, Frame};
use crate::index::{doc_summary, KeyKind, MacroDef, Origin, ParamInfo, Visibility, Workspace};
use crate::laravel::{self, ConfigKey, LaravelInfo};
use crate::lexer::{tokenize, Tok};
use crate::line_index::LineIndex;
use crate::nutgram;
use crate::php::{short_name, Parsed};
use crate::types::{Base, Resolver};

pub struct Analysis<'p, 'a> {
    pub ws: &'p Workspace,
    pub laravel: &'p LaravelInfo,
    pub root: Option<&'p Path>,
    pub path: Option<&'p Path>,
    pub uri: &'p Uri,
    pub text: &'p str,
    pub parsed: &'p Parsed<'a>,
    pub line_index: &'p LineIndex,
    pub snippets: bool,
}

/// What a string literal at the cursor refers to.
#[derive(Debug, Clone, PartialEq)]
pub enum StrKind {
    Keys(KeyKind),
    /// Conversation step / method name.
    Steps { class: String },
    /// `callback_data: 'data@method'` inside an InlineMenu.
    CallbackData { class: String },
    /// Key of the `config` entry of config/nutgram.php.
    ConfigKey { path: Vec<String> },
    /// Top level key of config/nutgram.php.
    ConfigTop,
}

impl<'p, 'a> Analysis<'p, 'a> {
    pub fn resolver(&self) -> Resolver<'p, 'a> {
        Resolver {
            ws: self.ws,
            p: self.parsed,
            laravel: self.laravel.installed,
            laravel_mixins: self.laravel.mixins_active(),
        }
    }

    fn range(&self, start: usize, end: usize) -> Range {
        self.line_index.range(self.text, start, end)
    }

    fn is_config_file(&self) -> bool {
        self.laravel.installed
            && self
                .path
                .map(|p| laravel::is_config_file(self.root, p))
                .unwrap_or(false)
    }

    // ------------------------------------------------------------------
    // Shared analysis
    // ------------------------------------------------------------------

    /// Is the class a conversation (Conversation / InlineMenu subclass)?
    fn conversation_class(&self, cur: &Cursor) -> Option<String> {
        let fqcn = cur.class_fqcn()?;
        if self.ws.is_subclass_of(&fqcn, nutgram::CONVERSATION) {
            return Some(fqcn);
        }
        let ext = cur.class_decl()?.extends.clone()?;
        let resolved = cur.names.resolve_class(&ext);
        if self.ws.is_subclass_of(&resolved, nutgram::CONVERSATION)
            || matches!(short_name(&ext), "Conversation" | "InlineMenu")
        {
            return Some(fqcn);
        }
        None
    }

    fn is_inline_keyboard_button(&self, cur: &Cursor, raw: &str) -> bool {
        let resolved = cur.names.resolve_class(raw);
        resolved.eq_ignore_ascii_case(nutgram::INLINE_KEYBOARD_BUTTON)
            || short_name(raw) == "InlineKeyboardButton"
    }

    /// Receiver of a method call frame is a Nutgram instance (or the facade).
    fn frame_on_bot(&self, cur: &Cursor, f: &Frame) -> bool {
        match &f.callee {
            Callee::Method { recv_end, .. } => {
                let Some(chain) = chain_from_tokens(&cur.tokens, *recv_end) else { return false };
                self.resolver().is_bot_chain(&chain, cur.offset)
            }
            Callee::Static { class, .. } => {
                self.laravel.installed && nutgram::is_facade(&cur.names.resolve_class(class))
            }
            _ => false,
        }
    }

    /// Receiver is `$this` (possibly chained: `$this->menuText(...)->orNext(`).
    fn frame_on_this(&self, cur: &Cursor, f: &Frame) -> bool {
        match &f.callee {
            Callee::Method { recv_end, .. } => {
                matches!(chain_from_tokens(&cur.tokens, *recv_end), Some(c) if c.base == Base::This)
            }
            _ => false,
        }
    }

    pub fn classify_string(&self, cur: &Cursor) -> Option<StrKind> {
        cur.string.as_ref()?;
        let f = cur.innermost()?;

        // config/nutgram.php
        if self.is_config_file()
            && f.callee == Callee::Array
            && !f.elem_has_arrow
            && f.arg_tokens == 0
            && cur.frames.iter().all(|fr| fr.callee == Callee::Array)
        {
            if cur.frames.len() == 1 {
                return Some(StrKind::ConfigTop);
            }
            let path: Option<Vec<String>> = cur.frames[1..].iter().map(|fr| fr.key.clone()).collect();
            if let Some(path) = path {
                if path.first().map(|p| p == "config").unwrap_or(false) {
                    return Some(StrKind::ConfigKey { path: path[1..].to_vec() });
                }
            }
        }

        if f.is_call() {
            if let Some(name) = f.method_name() {
                match name {
                    "getTag" | "hasTag" | "removeTag" if f.at_arg(0, "key") => {
                        return Some(StrKind::Keys(KeyKind::Tag))
                    }
                    "getGlobalData" | "deleteGlobalData" if f.at_arg(0, "key") => {
                        return Some(StrKind::Keys(KeyKind::GlobalData))
                    }
                    "getUserData" | "deleteUserData" if f.at_arg(0, "key") => {
                        return Some(StrKind::Keys(KeyKind::UserData))
                    }
                    "get" | "delete" if f.at_arg(0, "key") && self.frame_on_bot(cur, f) => {
                        return Some(StrKind::Keys(KeyKind::UpdateData))
                    }
                    "next" if f.at_arg(0, "step") && self.frame_on_this(cur, f) => {
                        if let Some(class) = self.conversation_class(cur) {
                            return Some(StrKind::Steps { class });
                        }
                    }
                    "orNext" if f.at_arg(0, "orNext") && self.frame_on_this(cur, f) => {
                        if let Some(class) = self.conversation_class(cur) {
                            return Some(StrKind::Steps { class });
                        }
                    }
                    _ => {}
                }
            }
            // InlineKeyboardButton::make(..., callback_data: 'x@|') / new InlineKeyboardButton(...)
            let button = match &f.callee {
                Callee::New { class } => self.is_inline_keyboard_button(cur, class),
                Callee::Static { class, name } => {
                    name.eq_ignore_ascii_case("make") && self.is_inline_keyboard_button(cur, class)
                }
                _ => false,
            };
            if button
                && f.at_arg(3, "callback_data")
                && cur.frames.iter().any(|fr| fr.method_name() == Some("addButtonRow"))
            {
                if let Some(class) = self.conversation_class(cur) {
                    return Some(StrKind::CallbackData { class });
                }
            }
        }

        // $this->step = '...'
        let t = &cur.tokens;
        let n = t.len();
        if n >= 4
            && t[n - 1].is_punct("=")
            && t[n - 2].ident() == Some("step")
            && t[n - 3].is_arrow()
            && t[n - 4].var() == Some("this")
        {
            if let Some(class) = self.conversation_class(cur) {
                return Some(StrKind::Steps { class });
            }
        }
        // protected ?string $step = '...';
        if n >= 3
            && t[n - 1].is_punct("=")
            && t[n - 2].var() == Some("step")
            && f.open == '{'
            && f.class_decl.is_some()
            && matches!(t[n - 3].tok, Tok::Ident(_))
        {
            if let Some(class) = self.conversation_class(cur) {
                return Some(StrKind::Steps { class });
            }
        }
        None
    }

    /// Macros available on instances of `class` (Laravel fallbacks included).
    fn macros_for(&self, class: &str) -> Vec<MacroDef> {
        let mixins = self.laravel.mixins_active();
        let mut out = self.ws.macros_for(class, mixins);
        if mixins
            && !self
                .ws
                .files
                .values()
                .any(|f| f.origin == Origin::VendorLaravel && !f.mixins.is_empty())
        {
            for m in builtin_laravel_macros(self.uri) {
                if self.ws.is_subclass_of(class, &m.target)
                    && !out.iter().any(|o| o.name.eq_ignore_ascii_case(&m.name))
                {
                    out.push(m);
                }
            }
        }
        out
    }

    /// Resolves the class targeted by a member access before the cursor.
    /// Returns `(class, is_static, is_facade)`.
    fn member_target(&self, cur: &Cursor) -> Option<(String, bool, bool, usize, String)> {
        let ma = cur.member_access()?;
        let recv_end = ma.op_idx.checked_sub(1)?;
        if ma.is_static {
            let raw = cur.tokens[recv_end].ident()?;
            let class = match raw.to_ascii_lowercase().as_str() {
                "self" | "static" => cur.class_fqcn()?,
                "parent" => self.ws.class(&cur.class_fqcn()?)?.parent.clone()?,
                _ => cur.names.resolve_class(raw),
            };
            let facade = self.laravel.installed && nutgram::is_facade(&class);
            Some((class, true, facade, ma.replace_start, ma.partial))
        } else {
            let chain = chain_from_tokens(&cur.tokens, recv_end)?;
            let class = self.resolver().resolve_chain(&chain, cur.offset)?;
            Some((class, false, false, ma.replace_start, ma.partial))
        }
    }

    // ------------------------------------------------------------------
    // Completion
    // ------------------------------------------------------------------

    pub fn completion(&self, offset: usize) -> Vec<CompletionItem> {
        let cur = Cursor::analyze(self.text, offset);

        if let Some(s) = &cur.string {
            let Some(kind) = self.classify_string(&cur) else { return Vec::new() };
            return self.string_completion(&cur, s.content_start, &s.value, kind);
        }

        if let Some(items) = self.member_completion(&cur) {
            return items;
        }

        if let Some(items) = self.param_completion(&cur) {
            return items;
        }

        if let Some(items) = self.config_bare_completion(&cur) {
            return items;
        }
        Vec::new()
    }

    fn string_completion(&self, cur: &Cursor, content_start: usize, value: &str, kind: StrKind) -> Vec<CompletionItem> {
        let mut start = content_start;
        let mut items = Vec::new();
        let edit_range = |start: usize| self.range(start, cur.offset);
        let is_callback = matches!(kind, StrKind::CallbackData { .. });
        match kind {
            StrKind::Keys(k) => {
                let mut seen = HashSet::new();
                for d in self.ws.keys(k) {
                    if !seen.insert(d.key.clone()) {
                        continue;
                    }
                    let (what, kind) = match k {
                        KeyKind::Tag => ("Tag", CompletionItemKind::CONSTANT),
                        KeyKind::GlobalData => ("Global data key", CompletionItemKind::VALUE),
                        KeyKind::UserData => ("User data key", CompletionItemKind::VALUE),
                        KeyKind::UpdateData => ("Update data key", CompletionItemKind::VALUE),
                    };
                    items.push(CompletionItem {
                        label: d.key.clone(),
                        kind: Some(kind),
                        detail: Some(format!("{} ({})", what, file_label(&d.uri, d.range.start.line))),
                        text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(edit_range(start), d.key.clone()))),
                        ..Default::default()
                    });
                }
            }
            StrKind::Steps { class } | StrKind::CallbackData { class } => {
                if let Some(at) = value.rfind('@') {
                    start = content_start + at + 1;
                } else if is_callback {
                    // Suggest method names only after the `@` character.
                    return Vec::new();
                }
                for (owner, m) in self.ws.conversation_steps(&class) {
                    items.push(CompletionItem {
                        label: m.name.clone(),
                        kind: Some(CompletionItemKind::METHOD),
                        detail: Some(m.signature()),
                        label_details: Some(CompletionItemLabelDetails {
                            detail: None,
                            description: Some(short_name(&owner.fqcn).to_string()),
                        }),
                        documentation: m.doc.as_ref().map(|d| markdown(doc_summary(d))),
                        text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(edit_range(start), m.name.clone()))),
                        ..Default::default()
                    });
                }
            }
            StrKind::ConfigKey { path } => {
                for k in self.config_children(&path) {
                    let name = k.path.last().cloned().unwrap_or_default();
                    items.push(config_item(&k, name.clone(), TextEdit::new(edit_range(start), name)));
                }
            }
            StrKind::ConfigTop => {
                for k in laravel::top_level_keys() {
                    let name = k.path[0].clone();
                    items.push(config_item(&k, name.clone(), TextEdit::new(edit_range(start), name)));
                }
            }
        }
        items
    }

    fn config_children(&self, path: &[String]) -> Vec<ConfigKey> {
        self.laravel
            .config_keys
            .iter()
            .filter(|k| k.path.len() == path.len() + 1 && k.path[..path.len()] == *path)
            .cloned()
            .collect()
    }

    /// Bare key position inside the `config` array (no quote typed yet).
    fn config_bare_completion(&self, cur: &Cursor) -> Option<Vec<CompletionItem>> {
        if !self.is_config_file() {
            return None;
        }
        let f = cur.innermost()?;
        let (prefix_start, typed) = match cur.partial() {
            Some(t) if matches!(t.tok, Tok::Ident(_)) => (t.start, f.arg_tokens <= 1),
            _ => (cur.offset, f.arg_tokens == 0),
        };
        if f.callee != Callee::Array || f.elem_has_arrow || !typed {
            return None;
        }
        if !cur.frames.iter().all(|fr| fr.callee == Callee::Array) || cur.frames.len() < 2 {
            return None;
        }
        let path: Vec<String> = cur.frames[1..].iter().map(|fr| fr.key.clone()).collect::<Option<_>>()?;
        if path.first().map(|p| p != "config").unwrap_or(true) {
            return None;
        }
        let range = self.range(prefix_start, cur.offset);
        Some(
            self.config_children(&path[1..])
                .into_iter()
                .map(|k| {
                    let name = k.path.last().cloned().unwrap_or_default();
                    let is_array = k.ty.as_deref() == Some("array") && self.config_children(&k.path).len() > 0;
                    let insert = if is_array {
                        format!("'{}' => [],", name)
                    } else {
                        format!("'{}' => ", name)
                    };
                    let mut item = config_item(&k, name.clone(), TextEdit::new(range, insert));
                    item.filter_text = Some(name);
                    item
                })
                .collect(),
        )
    }

    fn member_completion(&self, cur: &Cursor) -> Option<Vec<CompletionItem>> {
        let (class, is_static, facade, replace_start, _partial) = self.member_target(cur)?;
        let range = self.range(replace_start, cur.offset);
        let mut items = Vec::new();
        let mut seen = HashSet::new();

        if facade {
            // Laravel facade: every public method of Nutgram.
            for (owner, m) in self.ws.all_methods(nutgram::NUTGRAM) {
                if m.visibility != Visibility::Public || m.name.starts_with("__") {
                    continue;
                }
                if !seen.insert(m.name.to_ascii_lowercase()) {
                    continue;
                }
                let mut item = self.method_item(&m.name, &m.params, m.signature(), range);
                item.kind = Some(CompletionItemKind::METHOD);
                item.label_details = Some(CompletionItemLabelDetails {
                    detail: Some(format!("({})", params_short(&m.params))),
                    description: Some(short_name(&owner.fqcn).to_string()),
                });
                let mut doc = String::new();
                if let Some(d) = &m.doc {
                    doc.push_str(&doc_summary(d));
                }
                item.documentation = Some(markdown(format!(
                    "```php\n{}::{}\n```\n{}",
                    short_name(nutgram::LARAVEL_FACADE),
                    m.signature(),
                    doc
                )));
                items.push(item);
            }
        }

        let target = if facade { nutgram::NUTGRAM.to_string() } else { class.clone() };
        for m in self.macros_for(&target) {
            if !seen.insert(m.name.to_ascii_lowercase()) {
                continue;
            }
            let params = m.params.clone().unwrap_or_default();
            let mut item = self.method_item(&m.name, &params, m.signature(), range);
            item.label_details = Some(CompletionItemLabelDetails {
                detail: Some(format!("({})", params_short(&params))),
                description: Some(if m.mixin.is_some() { "mixin".to_string() } else { "macro".to_string() }),
            });
            item.documentation = Some(markdown(self.macro_doc(&m)));
            item.sort_text = Some(format!("0_{}", m.name));
            items.push(item);
        }
        let _ = is_static;
        Some(items)
    }

    fn method_item(&self, name: &str, params: &[ParamInfo], detail: String, range: Range) -> CompletionItem {
        let (insert, format) = if self.snippets {
            let required: Vec<&ParamInfo> = params.iter().filter(|p| p.default.is_none() && !p.variadic).collect();
            if required.is_empty() {
                (format!("{}($0)", name), InsertTextFormat::SNIPPET)
            } else {
                let ph: Vec<String> = required
                    .iter()
                    .enumerate()
                    .map(|(i, p)| format!("${{{}:\\${}}}", i + 1, p.name))
                    .collect();
                (format!("{}({})$0", name, ph.join(", ")), InsertTextFormat::SNIPPET)
            }
        } else {
            (name.to_string(), InsertTextFormat::PLAIN_TEXT)
        };
        CompletionItem {
            label: name.to_string(),
            kind: Some(CompletionItemKind::METHOD),
            detail: Some(detail),
            filter_text: Some(name.to_string()),
            insert_text_format: Some(format),
            text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(range, insert))),
            ..Default::default()
        }
    }

    fn macro_doc(&self, m: &MacroDef) -> String {
        let mut s = format!("```php\n{}\n```\n", m.signature());
        match &m.mixin {
            Some(mx) => s.push_str(&format!(
                "Mixin method from `{}`, registered on `{}`",
                short_name(mx),
                short_name(&m.target)
            )),
            None => s.push_str(&format!("Macro registered on `{}`", short_name(&m.target))),
        }
        if m.origin == Origin::Builtin {
            s.push_str(" (Laravel mixins)");
        } else {
            s.push_str(&format!(" in {}", file_label(&m.uri, m.range.start.line)));
        }
        s
    }

    /// `$bot->onCommand('start {name}', function (Nutgram $bot, $|`
    fn param_completion(&self, cur: &Cursor) -> Option<Vec<CompletionItem>> {
        let f = cur.innermost()?;
        if f.open != '(' || f.arg_index < 1 {
            return None;
        }
        let (start, ok) = match cur.partial() {
            Some(t) if matches!(t.tok, Tok::Var(_)) => (t.start, true),
            Some(_) => (cur.offset, false),
            None => {
                let last = cur.tokens.last()?;
                (cur.offset, last.is_punct(",") || matches!(last.tok, Tok::Ident(_)) || last.is_punct("..."))
            }
        };
        if !ok {
            return None;
        }
        let mut patterns: Vec<(String, String)> = Vec::new();
        match &f.callee {
            Callee::ClosureParams => {
                let outer = cur.frames.get(cur.frames.len().checked_sub(2)?)?;
                let name = outer.method_name()?;
                if outer.is_call() && outer.at_arg(1, "callable") && nutgram::is_pattern_handler(name) {
                    if let Some(p) = &outer.first_str {
                        patterns.push((name.to_string(), p.clone()));
                    }
                }
            }
            Callee::FunctionDeclParams { name } => {
                let class = cur.class_fqcn()?;
                for reg in self.ws.commands_for(&class, name) {
                    patterns.push(("onCommand".to_string(), reg.pattern.clone()));
                }
            }
            _ => return None,
        }
        if patterns.is_empty() {
            return None;
        }
        // Parameters already declared.
        let declared: HashSet<String> = cur.tokens[f.start_tok..]
            .iter()
            .filter(|t| cur.partial().map(|p| p.start != t.start).unwrap_or(true))
            .filter_map(|t| t.var().map(|v| v.to_string()))
            .collect();
        let range = self.range(start, cur.offset);
        let mut items = Vec::new();
        let mut seen = HashSet::new();
        for (handler, pattern) in &patterns {
            for (i, p) in nutgram::pattern_params(pattern).into_iter().enumerate() {
                if declared.contains(&p) || !seen.insert(p.clone()) {
                    continue;
                }
                let var = format!("${}", p);
                items.push(CompletionItem {
                    label: var.clone(),
                    kind: Some(CompletionItemKind::VARIABLE),
                    detail: Some(format!("Named parameter of {}('{}')", handler, pattern)),
                    filter_text: Some(var.clone()),
                    sort_text: Some(format!("0_{:02}", i)),
                    preselect: Some(i == 0),
                    text_edit: Some(CompletionTextEdit::Edit(TextEdit::new(range, var))),
                    ..Default::default()
                });
            }
        }
        Some(items)
    }

    // ------------------------------------------------------------------
    // Hover & definition
    // ------------------------------------------------------------------

    pub fn hover(&self, offset: usize) -> Option<Hover> {
        let (target, range) = self.target_at(offset)?;
        let contents = match target {
            Target::Macro(m) => self.macro_doc(&m),
            Target::FacadeMethod(sig, doc) => format!("```php\nTelegram::{}\n```\n{}", sig, doc),
            Target::Step { signature, class, doc, .. } => format!(
                "```php\n{}::{}\n```\n{}",
                short_name(&class),
                signature,
                doc
            ),
            Target::Key { kind, key, decls } => format!(
                "**{}** `{}`\n\nDeclared in: {}",
                match kind {
                    KeyKind::Tag => "Tag",
                    KeyKind::GlobalData => "Global data",
                    KeyKind::UserData => "User data",
                    KeyKind::UpdateData => "Update data",
                },
                key,
                decls
                    .iter()
                    .map(|l| file_label(&l.uri, l.range.start.line))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Target::Config(k) => config_doc(&k),
        };
        Some(Hover {
            contents: HoverContents::Markup(MarkupContent { kind: MarkupKind::Markdown, value: contents }),
            range: Some(range),
        })
    }

    pub fn definition(&self, offset: usize) -> Option<Vec<Location>> {
        let (target, _) = self.target_at(offset)?;
        match target {
            Target::Macro(m) if m.origin != Origin::Builtin => Some(vec![Location::new(m.uri, m.range)]),
            Target::Step { location, .. } => Some(vec![location]),
            Target::Key { decls, .. } if !decls.is_empty() => Some(decls),
            _ => None,
        }
    }

    fn target_at(&self, offset: usize) -> Option<(Target, Range)> {
        let tokens = tokenize(self.text);
        let tok = tokens
            .iter()
            .find(|t| t.start <= offset && offset <= t.end && !matches!(t.tok, Tok::Punct(_)))?;
        match &tok.tok {
            Tok::Ident(name) => {
                let cur = Cursor::analyze(self.text, tok.end);
                let (class, _is_static, facade, _, _) = self.member_target(&cur)?;
                let range = self.range(tok.start, tok.end);
                if facade {
                    if let Some((_, m)) = self.ws.find_method(nutgram::NUTGRAM, name) {
                        let doc = m.doc.as_deref().map(doc_summary).unwrap_or_default();
                        return Some((Target::FacadeMethod(m.signature(), doc), range));
                    }
                }
                let target = if facade { nutgram::NUTGRAM.to_string() } else { class };
                let m = self
                    .macros_for(&target)
                    .into_iter()
                    .find(|m| m.name.eq_ignore_ascii_case(name))?;
                Some((Target::Macro(m), range))
            }
            Tok::Str { value, quote, .. } if *quote == '\'' || *quote == '"' => {
                let inner = (offset.max(tok.start + 1)).min(tok.start + 1 + value.len());
                let cur = Cursor::analyze(self.text, inner);
                let kind = self.classify_string(&cur)?;
                let content_start = tok.start + 1;
                let full_range = self.range(content_start, content_start + value.len());
                match kind {
                    StrKind::Keys(k) => {
                        let decls: Vec<Location> = self
                            .ws
                            .keys(k)
                            .into_iter()
                            .filter(|d| &d.key == value)
                            .map(|d| Location::new(d.uri.clone(), d.range))
                            .collect();
                        if decls.is_empty() {
                            return None;
                        }
                        Some((Target::Key { kind: k, key: value.clone(), decls }, full_range))
                    }
                    StrKind::Steps { class } | StrKind::CallbackData { class } => {
                        let (method, range) = match value.rfind('@') {
                            Some(at) => (
                                &value[at + 1..],
                                self.range(content_start + at + 1, content_start + value.len()),
                            ),
                            None => (value.as_str(), full_range),
                        };
                        let (owner, m) = self
                            .ws
                            .conversation_steps(&class)
                            .into_iter()
                            .find(|(_, m)| m.name.eq_ignore_ascii_case(method))?;
                        Some((
                            Target::Step {
                                signature: m.signature(),
                                class: owner.fqcn.clone(),
                                doc: m.doc.as_deref().map(doc_summary).unwrap_or_default(),
                                location: Location::new(owner.uri.clone(), m.range),
                            },
                            range,
                        ))
                    }
                    StrKind::ConfigKey { path } => {
                        let mut full = path.clone();
                        full.push(value.clone());
                        let k = self.laravel.config_keys.iter().find(|k| k.path == full)?.clone();
                        Some((Target::Config(k), full_range))
                    }
                    StrKind::ConfigTop => {
                        let k = laravel::top_level_keys().into_iter().find(|k| &k.path[0] == value)?;
                        Some((Target::Config(k), full_range))
                    }
                }
            }
            _ => None,
        }
    }
}

enum Target {
    Macro(MacroDef),
    FacadeMethod(String, String),
    Step { signature: String, class: String, doc: String, location: Location },
    Key { kind: KeyKind, key: String, decls: Vec<Location> },
    Config(ConfigKey),
}

fn markdown(value: String) -> Documentation {
    Documentation::MarkupContent(MarkupContent { kind: MarkupKind::Markdown, value })
}

fn params_short(params: &[ParamInfo]) -> String {
    params.iter().map(|p| p.signature()).collect::<Vec<_>>().join(", ")
}

fn config_doc(k: &ConfigKey) -> String {
    format!(
        "```php\n'{}' => {}\n```\n{}",
        k.path.join("' => ['"),
        k.ty.clone().unwrap_or_else(|| "mixed".to_string()),
        k.doc
    )
}

fn config_item(k: &ConfigKey, label: String, edit: TextEdit) -> CompletionItem {
    CompletionItem {
        label,
        kind: Some(CompletionItemKind::PROPERTY),
        detail: k.ty.clone(),
        documentation: Some(markdown(config_doc(k))),
        text_edit: Some(CompletionTextEdit::Edit(edit)),
        ..Default::default()
    }
}

pub fn file_label(uri: &Uri, line: u32) -> String {
    let s = uri.as_str();
    let name = s.rsplit('/').next().unwrap_or(s).to_string();
    format!("{}:{}", name, line + 1)
}

/// Mixins of the Laravel package, used when vendor/nutgram/laravel is not
/// available for indexing.
pub fn builtin_laravel_macros(uri: &Uri) -> Vec<MacroDef> {
    let p = |name: &str, ty: &str, default: Option<&str>| ParamInfo {
        name: name.to_string(),
        ty: Some(ty.to_string()),
        class: None,
        default: default.map(|d| d.to_string()),
        variadic: false,
        by_ref: false,
    };
    vec![
        MacroDef {
            target: nutgram::NUTGRAM.to_string(),
            name: "downloadFileToDisk".to_string(),
            params: Some(vec![
                p("file", "File", None),
                p("path", "string", None),
                p("disk", "?string", Some("null")),
                p("clientOpt", "array", Some("[]")),
            ]),
            return_type: Some("bool".to_string()),
            return_class: None,
            uri: uri.clone(),
            range: Range::default(),
            mixin: Some("Nutgram\\Laravel\\Mixins\\NutgramMixin".to_string()),
            origin: Origin::Builtin,
        },
        MacroDef {
            target: nutgram::FILE.to_string(),
            name: "saveToDisk".to_string(),
            params: Some(vec![
                p("path", "string", None),
                p("disk", "?string", Some("null")),
                p("clientOpt", "array", Some("[]")),
            ]),
            return_type: Some("bool".to_string()),
            return_class: None,
            uri: uri.clone(),
            range: Range::default(),
            mixin: Some("Nutgram\\Laravel\\Mixins\\FileMixin".to_string()),
            origin: Origin::Builtin,
        },
    ]
}
