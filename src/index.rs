//! Workspace index: classes, macros, mixins, tags, data keys and command
//! registrations found in the PHP files of the project (and of the Nutgram
//! packages installed in `vendor/`).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use mago_allocator::LocalArena;
use mago_span::HasSpan;
use mago_syntax::cst::*;
use mago_syntax::walker::Walker;
use tower_lsp_server::ls_types::{Range, Uri};

use crate::line_index::LineIndex;
use crate::nutgram;
use crate::php::{self, bytes, NameCtx, Parsed};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// Code of the user project.
    Project,
    /// vendor/nutgram/nutgram
    VendorNutgram,
    /// vendor/nutgram/laravel
    VendorLaravel,
    /// Built into the language server (used when vendor sources are missing).
    Builtin,
}

#[derive(Debug, Clone, Default)]
pub struct ParamInfo {
    pub name: String,
    pub ty: Option<String>,
    /// Resolved class of the type hint, if any.
    pub class: Option<String>,
    pub default: Option<String>,
    pub variadic: bool,
    pub by_ref: bool,
}

impl ParamInfo {
    pub fn signature(&self) -> String {
        let mut s = String::new();
        if let Some(t) = &self.ty {
            s.push_str(t);
            s.push(' ');
        }
        if self.by_ref {
            s.push('&');
        }
        if self.variadic {
            s.push_str("...");
        }
        s.push('$');
        s.push_str(&self.name);
        if let Some(d) = &self.default {
            s.push_str(" = ");
            s.push_str(d);
        }
        s
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visibility {
    Public,
    Protected,
    Private,
}

#[derive(Debug, Clone)]
pub struct ClosureSig {
    pub params: Vec<ParamInfo>,
    pub return_type: Option<String>,
    pub return_class: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MethodInfo {
    pub name: String,
    pub params: Vec<ParamInfo>,
    pub return_type: Option<String>,
    /// Resolved class returned by the method (`static` for self/static/$this).
    pub return_class: Option<String>,
    pub is_static: bool,
    pub visibility: Visibility,
    pub doc: Option<String>,
    pub range: Range,
    /// For mixin classes: signature of the closure returned by the method.
    pub returned_closure: Option<ClosureSig>,
}

impl MethodInfo {
    pub fn signature(&self) -> String {
        let params: Vec<String> = self.params.iter().map(|p| p.signature()).collect();
        let mut s = format!("{}({})", self.name, params.join(", "));
        if let Some(r) = &self.return_type {
            s.push_str(": ");
            s.push_str(r);
        }
        s
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)] // kept for hover/definition features
pub struct PropertyInfo {
    pub name: String,
    pub ty: Option<String>,
    pub class: Option<String>,
    pub is_static: bool,
    pub default_string: Option<String>,
    pub range: Range,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassKind {
    Class,
    Trait,
    Interface,
    Enum,
}

#[derive(Debug, Clone)]
#[allow(dead_code)] // kept for hover/definition features
pub struct ClassInfo {
    pub fqcn: String,
    pub kind: ClassKind,
    pub parent: Option<String>,
    pub interfaces: Vec<String>,
    pub traits: Vec<String>,
    pub methods: Vec<MethodInfo>,
    pub properties: Vec<PropertyInfo>,
    pub uri: Uri,
    pub range: Range,
    pub origin: Origin,
    /// Byte range of the declaration in its file.
    pub byte_range: (usize, usize),
}

impl ClassInfo {
    pub fn method(&self, name: &str) -> Option<&MethodInfo> {
        self.methods
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(name))
    }

    pub fn property(&self, name: &str) -> Option<&PropertyInfo> {
        self.properties.iter().find(|p| p.name == name)
    }
}

#[derive(Debug, Clone)]
pub struct MacroDef {
    /// Class the macro was registered on.
    pub target: String,
    pub name: String,
    pub params: Option<Vec<ParamInfo>>,
    pub return_type: Option<String>,
    pub return_class: Option<String>,
    pub uri: Uri,
    pub range: Range,
    /// Set when the macro comes from a mixin class.
    pub mixin: Option<String>,
    pub origin: Origin,
}

impl MacroDef {
    pub fn signature(&self) -> String {
        let params = match &self.params {
            Some(p) => p.iter().map(|p| p.signature()).collect::<Vec<_>>().join(", "),
            None => "...".to_string(),
        };
        let mut s = format!("{}({})", self.name, params);
        if let Some(r) = &self.return_type {
            s.push_str(": ");
            s.push_str(r);
        }
        s
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)] // kept for hover/definition features
pub struct MixinCall {
    pub target: String,
    pub mixin_class: String,
    pub uri: Uri,
    pub range: Range,
    pub origin: Origin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyKind {
    Tag,
    GlobalData,
    UserData,
    UpdateData,
}

#[derive(Debug, Clone)]
pub struct KeyDecl {
    pub kind: KeyKind,
    pub key: String,
    pub uri: Uri,
    pub range: Range,
}

#[derive(Debug, Clone)]
#[allow(dead_code)] // kept for hover/definition features
pub struct CommandReg {
    pub pattern: String,
    pub class: String,
    pub method: String,
    pub uri: Uri,
    pub range: Range,
}

#[derive(Debug, Clone)]
pub struct FileIndex {
    pub uri: Uri,
    pub origin: Origin,
    pub classes: Vec<Arc<ClassInfo>>,
    pub macros: Vec<MacroDef>,
    pub mixins: Vec<MixinCall>,
    pub keys: Vec<KeyDecl>,
    pub commands: Vec<CommandReg>,
}

/// Index of the whole workspace.
#[derive(Debug, Default)]
pub struct Workspace {
    pub files: HashMap<Uri, FileIndex>,
    /// lowercase fqcn -> class
    classes: HashMap<String, Arc<ClassInfo>>,
}

impl Workspace {
    pub fn update(&mut self, file: FileIndex) {
        self.remove(&file.uri.clone());
        for c in &file.classes {
            let key = c.fqcn.to_ascii_lowercase();
            // Project classes win over vendor ones with the same name.
            let replace = match self.classes.get(&key) {
                Some(existing) => {
                    !(existing.origin == Origin::Project && c.origin != Origin::Project)
                }
                None => true,
            };
            if replace {
                self.classes.insert(key, c.clone());
            }
        }
        self.files.insert(file.uri.clone(), file);
    }

    pub fn remove(&mut self, uri: &Uri) {
        if let Some(old) = self.files.remove(uri) {
            for c in &old.classes {
                let key = c.fqcn.to_ascii_lowercase();
                if self.classes.get(&key).map(|e| &e.uri == uri).unwrap_or(false) {
                    self.classes.remove(&key);
                    // Another file may declare the same class.
                    if let Some(other) = self
                        .files
                        .values()
                        .flat_map(|f| f.classes.iter())
                        .find(|o| o.fqcn.eq_ignore_ascii_case(&c.fqcn))
                    {
                        self.classes.insert(key, other.clone());
                    }
                }
            }
        }
    }

    pub fn class(&self, fqcn: &str) -> Option<&Arc<ClassInfo>> {
        self.classes
            .get(&fqcn.trim_start_matches('\\').to_ascii_lowercase())
    }

    /// Class itself + parents (closest first).
    pub fn ancestors(&self, fqcn: &str) -> Vec<String> {
        let mut out = vec![fqcn.to_string()];
        let mut seen = HashSet::new();
        seen.insert(fqcn.to_ascii_lowercase());
        let mut current = fqcn.to_string();
        loop {
            let parent = match self.class(&current) {
                Some(c) => c.parent.clone(),
                None => nutgram::known_parent(&current).map(|s| s.to_string()),
            };
            match parent {
                Some(p) if seen.insert(p.to_ascii_lowercase()) => {
                    out.push(p.clone());
                    current = p;
                }
                _ => break,
            }
        }
        out
    }

    pub fn is_subclass_of(&self, fqcn: &str, ancestor: &str) -> bool {
        if fqcn.eq_ignore_ascii_case(ancestor) {
            return true;
        }
        if self
            .ancestors(fqcn)
            .iter()
            .any(|a| a.eq_ignore_ascii_case(ancestor))
        {
            return true;
        }
        // Telegram types without vendor sources.
        if ancestor.eq_ignore_ascii_case(nutgram::BASE_TYPE)
            && self.class(fqcn).is_none()
            && fqcn.starts_with(nutgram::TYPES_NS)
        {
            return true;
        }
        false
    }

    /// Classes and traits making up `fqcn`, in method resolution order.
    pub fn hierarchy(&self, fqcn: &str) -> Vec<Arc<ClassInfo>> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut queue = vec![fqcn.to_string()];
        while let Some(name) = queue.pop() {
            if !seen.insert(name.to_ascii_lowercase()) {
                continue;
            }
            let Some(c) = self.class(&name) else {
                if let Some(p) = nutgram::known_parent(&name) {
                    queue.push(p.to_string());
                }
                continue;
            };
            out.push(c.clone());
            // Parent is processed after traits (pushed first => popped last).
            if let Some(p) = &c.parent {
                queue.push(p.clone());
            }
            for i in c.interfaces.iter().rev() {
                queue.push(i.clone());
            }
            for t in c.traits.iter().rev() {
                queue.push(t.clone());
            }
        }
        out
    }

    pub fn find_method(&self, fqcn: &str, name: &str) -> Option<(Arc<ClassInfo>, MethodInfo)> {
        for c in self.hierarchy(fqcn) {
            if let Some(m) = c.method(name) {
                return Some((c.clone(), m.clone()));
            }
        }
        None
    }

    pub fn find_property(&self, fqcn: &str, name: &str) -> Option<PropertyInfo> {
        for c in self.hierarchy(fqcn) {
            if let Some(p) = c.property(name) {
                return Some(p.clone());
            }
        }
        None
    }

    /// All methods available on a class (first declaration wins).
    pub fn all_methods(&self, fqcn: &str) -> Vec<(Arc<ClassInfo>, MethodInfo)> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for c in self.hierarchy(fqcn) {
            for m in &c.methods {
                if seen.insert(m.name.to_ascii_lowercase()) {
                    out.push((c.clone(), m.clone()));
                }
            }
        }
        out
    }

    /// Every macro declared in the workspace, mixins expanded.
    /// Macros coming from the Laravel package are returned only when
    /// `include_laravel` is set.
    pub fn macros(&self, include_laravel: bool) -> Vec<MacroDef> {
        let mut out = Vec::new();
        for f in self.files.values() {
            if f.origin == Origin::VendorNutgram {
                continue;
            }
            if f.origin == Origin::VendorLaravel && !include_laravel {
                continue;
            }
            out.extend(f.macros.iter().cloned());
            for mx in &f.mixins {
                out.extend(self.expand_mixin(mx));
            }
        }
        out
    }

    fn expand_mixin(&self, mx: &MixinCall) -> Vec<MacroDef> {
        let Some(class) = self.class(&mx.mixin_class) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (owner, m) in self.all_methods(&class.fqcn) {
            if m.visibility == Visibility::Private || m.name.starts_with("__") || m.is_static {
                continue;
            }
            let (params, return_type, return_class) = match &m.returned_closure {
                Some(c) => (Some(c.params.clone()), c.return_type.clone(), c.return_class.clone()),
                None => (None, None, None),
            };
            out.push(MacroDef {
                target: mx.target.clone(),
                name: m.name.clone(),
                params,
                return_type,
                return_class,
                uri: owner.uri.clone(),
                range: m.range,
                mixin: Some(class.fqcn.clone()),
                origin: mx.origin,
            });
        }
        out
    }

    /// Macros callable on an instance of `fqcn`.
    pub fn macros_for(&self, fqcn: &str, include_laravel: bool) -> Vec<MacroDef> {
        let ancestors = self.ancestors(fqcn);
        let mut out: Vec<MacroDef> = self
            .macros(include_laravel)
            .into_iter()
            .filter(|m| {
                ancestors.iter().any(|a| a.eq_ignore_ascii_case(&m.target))
                    || self.is_subclass_of(fqcn, &m.target)
            })
            .collect();
        let mut seen = HashSet::new();
        out.retain(|m| seen.insert(m.name.to_ascii_lowercase()));
        out
    }

    pub fn keys(&self, kind: KeyKind) -> Vec<&KeyDecl> {
        self.files
            .values()
            .filter(|f| f.origin == Origin::Project)
            .flat_map(|f| f.keys.iter())
            .filter(|k| k.kind == kind)
            .collect()
    }

    pub fn commands_for(&self, class: &str, method: &str) -> Vec<&CommandReg> {
        self.files
            .values()
            .flat_map(|f| f.commands.iter())
            .filter(|c| c.class.eq_ignore_ascii_case(class) && c.method.eq_ignore_ascii_case(method))
            .collect()
    }

    /// Methods declared by a conversation class and by its user defined
    /// parents (Nutgram base classes excluded).
    pub fn conversation_steps(&self, fqcn: &str) -> Vec<(Arc<ClassInfo>, MethodInfo)> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for name in self.ancestors(fqcn) {
            if nutgram::is_framework_class(&name) {
                break;
            }
            let Some(c) = self.class(&name) else { break };
            if c.origin != Origin::Project {
                break;
            }
            for t in c.traits.iter() {
                if let Some(tc) = self.class(t) {
                    if tc.origin == Origin::Project {
                        for m in &tc.methods {
                            if is_step_candidate(m) && seen.insert(m.name.to_ascii_lowercase()) {
                                out.push((tc.clone(), m.clone()));
                            }
                        }
                    }
                }
            }
            for m in &c.methods {
                if is_step_candidate(m) && seen.insert(m.name.to_ascii_lowercase()) {
                    out.push((c.clone(), m.clone()));
                }
            }
        }
        out
    }
}

fn is_step_candidate(m: &MethodInfo) -> bool {
    !m.name.starts_with("__") && !m.is_static
}

// ---------------------------------------------------------------------------
// Extraction
// ---------------------------------------------------------------------------

/// Indexes a PHP source file.
pub fn index_file(uri: &Uri, src: &str, origin: Origin) -> FileIndex {
    let arena = LocalArena::new();
    let p = php::parse(&arena, src);
    let mut ctx = ExCtx {
        p: &p,
        li: LineIndex::new(src),
        uri,
        origin,
        classes: Vec::new(),
        scopes: Vec::new(),
        out: FileIndex {
            uri: uri.clone(),
            origin,
            classes: Vec::new(),
            macros: Vec::new(),
            mixins: Vec::new(),
            keys: Vec::new(),
            commands: Vec::new(),
        },
    };
    Extractor.walk_program(p.program, &mut ctx);
    ctx.out
}

struct ExCtx<'p, 'a> {
    p: &'p Parsed<'a>,
    li: LineIndex,
    uri: &'p Uri,
    origin: Origin,
    /// Enclosing class declarations (fqcn, parent); anonymous classes are `None`.
    classes: Vec<Option<(String, Option<String>)>>,
    /// Parameters of the enclosing function-likes: (params, is_arrow_function).
    scopes: Vec<(Vec<ParamInfo>, bool)>,
    out: FileIndex,
}

struct Extractor;

impl<'ast, 'arena, 'p> Walker<'ast, 'arena, ExCtx<'p, 'arena>> for Extractor {
    fn walk_in_class(&self, c: &'ast Class<'arena>, ctx: &mut ExCtx<'p, 'arena>) {
        let parent = c.extends.as_ref().and_then(|e| e.types.first()).map(|t| ctx.p.resolve_ident(t));
        let interfaces = c
            .implements
            .as_ref()
            .map(|i| i.types.iter().map(|t| ctx.p.resolve_ident(t)).collect())
            .unwrap_or_default();
        ctx.class_decl(c, &c.name, ClassKind::Class, parent, interfaces, &c.members);
    }
    fn walk_out_class(&self, _: &'ast Class<'arena>, ctx: &mut ExCtx<'p, 'arena>) {
        ctx.classes.pop();
    }
    fn walk_in_interface(&self, c: &'ast Interface<'arena>, ctx: &mut ExCtx<'p, 'arena>) {
        let interfaces = c
            .extends
            .as_ref()
            .map(|i| i.types.iter().map(|t| ctx.p.resolve_ident(t)).collect())
            .unwrap_or_default();
        ctx.class_decl(c, &c.name, ClassKind::Interface, None, interfaces, &c.members);
    }
    fn walk_out_interface(&self, _: &'ast Interface<'arena>, ctx: &mut ExCtx<'p, 'arena>) {
        ctx.classes.pop();
    }
    fn walk_in_trait(&self, c: &'ast Trait<'arena>, ctx: &mut ExCtx<'p, 'arena>) {
        ctx.class_decl(c, &c.name, ClassKind::Trait, None, Vec::new(), &c.members);
    }
    fn walk_out_trait(&self, _: &'ast Trait<'arena>, ctx: &mut ExCtx<'p, 'arena>) {
        ctx.classes.pop();
    }
    fn walk_in_enum(&self, c: &'ast Enum<'arena>, ctx: &mut ExCtx<'p, 'arena>) {
        let interfaces = c
            .implements
            .as_ref()
            .map(|i| i.types.iter().map(|t| ctx.p.resolve_ident(t)).collect())
            .unwrap_or_default();
        ctx.class_decl(c, &c.name, ClassKind::Enum, None, interfaces, &c.members);
    }
    fn walk_out_enum(&self, _: &'ast Enum<'arena>, ctx: &mut ExCtx<'p, 'arena>) {
        ctx.classes.pop();
    }
    fn walk_in_anonymous_class(&self, _: &'ast AnonymousClass<'arena>, ctx: &mut ExCtx<'p, 'arena>) {
        ctx.classes.push(None);
    }
    fn walk_out_anonymous_class(&self, _: &'ast AnonymousClass<'arena>, ctx: &mut ExCtx<'p, 'arena>) {
        ctx.classes.pop();
    }

    fn walk_in_method(&self, m: &'ast Method<'arena>, ctx: &mut ExCtx<'p, 'arena>) {
        let params = ctx.params(&m.parameter_list);
        ctx.scopes.push((params, false));
    }
    fn walk_out_method(&self, _: &'ast Method<'arena>, ctx: &mut ExCtx<'p, 'arena>) {
        ctx.scopes.pop();
    }
    fn walk_in_function(&self, f: &'ast Function<'arena>, ctx: &mut ExCtx<'p, 'arena>) {
        let params = ctx.params(&f.parameter_list);
        ctx.scopes.push((params, false));
    }
    fn walk_out_function(&self, _: &'ast Function<'arena>, ctx: &mut ExCtx<'p, 'arena>) {
        ctx.scopes.pop();
    }
    fn walk_in_closure(&self, f: &'ast Closure<'arena>, ctx: &mut ExCtx<'p, 'arena>) {
        let params = ctx.params(&f.parameter_list);
        ctx.scopes.push((params, false));
    }
    fn walk_out_closure(&self, _: &'ast Closure<'arena>, ctx: &mut ExCtx<'p, 'arena>) {
        ctx.scopes.pop();
    }
    fn walk_in_arrow_function(&self, f: &'ast ArrowFunction<'arena>, ctx: &mut ExCtx<'p, 'arena>) {
        let params = ctx.params(&f.parameter_list);
        ctx.scopes.push((params, true));
    }
    fn walk_out_arrow_function(&self, _: &'ast ArrowFunction<'arena>, ctx: &mut ExCtx<'p, 'arena>) {
        ctx.scopes.pop();
    }

    fn walk_in_static_method_call(&self, call: &'ast StaticMethodCall<'arena>, ctx: &mut ExCtx<'p, 'arena>) {
        if ctx.origin != Origin::VendorNutgram {
            ctx.static_call(call);
        }
    }
    fn walk_in_method_call(&self, call: &'ast MethodCall<'arena>, ctx: &mut ExCtx<'p, 'arena>) {
        if ctx.origin == Origin::Project {
            ctx.member_call(call.object, &call.method, &call.argument_list);
        }
    }
    fn walk_in_null_safe_method_call(&self, call: &'ast NullSafeMethodCall<'arena>, ctx: &mut ExCtx<'p, 'arena>) {
        if ctx.origin == Origin::Project {
            ctx.member_call(call.object, &call.method, &call.argument_list);
        }
    }
}

impl<'p, 'a> ExCtx<'p, 'a> {
    fn range(&self, node: &impl HasSpan) -> Range {
        self.li.range(self.p.src, php::start(node), php::end(node))
    }

    fn current_class(&self) -> Option<&(String, Option<String>)> {
        self.classes.last().and_then(|c| c.as_ref())
    }

    // ----- classes -------------------------------------------------------

    fn class_decl(
        &mut self,
        node: &impl HasSpan,
        name: &LocalIdentifier<'a>,
        kind: ClassKind,
        parent: Option<String>,
        interfaces: Vec<String>,
        members: &Sequence<'a, ClassLikeMember<'a>>,
    ) {
        let short = bytes(name.value);
        let fqcn = match self.p.names.resolve(name) {
            Some(n) => bytes(n).trim_start_matches('\\').to_string(),
            None => {
                let ns = self.p.name_ctx_at(php::start(node)).namespace;
                if ns.is_empty() {
                    short.to_string()
                } else {
                    format!("{}\\{}", ns, short)
                }
            }
        };
        let name_ctx = self.p.name_ctx_at(php::start(node));

        let mut traits = Vec::new();
        let mut methods = Vec::new();
        let mut properties = Vec::new();
        for member in members.iter() {
            match member {
                ClassLikeMember::TraitUse(tu) => {
                    traits.extend(tu.trait_names.iter().map(|t| self.p.resolve_ident(t)));
                }
                ClassLikeMember::Method(m) => {
                    let info = self.method(m, &name_ctx);
                    if info.name.eq_ignore_ascii_case("__construct") {
                        for param in m.parameter_list.parameters.iter() {
                            if !param.modifiers.is_empty() {
                                let pi = self.param(param);
                                properties.push(PropertyInfo {
                                    name: pi.name.clone(),
                                    ty: pi.ty.clone(),
                                    class: pi.class.clone(),
                                    is_static: false,
                                    default_string: None,
                                    range: self.range(&param.variable),
                                });
                            }
                        }
                    }
                    methods.push(info);
                }
                ClassLikeMember::Property(prop) => properties.extend(self.properties(prop, &name_ctx)),
                _ => {}
            }
        }

        if let Some(doc) = self.p.docblock(node) {
            self.doc_members(&doc, node, &name_ctx, &mut methods, &mut properties);
        }

        self.out.classes.push(Arc::new(ClassInfo {
            fqcn: fqcn.clone(),
            kind,
            parent: parent.clone(),
            interfaces,
            traits,
            methods,
            properties,
            uri: self.uri.clone(),
            range: self.range(name),
            origin: self.origin,
            byte_range: (php::start(node), php::end(node)),
        }));
        self.classes.push(Some((fqcn, parent)));
    }

    fn doc_members(
        &self,
        doc: &str,
        node: &impl HasSpan,
        name_ctx: &NameCtx,
        methods: &mut Vec<MethodInfo>,
        properties: &mut Vec<PropertyInfo>,
    ) {
        for line in doc.lines() {
            let line = line.trim().trim_start_matches("/**").trim_start_matches('*').trim();
            if let Some(rest) = line
                .strip_prefix("@property-read")
                .or_else(|| line.strip_prefix("@property"))
            {
                let mut parts = rest.split_whitespace();
                let (Some(ty), Some(var)) = (parts.next(), parts.next()) else { continue };
                if let Some(name) = var.strip_prefix('$') {
                    if properties.iter().any(|p| p.name == name) {
                        continue;
                    }
                    properties.push(PropertyInfo {
                        name: name.to_string(),
                        ty: Some(ty.to_string()),
                        class: name_ctx.resolve_type(ty),
                        is_static: false,
                        default_string: None,
                        range: self.range(node),
                    });
                }
            } else if let Some(rest) = line.strip_prefix("@method") {
                let rest = rest.trim();
                let (is_static, rest) = match rest.strip_prefix("static ") {
                    Some(r) => (true, r.trim()),
                    None => (false, rest),
                };
                let Some(paren) = rest.find('(') else { continue };
                let head = rest[..paren].trim();
                let (ret, name) = match head.rsplit_once(char::is_whitespace) {
                    Some((r, n)) => (Some(r.trim().to_string()), n.trim().to_string()),
                    None => (None, head.to_string()),
                };
                if name.is_empty() || methods.iter().any(|m| m.name.eq_ignore_ascii_case(&name)) {
                    continue;
                }
                methods.push(MethodInfo {
                    return_class: ret.as_deref().and_then(|r| name_ctx.resolve_type(r)),
                    return_type: ret,
                    name,
                    params: Vec::new(),
                    is_static,
                    visibility: Visibility::Public,
                    doc: None,
                    range: self.range(node),
                    returned_closure: None,
                });
            }
        }
    }

    fn method(&self, m: &Method<'a>, name_ctx: &NameCtx) -> MethodInfo {
        let mut visibility = Visibility::Public;
        for modifier in m.modifiers.iter() {
            match modifier {
                Modifier::Protected(_) => visibility = Visibility::Protected,
                Modifier::Private(_) => visibility = Visibility::Private,
                _ => {}
            }
        }
        let doc = self.p.docblock(m);
        let return_type = m.return_type_hint.as_ref().map(|r| self.p.text(r.hint.span()).to_string());
        let mut return_class = m.return_type_hint.as_ref().and_then(|r| self.p.hint_class(&r.hint));
        if return_class.is_none() {
            if let Some(d) = &doc {
                return_class = doc_tag_type(d, "@return").and_then(|t| name_ctx.resolve_type(&t));
            }
        }
        let returned_closure = match &m.body {
            MethodBody::Concrete(block) => self.returned_closure(block),
            MethodBody::Abstract(_) => None,
        };
        MethodInfo {
            name: bytes(m.name.value).to_string(),
            params: self.params(&m.parameter_list),
            return_type,
            return_class,
            is_static: php::is_static(&m.modifiers),
            visibility,
            doc,
            range: self.range(&m.name),
            returned_closure,
        }
    }

    fn returned_closure(&self, block: &Block<'a>) -> Option<ClosureSig> {
        for st in block.statements.iter() {
            if let Statement::Return(r) = st {
                return match r.value? {
                    Expression::Closure(c) => Some(self.closure_sig(&c.parameter_list, c.return_type_hint.as_ref())),
                    Expression::ArrowFunction(c) => {
                        Some(self.closure_sig(&c.parameter_list, c.return_type_hint.as_ref()))
                    }
                    _ => None,
                };
            }
        }
        None
    }

    fn closure_sig(
        &self,
        params: &FunctionLikeParameterList<'a>,
        ret: Option<&FunctionLikeReturnTypeHint<'a>>,
    ) -> ClosureSig {
        ClosureSig {
            params: self.params(params),
            return_type: ret.map(|r| self.p.text(r.hint.span()).to_string()),
            return_class: ret.and_then(|r| self.p.hint_class(&r.hint)),
        }
    }

    fn params(&self, list: &FunctionLikeParameterList<'a>) -> Vec<ParamInfo> {
        list.parameters.iter().map(|p| self.param(p)).collect()
    }

    fn param(&self, p: &FunctionLikeParameter<'a>) -> ParamInfo {
        ParamInfo {
            name: bytes(p.variable.name).trim_start_matches('$').to_string(),
            ty: p.hint.as_ref().map(|h| self.p.text(h.span()).to_string()),
            class: p.hint.as_ref().and_then(|h| self.p.hint_class(h)),
            default: p.default_value.as_ref().map(|d| self.p.text(d.value.span()).to_string()),
            variadic: p.ellipsis.is_some(),
            by_ref: p.ampersand.is_some(),
        }
    }

    fn properties(&self, prop: &Property<'a>, name_ctx: &NameCtx) -> Vec<PropertyInfo> {
        let (modifiers, hint, items): (_, _, Vec<&PropertyItem<'a>>) = match prop {
            Property::Plain(p) => (&p.modifiers, p.hint.as_ref(), p.items.iter().collect()),
            Property::Hooked(p) => (&p.modifiers, p.hint.as_ref(), vec![&p.item]),
        };
        let ty = hint.map(|h| self.p.text(h.span()).to_string());
        let mut class = hint.and_then(|h| self.p.hint_class(h));
        if class.is_none() {
            if let Some(doc) = self.p.docblock(prop) {
                class = doc_tag_type(&doc, "@var").and_then(|t| name_ctx.resolve_type(&t));
            }
        }
        let is_static = php::is_static(modifiers);
        items
            .into_iter()
            .map(|item| {
                let (var, value) = match item {
                    PropertyItem::Abstract(a) => (&a.variable, None),
                    PropertyItem::Concrete(c) => (&c.variable, Some(c.value)),
                };
                PropertyInfo {
                    name: bytes(var.name).trim_start_matches('$').to_string(),
                    ty: ty.clone(),
                    class: class.clone(),
                    is_static,
                    default_string: value.and_then(php::string_value),
                    range: self.range(var),
                }
            })
            .collect()
    }

    // ----- calls ---------------------------------------------------------

    /// Resolves the class of a static call (`Foo::`, `self::`, `parent::`).
    fn scope_class(&self, class: &Expression<'a>) -> Option<String> {
        match class {
            Expression::Identifier(id) => Some(self.p.resolve_ident(id)),
            Expression::Self_(_) | Expression::Static(_) => self.current_class().map(|c| c.0.clone()),
            Expression::Parent(_) => self.current_class().and_then(|c| c.1.clone()),
            _ => None,
        }
    }

    fn static_call(&mut self, call: &StaticMethodCall<'a>) {
        let Some(method) = php::selector_name(&call.method) else { return };
        let Some(target) = self.scope_class(call.class) else { return };
        let args = php::call_arguments(&call.argument_list);
        match method.to_ascii_lowercase().as_str() {
            "macro" => {
                let Some(name_expr) = php::find_argument(&args, 0, "name") else { return };
                let Some(macro_name) = php::string_value(name_expr) else { return };
                let mut def = MacroDef {
                    target,
                    name: macro_name,
                    params: None,
                    return_type: None,
                    return_class: None,
                    uri: self.uri.clone(),
                    range: self.range(name_expr),
                    mixin: None,
                    origin: self.origin,
                };
                let sig = match php::find_argument(&args, 1, "macro") {
                    Some(Expression::Closure(c)) => Some(self.closure_sig(&c.parameter_list, c.return_type_hint.as_ref())),
                    Some(Expression::ArrowFunction(c)) => {
                        Some(self.closure_sig(&c.parameter_list, c.return_type_hint.as_ref()))
                    }
                    _ => None,
                };
                if let Some(sig) = sig {
                    def.params = Some(sig.params);
                    def.return_type = sig.return_type;
                    def.return_class = sig.return_class;
                }
                self.out.macros.push(def);
            }
            "mixin" => {
                let Some(Expression::Instantiation(inst)) = php::find_argument(&args, 0, "mixin") else { return };
                let Expression::Identifier(cls) = inst.class else { return };
                self.out.mixins.push(MixinCall {
                    target,
                    mixin_class: self.p.resolve_ident(cls),
                    uri: self.uri.clone(),
                    range: self.range(call),
                    origin: self.origin,
                });
            }
            _ => {
                if self.origin == Origin::Project && nutgram::is_facade(&target) {
                    self.handler_call(method, &args);
                    self.data_call(method, &args, true);
                }
            }
        }
    }

    fn member_call(&mut self, object: &Expression<'a>, sel: &ClassLikeMemberSelector<'a>, list: &ArgumentList<'a>) {
        let Some(method) = php::selector_name(sel) else { return };
        let args = php::call_arguments(list);
        match method {
            "tag" => {
                if let Some(a) = php::find_argument(&args, 0, "key") {
                    self.push_key(KeyKind::Tag, a);
                }
            }
            "tags" => {
                if let Some(els) = php::find_argument(&args, 0, "values").and_then(php::array_elements) {
                    for (k, _) in els {
                        if let Some(k) = k {
                            self.push_key(KeyKind::Tag, k);
                        }
                    }
                }
            }
            _ => {}
        }
        let is_bot = self.looks_like_bot(object);
        self.data_call(method, &args, is_bot);
        if is_bot {
            self.handler_call(method, &args);
        }
    }

    fn data_call(&mut self, method: &str, args: &[(Option<&'a str>, &Expression<'a>)], is_bot: bool) {
        let kind = match method {
            "setGlobalData" => Some(KeyKind::GlobalData),
            "setUserData" => Some(KeyKind::UserData),
            "set" if is_bot => Some(KeyKind::UpdateData),
            _ => None,
        };
        if let Some(kind) = kind {
            if let Some(a) = php::find_argument(args, 0, "key") {
                self.push_key(kind, a);
            }
        }
    }

    fn handler_call(&mut self, method: &str, args: &[(Option<&'a str>, &Expression<'a>)]) {
        if !nutgram::is_pattern_handler(method) {
            return;
        }
        let Some((_, pattern_expr)) = args.first() else { return };
        let Some(pattern) = php::string_value(pattern_expr) else { return };
        if nutgram::pattern_params(&pattern).is_empty() {
            return;
        }
        let Some(callable) = php::find_argument(args, 1, "callable") else { return };
        let target = if let Some(cls) = php::class_constant_class(callable) {
            Some((self.p.resolve_ident(cls), "__invoke".to_string()))
        } else if let Some(s) = php::string_value(callable) {
            Some((s.replace("\\\\", "\\").trim_start_matches('\\').to_string(), "__invoke".to_string()))
        } else if let Some(els) = php::array_elements(callable) {
            if els.len() == 2 {
                let cls = php::class_constant_class(els[0].1).map(|c| self.p.resolve_ident(c));
                let m = php::string_value(els[1].1);
                cls.zip(m)
            } else {
                None
            }
        } else {
            None
        };
        if let Some((class, method)) = target {
            self.out.commands.push(CommandReg {
                pattern,
                class,
                method,
                uri: self.uri.clone(),
                range: self.range(*pattern_expr),
            });
        }
    }

    fn push_key(&mut self, kind: KeyKind, expr: &Expression<'a>) {
        if let Some(key) = php::string_value(expr) {
            if key.is_empty() {
                return;
            }
            self.out.keys.push(KeyDecl {
                kind,
                key,
                uri: self.uri.clone(),
                range: self.range(expr),
            });
        }
    }

    /// Heuristic used at index time to recognise a Nutgram instance.
    fn looks_like_bot(&self, object: &Expression<'a>) -> bool {
        match object {
            Expression::Variable(Variable::Direct(v)) => {
                let name = bytes(v.name).trim_start_matches('$');
                if name == "bot" {
                    return true;
                }
                for (params, is_arrow) in self.scopes.iter().rev() {
                    if let Some(p) = params.iter().find(|p| p.name == name) {
                        return p.class.as_deref().map(nutgram::is_nutgram_class).unwrap_or(false);
                    }
                    if !is_arrow {
                        break;
                    }
                }
                false
            }
            Expression::Access(Access::Property(pa)) => php::selector_name(&pa.property) == Some("bot"),
            Expression::Access(Access::NullSafeProperty(pa)) => php::selector_name(&pa.property) == Some("bot"),
            Expression::Call(Call::Function(f)) => match f.function {
                Expression::Identifier(id) => matches!(bytes(id.value()).trim_start_matches('\\'), "bot"),
                _ => false,
            },
            _ => false,
        }
    }
}

/// Extracts the type of a docblock tag (`@return Foo`, `@var Foo $x`).
pub fn doc_tag_type(doc: &str, tag: &str) -> Option<String> {
    for line in doc.lines() {
        let line = line.trim().trim_start_matches("/**").trim_start_matches('*').trim();
        if let Some(rest) = line.strip_prefix(tag) {
            if !rest.starts_with(char::is_whitespace) {
                continue;
            }
            return rest.split_whitespace().next().map(|s| s.to_string());
        }
    }
    None
}

/// First paragraph of a docblock, cleaned of `*` and tags.
pub fn doc_summary(doc: &str) -> String {
    let mut out = Vec::new();
    for line in doc.lines() {
        let line = line
            .trim()
            .trim_start_matches("/**")
            .trim_end_matches("*/")
            .trim_start_matches('*')
            .trim();
        if line.starts_with('@') {
            break;
        }
        out.push(line.to_string());
    }
    let joined = out.join("\n");
    joined.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idx(src: &str) -> FileIndex {
        index_file(&"file:///t.php".parse::<Uri>().unwrap(), src, Origin::Project)
    }

    #[test]
    fn extracts_macros_and_mixins() {
        let f = idx(r#"<?php
use SergiX44\Nutgram\Telegram\Types\Message\Message;
use SergiX44\Nutgram\Handlers\Handler;
Message::macro('hello', function (string $who = 'world'): string { return $who; });
Handler::mixin(new \App\HandlerMixin());
"#);
        assert_eq!(f.macros.len(), 1);
        assert_eq!(f.macros[0].target, "SergiX44\\Nutgram\\Telegram\\Types\\Message\\Message");
        assert_eq!(f.macros[0].signature(), "hello(string $who = 'world'): string");
        assert_eq!(f.mixins[0].mixin_class, "App\\HandlerMixin");
    }

    #[test]
    fn extracts_keys_and_commands() {
        let f = idx(r#"<?php
$bot->onCommand('start {name}', StartCommand::class)->tag('admin')->tags(['a' => 1, 'b' => 2]);
$bot->onCommand('help {topic}', [HelpController::class, 'show']);
$bot->setGlobalData('g1', 1);
$bot->setUserData('u1', 1);
$bot->set('d1', 1);
$cache->set('nope', 1);
"#);
        let mut tags: Vec<_> = f.keys.iter().filter(|k| k.kind == KeyKind::Tag).map(|k| k.key.as_str()).collect();
        tags.sort();
        assert_eq!(tags, vec!["a", "admin", "b"]);
        assert!(f.keys.iter().any(|k| k.kind == KeyKind::GlobalData && k.key == "g1"));
        assert!(f.keys.iter().any(|k| k.kind == KeyKind::UserData && k.key == "u1"));
        assert!(f.keys.iter().any(|k| k.kind == KeyKind::UpdateData && k.key == "d1"));
        assert!(!f.keys.iter().any(|k| k.key == "nope"));
        assert_eq!(f.commands.len(), 2);
        assert_eq!(f.commands[0].class, "StartCommand");
        assert_eq!(f.commands[0].method, "__invoke");
        assert_eq!(f.commands[1].method, "show");
    }

    #[test]
    fn extracts_classes() {
        let f = idx(r#"<?php
namespace App;
use SergiX44\Nutgram\Conversations\Conversation;
class MyConv extends Conversation {
    use Helpers;
    protected ?string $step = 'first';
    public function __construct(private Nutgram $bot) {}
    /** @return static */
    public function first(Nutgram $bot) { return $this; }
    public function second(): ?\Foo\Bar {}
}
class Mixin { public function hi() { return fn (int $a): int => $a; } }
"#);
        let c = &f.classes[0];
        assert_eq!(c.fqcn, "App\\MyConv");
        assert_eq!(c.parent.as_deref(), Some("SergiX44\\Nutgram\\Conversations\\Conversation"));
        assert_eq!(c.traits, vec!["App\\Helpers"]);
        assert_eq!(c.property("step").unwrap().default_string.as_deref(), Some("first"));
        assert!(c.property("bot").is_some());
        assert_eq!(c.method("first").unwrap().return_class.as_deref(), Some("static"));
        assert_eq!(c.method("second").unwrap().return_class.as_deref(), Some("Foo\\Bar"));
        let m = f.classes[1].method("hi").unwrap();
        assert_eq!(m.returned_closure.as_ref().unwrap().params[0].name, "a");
    }
}
