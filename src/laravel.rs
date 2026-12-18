//! Laravel integration (`nutgram/laravel` package).

use std::path::Path;

use regex::Regex;
use mago_allocator::LocalArena;
use mago_span::HasSpan;
use mago_syntax::cst::*;
use mago_syntax::walker::Walker;

use crate::php;

#[derive(Debug, Clone)]
pub struct ConfigKey {
    /// Path inside the `config` array, e.g. `["polling", "timeout"]`.
    pub path: Vec<String>,
    pub ty: Option<String>,
    pub doc: String,
}

#[derive(Debug, Clone, Default)]
pub struct LaravelInfo {
    /// `nutgram/laravel` is required by the project.
    pub installed: bool,
    /// `'mixins' => true` in config/nutgram.php
    pub mixins: bool,
    /// `'routes' => true` in config/nutgram.php (the package default): handlers
    /// are loaded from routes/telegram.php.
    pub routes: bool,
    /// Keys supported by the `config` entry of config/nutgram.php.
    pub config_keys: Vec<ConfigKey>,
}

impl LaravelInfo {
    pub fn detect(root: &Path) -> LaravelInfo {
        let installed = is_installed(root);
        let config = std::fs::read_to_string(root.join("config").join("nutgram.php")).ok();
        let mixins = installed && config.as_deref().and_then(|c| config_bool(c, "mixins")).unwrap_or(false);
        // Without a published config file the package default (true) applies.
        let routes = installed && config.as_deref().and_then(|c| config_bool(c, "routes")).unwrap_or(true);
        let config_keys = load_config_keys(root);
        LaravelInfo { installed, mixins, routes, config_keys }
    }

    /// Handlers must live in routes/telegram.php.
    pub fn routes_active(&self) -> bool {
        self.installed && self.routes
    }

    pub fn mixins_active(&self) -> bool {
        self.installed && self.mixins
    }
}

pub fn is_installed(root: &Path) -> bool {
    if root.join("vendor").join("nutgram").join("laravel").is_dir() {
        return true;
    }
    let Ok(composer) = std::fs::read_to_string(root.join("composer.json")) else {
        return false;
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&composer) else {
        return false;
    };
    ["require", "require-dev"].iter().any(|section| {
        json.get(section)
            .and_then(|s| s.as_object())
            .map(|o| o.contains_key("nutgram/laravel"))
            .unwrap_or(false)
    })
}

/// `'mixins' => true` (or `env('...', true)`) in the config file.
#[cfg(test)]
pub fn mixins_enabled(config: &str) -> bool {
    config_bool(config, "mixins").unwrap_or(false)
}

/// Value of a boolean entry of the config file: `'key' => true|false` or
/// `'key' => env('NAME', default)`. `None` when the key is missing.
pub fn config_bool(config: &str, key: &str) -> Option<bool> {
    let re = Regex::new(&format!(r#"(?m)^[^/#\n]*['"]{}['"]\s*=>\s*([^\n]+)"#, regex::escape(key))).unwrap();
    let cap = re.captures(config)?;
    let value = cap[1].trim().to_ascii_lowercase();
    if value.starts_with("true") {
        return Some(true);
    }
    if value.starts_with("env(") {
        // env('NAME', default) -> look at the default
        let args = value.split(')').next().unwrap_or("");
        return Some(args.contains("true"));
    }
    Some(false)
}

/// routes/telegram.php of the Laravel project.
pub fn is_routes_file(root: Option<&Path>, path: &Path) -> bool {
    match root {
        Some(r) => path == r.join("routes").join("telegram.php"),
        None => path.ends_with("routes/telegram.php"),
    }
}

pub fn is_config_file(root: Option<&Path>, path: &Path) -> bool {
    match root {
        Some(r) => path == r.join("config").join("nutgram.php"),
        None => path.ends_with("config/nutgram.php"),
    }
}

/// Top level keys of config/nutgram.php.
pub fn top_level_keys() -> Vec<ConfigKey> {
    let k = |name: &str, ty: &str, doc: &str| ConfigKey {
        path: vec![name.to_string()],
        ty: Some(ty.to_string()),
        doc: doc.to_string(),
    };
    vec![
        k("token", "string", "The Telegram Bot API token."),
        k("safe_mode", "bool", "Validate that webhook requests come from the Telegram IP ranges."),
        k("config", "array", "Extra or specific Nutgram configuration options."),
        k("routes", "bool", "Automatically load the handlers from routes/telegram.php."),
        k("mixins", "bool", "Enable the Nutgram mixins (`downloadFileToDisk`, `saveToDisk`)."),
        k("namespace", "string", "Path where the `nutgram:make` commands generate files."),
        k("log_channel", "string", "Log channel used by Nutgram."),
    ]
}

/// Keys of the `config` entry: read from the installed Nutgram
/// `Configuration::fromArray()` when available, built-in list otherwise.
pub fn load_config_keys(root: &Path) -> Vec<ConfigKey> {
    let path = root
        .join("vendor")
        .join("nutgram")
        .join("nutgram")
        .join("src")
        .join("Configuration.php");
    if let Ok(src) = std::fs::read_to_string(path) {
        let keys = config_keys_from_source(&src);
        if !keys.is_empty() {
            return keys;
        }
    }
    builtin_config_keys()
}

pub fn config_keys_from_source(src: &str) -> Vec<ConfigKey> {
    let arena = LocalArena::new();
    let p = php::parse(&arena, src);
    let mut ctx = ConfigCtx { p: &p, ctor_doc: String::new(), ctor_types: Vec::new(), args: Vec::new() };
    ConfigWalker.walk_program(p.program, &mut ctx);

    let mut out: Vec<ConfigKey> = Vec::new();
    for (label, paths) in ctx.args {
        let ty = ctx.ctor_types.iter().find(|(n, _)| *n == label).map(|(_, t)| t.clone());
        let doc = param_doc(&ctx.ctor_doc, &label);
        for path in paths {
            if out.iter().any(|k| k.path == path) {
                continue;
            }
            // Parent entries of nested keys (`polling`).
            if path.len() > 1 && !out.iter().any(|k| k.path == path[..1]) {
                out.push(ConfigKey {
                    path: path[..1].to_vec(),
                    ty: Some("array".to_string()),
                    doc: format!("Options for `{}`.", path[0]),
                });
            }
            out.push(ConfigKey { path, ty: ty.clone(), doc: doc.clone() });
        }
    }
    out
}

struct ConfigCtx<'p, 'a> {
    p: &'p php::Parsed<'a>,
    ctor_doc: String,
    ctor_types: Vec<(String, String)>,
    /// Named arguments of `new self(...)` inside fromArray: (label, key paths).
    args: Vec<(String, Vec<Vec<String>>)>,
}

struct ConfigWalker;

impl<'b, 'a, 'p> Walker<'b, 'a, ConfigCtx<'p, 'a>> for ConfigWalker {
    fn walk_in_method(&self, m: &'b Method<'a>, ctx: &mut ConfigCtx<'p, 'a>) {
        match php::bytes(m.name.value) {
            "__construct" => {
                ctx.ctor_doc = ctx.p.docblock(m).unwrap_or_default();
                for param in m.parameter_list.parameters.iter() {
                    if let Some(h) = &param.hint {
                        ctx.ctor_types.push((
                            php::bytes(param.variable.name).trim_start_matches('$').to_string(),
                            ctx.p.text(h.span()).to_string(),
                        ));
                    }
                }
            }
            "fromArray" => {
                let mut finder = ArgFinder { args: Vec::new() };
                if let MethodBody::Concrete(b) = &m.body {
                    ArgWalker.walk_block(b, &mut finder);
                }
                ctx.args = finder.args;
            }
            _ => {}
        }
    }
}

struct ArgFinder {
    args: Vec<(String, Vec<Vec<String>>)>,
}

struct ArgWalker;

impl<'b, 'a> Walker<'b, 'a, ArgFinder> for ArgWalker {
    fn walk_in_named_argument(&self, arg: &'b NamedArgument<'a>, ctx: &mut ArgFinder) {
        let mut keys = KeyFinder { paths: Vec::new() };
        KeyWalker.walk_expression(arg.value, &mut keys);
        // Drop prefixes of longer paths (`$config['polling']` inside `$config['polling']['limit']`).
        let all = keys.paths.clone();
        let paths: Vec<Vec<String>> = keys
            .paths
            .into_iter()
            .filter(|p| !all.iter().any(|o| o.len() > p.len() && o[..p.len()] == p[..]))
            .collect();
        ctx.args.push((php::bytes(arg.name.value).to_string(), paths));
    }
}

struct KeyFinder {
    paths: Vec<Vec<String>>,
}

struct KeyWalker;

impl<'b, 'a> Walker<'b, 'a, KeyFinder> for KeyWalker {
    fn walk_in_array_access(&self, access: &'b ArrayAccess<'a>, ctx: &mut KeyFinder) {
        if let Some(p) = config_path(access) {
            if !ctx.paths.contains(&p) {
                ctx.paths.push(p);
            }
        }
    }

    fn walk_in_function_call(&self, call: &'b FunctionCall<'a>, ctx: &mut KeyFinder) {
        let Expression::Identifier(id) = call.function else { return };
        if php::bytes(id.value()).trim_start_matches('\\') != "array_key_exists" {
            return;
        }
        let args = php::call_arguments(&call.argument_list);
        if let Some(k) = args.first().and_then(|(_, v)| php::string_value(v)) {
            let p = vec![k];
            if !ctx.paths.contains(&p) {
                ctx.paths.push(p);
            }
        }
    }
}

/// `$config['a']['b']` -> `["a", "b"]`
fn config_path(access: &ArrayAccess) -> Option<Vec<String>> {
    let mut path = vec![php::string_value(access.index)?];
    let mut cur = access.array;
    loop {
        match cur {
            Expression::ArrayAccess(inner) => {
                path.push(php::string_value(inner.index)?);
                cur = inner.array;
            }
            Expression::Variable(Variable::Direct(v)) if php::bytes(v.name) == "$config" => break,
            _ => return None,
        }
    }
    path.reverse();
    Some(path)
}

fn param_doc(doc: &str, name: &str) -> String {
    let needle = format!("${}", name);
    for line in doc.lines() {
        let line = line.trim().trim_start_matches('*').trim();
        if let Some(rest) = line.strip_prefix("@param") {
            let mut parts = rest.trim().splitn(3, char::is_whitespace);
            let _ty = parts.next();
            if parts.next() == Some(needle.as_str()) {
                let d = parts.next().unwrap_or("").trim();
                return clean_inline_tags(d);
            }
        }
    }
    String::new()
}

/// `{@see https://x Label}` -> `[Label](https://x)`
fn clean_inline_tags(s: &str) -> String {
    let re = Regex::new(r"\{@see\s+(\S+)(?:\s+([^}]*))?\}").unwrap();
    re.replace_all(s, |c: &regex::Captures| {
        let url = &c[1];
        match c.get(2) {
            Some(label) if !label.as_str().trim().is_empty() => format!("[{}]({})", label.as_str().trim(), url),
            _ => url.to_string(),
        }
    })
    .to_string()
}

pub fn builtin_config_keys() -> Vec<ConfigKey> {
    let k = |path: &[&str], ty: &str, doc: &str| ConfigKey {
        path: path.iter().map(|s| s.to_string()).collect(),
        ty: Some(ty.to_string()),
        doc: doc.to_string(),
    };
    vec![
        k(&["api_url"], "string", "Useful if you need to change to a local or different API server."),
        k(&["bot_name"], "?string", "Useful when the bot is a group bot and you need to specify the bot name."),
        k(&["test_env"], "bool", "Enable the test environment, useful when working with Web Apps."),
        k(&["is_local"], "bool", "Enable the local mode when used along a self-hosted Telegram Bot API server."),
        k(&["timeout"], "int", "In seconds, define the timeout when sending requests to the Telegram API."),
        k(&["client"], "array", "An array of options for the underlying Guzzle HTTP client."),
        k(&["container"], "?ContainerInterface", "Delegate container to resolve dependencies."),
        k(&["cache"], "CacheInterface|string", "The PSR-16 cache used to store conversations and data."),
        k(&["logger"], "LoggerInterface|string", "The logger used to log debug http requests."),
        k(&["local_path_transformer"], "array|Closure|string|null", "Remap a relative file path when used along is_local."),
        k(&["polling"], "array", "Options for `polling`."),
        k(&["polling", "timeout"], "int", "In seconds, define the timeout when polling updates from the Telegram API."),
        k(&["polling", "allowed_updates"], "array", "Define the allowed updates to be retrieved from the Telegram API."),
        k(&["polling", "limit"], "int", "Define the maximum number of updates to be retrieved from the Telegram API."),
        k(&["enable_http2"], "bool", "Enable HTTP/2 support."),
        k(&["conversation_ttl"], "DateInterval|int|null", "The time-to-live for a conversation in seconds. Set to null to disable the TTL."),
        k(&["extra"], "array", "Extra configuration parameters."),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_mixins() {
        assert!(mixins_enabled("return [\n 'mixins' => true,\n];"));
        assert!(!mixins_enabled("return [\n 'mixins' => false,\n];"));
        assert!(!mixins_enabled("return [\n // 'mixins' => true,\n 'x' => 1];"));
        assert!(mixins_enabled("return [\n 'mixins' => env('NUTGRAM_MIXINS', true),\n];"));
        assert_eq!(config_bool("return [\n 'routes' => false,\n];", "routes"), Some(false));
        assert_eq!(config_bool("return [\n 'mixins' => true,\n];", "routes"), None);
    }

    #[test]
    fn parses_configuration_class() {
        let src = r#"<?php
final class Configuration {
    /**
     * @param string $apiUrl Useful if you need {@see https://x.y the docs}.
     * @param int $pollingTimeout In seconds.
     */
    public function __construct(public string $apiUrl = 'x', public int $pollingTimeout = 1, public $conversationTtl = 1) {}
    public static function fromArray(array $config): self {
        return new self(
            apiUrl: $config['api_url'] ?? 'x',
            pollingTimeout: $config['polling']['timeout'] ?? 1,
            conversationTtl: array_key_exists('conversation_ttl', $config) ? $config['conversation_ttl'] : 1,
        );
    }
}
"#;
        let keys = config_keys_from_source(src);
        let paths: Vec<String> = keys.iter().map(|k| k.path.join(".")).collect();
        assert_eq!(paths, vec!["api_url", "polling", "polling.timeout", "conversation_ttl"]);
        assert_eq!(keys[0].doc, "Useful if you need [the docs](https://x.y).");
        assert_eq!(keys[0].ty.as_deref(), Some("string"));
    }
}
