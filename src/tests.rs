//! End to end tests of the language features.

use std::path::{Path, PathBuf};

use mago_allocator::LocalArena;
use tower_lsp_server::ls_types::{CompletionItem, Uri};

use crate::features::Analysis;
use crate::index::{index_file, Origin, Workspace};
use crate::laravel::{builtin_config_keys, LaravelInfo};
use crate::line_index::LineIndex;
use crate::php;

const VENDOR_NUTGRAM: &str = r#"<?php
namespace SergiX44\Nutgram;
use SergiX44\Nutgram\Handlers\Type\InternalCommand;
use SergiX44\Nutgram\Handlers\HandlerGroup;
use SergiX44\Nutgram\Telegram\Types\Message\Message;
use SergiX44\Nutgram\Telegram\Types\Media\File;
class Nutgram {
    use Proxies\GlobalCacheProxy;
    /** Register a command handler. */
    public function onCommand(string $command, $callable): InternalCommand {}
    public function onText(string $pattern, $callable): Handlers\Handler {}
    public function group(callable $closure): HandlerGroup {}
    public function message(): ?Message {}
    public function getFile(string $file_id): ?File {}
    public function run(): void {}
    public function __construct(string $token) {}
    protected function internal(): void {}
}
"#;

const VENDOR_PROXY: &str = r#"<?php
namespace SergiX44\Nutgram\Proxies;
trait GlobalCacheProxy {
    public function getGlobalData($key, $default = null): mixed {}
}
"#;

const VENDOR_HANDLERS: &str = r#"<?php
namespace SergiX44\Nutgram\Handlers;
class Handler { use \Illuminate\Support\Traits\Macroable; public function description($d): static {} }
class HandlerGroup { public function middleware($m): self {} }
"#;

const VENDOR_COMMAND: &str = r#"<?php
namespace SergiX44\Nutgram\Handlers\Type;
use SergiX44\Nutgram\Handlers\Handler;
final class InternalCommand extends Handler {}
"#;

const VENDOR_TYPES: &str = r#"<?php
namespace SergiX44\Nutgram\Telegram\Types\Internal;
abstract class BaseType {}
"#;

const VENDOR_MESSAGE: &str = r#"<?php
namespace SergiX44\Nutgram\Telegram\Types\Message;
use SergiX44\Nutgram\Telegram\Types\Internal\BaseType;
use SergiX44\Nutgram\Telegram\Types\User\User;
class Message extends BaseType { public ?User $from = null; }
"#;

const VENDOR_USER: &str = r#"<?php
namespace SergiX44\Nutgram\Telegram\Types\User;
use SergiX44\Nutgram\Telegram\Types\Internal\BaseType;
class User extends BaseType {}
"#;

const VENDOR_CONVERSATION: &str = r#"<?php
namespace SergiX44\Nutgram\Conversations;
abstract class Conversation { protected ?string $step = 'start'; protected function next(string $step) {} }
abstract class InlineMenu extends Conversation { protected function orNext(?string $s) {} protected function addButtonRow(...$b) {} }
"#;

const LARAVEL_PROVIDER: &str = r#"<?php
namespace Nutgram\Laravel;
use SergiX44\Nutgram\Nutgram;
use SergiX44\Nutgram\Telegram\Types\Media\File;
class NutgramServiceProvider {
    public function register(): void {
        if (config('nutgram.mixins', false)) {
            Nutgram::mixin(new Mixins\NutgramMixin());
            File::mixin(new Mixins\FileMixin());
        }
    }
}
"#;

const LARAVEL_MIXIN: &str = r#"<?php
namespace Nutgram\Laravel\Mixins;
use SergiX44\Nutgram\Telegram\Types\Media\File;
class NutgramMixin {
    public function downloadFileToDisk(): \Closure {
        return function (File $file, string $path, ?string $disk = null, array $clientOpt = []): bool { return true; };
    }
}
class FileMixin {
    public function saveToDisk(): \Closure {
        return function (string $path, ?string $disk = null, array $clientOpt = []): bool { return true; };
    }
}
"#;

const PROJECT_MACROS: &str = r#"<?php
namespace App\Providers;
use SergiX44\Nutgram\Telegram\Types\Internal\BaseType;
use SergiX44\Nutgram\Telegram\Types\Message\Message;
use SergiX44\Nutgram\Handlers\Handler;
use SergiX44\Nutgram\Handlers\HandlerGroup;
BaseType::macro('dump', function (): string { return ''; });
Message::macro('isAdmin', function (int $level = 1): bool { return true; });
Handler::macro('onlyAdmins', function () { return $this; });
HandlerGroup::mixin(new \App\Mixins\GroupMixin());
"#;

const PROJECT_MIXIN: &str = r#"<?php
namespace App\Mixins;
class GroupMixin {
    public function forAdmins() { return function (string $role) { return $this; }; }
    protected function forUsers() { return fn () => $this; }
    private function hidden() {}
}
"#;

const PROJECT_ROUTES: &str = r#"<?php
use SergiX44\Nutgram\Nutgram;
$bot->onCommand('start {name} {age}', App\Commands\StartCommand::class)->tag('admin')->tags(['premium' => true]);
$bot->onCommand('help {topic}', [App\Commands\HelpCommand::class, 'show']);
$bot->setGlobalData('maintenance', true);
$bot->setUserData('language', 'it');
$bot->set('current_user', 1);
"#;

const PROJECT_CONVERSATION: &str = r#"<?php
namespace App\Conversations;
use SergiX44\Nutgram\Conversations\InlineMenu;
use SergiX44\Nutgram\Nutgram;
use SergiX44\Nutgram\Telegram\Types\Keyboard\InlineKeyboardButton;
class ColorMenu extends InlineMenu {
    public function start(Nutgram $bot) {}
    /** Handles the chosen color. */
    public function handleColor(Nutgram $bot) {}
    protected function cancel(Nutgram $bot) {}
    public static function begin() {}
}
"#;

/// Absolute path of the (virtual) project used by the tests.
pub fn fixture_root() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(r"C:\project")
    } else {
        PathBuf::from("/project")
    }
}

/// `root` + a `/` separated relative path, with native separators.
pub fn fixture_path(root: &Path, rel: &str) -> PathBuf {
    rel.split('/').fold(root.to_path_buf(), |p, part| p.join(part))
}

struct Fixture {
    ws: Workspace,
    laravel: LaravelInfo,
    root: PathBuf,
}

fn fixture(laravel_installed: bool, mixins: bool, with_laravel_vendor: bool) -> Fixture {
    let root = crate::tests::fixture_root();
    let mut ws = Workspace::default();
    let mut add = |rel: &str, src: &str| {
        let path = fixture_path(&root, rel);
        let uri = Uri::from_file_path(&path).unwrap();
        ws.update(index_file(&uri, src, crate::server::origin_for(&path)));
    };
    add("vendor/nutgram/nutgram/src/Nutgram.php", VENDOR_NUTGRAM);
    add("vendor/nutgram/nutgram/src/Proxies/GlobalCacheProxy.php", VENDOR_PROXY);
    add("vendor/nutgram/nutgram/src/Handlers/Handler.php", VENDOR_HANDLERS);
    add("vendor/nutgram/nutgram/src/Handlers/Type/InternalCommand.php", VENDOR_COMMAND);
    add("vendor/nutgram/nutgram/src/Telegram/Types/Internal/BaseType.php", VENDOR_TYPES);
    add("vendor/nutgram/nutgram/src/Telegram/Types/Message/Message.php", VENDOR_MESSAGE);
    add("vendor/nutgram/nutgram/src/Telegram/Types/User/User.php", VENDOR_USER);
    add("vendor/nutgram/nutgram/src/Conversations/Conversation.php", VENDOR_CONVERSATION);
    if with_laravel_vendor {
        add("vendor/nutgram/laravel/src/NutgramServiceProvider.php", LARAVEL_PROVIDER);
        add("vendor/nutgram/laravel/src/Mixins/NutgramMixin.php", LARAVEL_MIXIN);
    }
    add("app/Providers/MacroServiceProvider.php", PROJECT_MACROS);
    add("app/Mixins/GroupMixin.php", PROJECT_MIXIN);
    add("routes/telegram.php", PROJECT_ROUTES);
    add("app/Conversations/ColorMenu.php", PROJECT_CONVERSATION);
    let laravel = LaravelInfo {
        installed: laravel_installed,
        mixins,
        routes: laravel_installed,
        config_keys: builtin_config_keys(),
    };
    Fixture { ws, laravel, root }
}

impl Fixture {
    /// Completion at `|` in `src`, the document being stored at `rel`.
    fn complete_at(&mut self, rel: &str, src: &str) -> Vec<CompletionItem> {
        let offset = src.find('|').expect("cursor");
        let text = src.replacen('|', "", 1);
        let path = fixture_path(&self.root, rel);
        let uri = Uri::from_file_path(&path).unwrap();
        self.ws.update(index_file(&uri, &text, Origin::Project));
        let arena = LocalArena::new();
        let parsed = php::parse(&arena, &text);
        let li = LineIndex::new(&text);
        let a = Analysis {
            ws: &self.ws,
            laravel: &self.laravel,
            root: Some(Path::new(&self.root)),
            path: Some(&path),
            uri: &uri,
            text: &text,
            parsed: &parsed,
            line_index: &li,
            snippets: true,
        };
        a.completion(offset)
    }

    fn labels(&mut self, rel: &str, src: &str) -> Vec<String> {
        let mut l: Vec<String> = self.complete_at(rel, src).into_iter().map(|i| i.label).collect();
        l.sort();
        l
    }
}

fn s(v: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = v.iter().map(|x| x.to_string()).collect();
    v.sort();
    v
}

#[test]
fn macros_on_base_types() {
    let mut f = fixture(false, false, false);
    let labels = f.labels("app/a.php", "<?php\nuse SergiX44\\Nutgram\\Nutgram;\nfunction x(Nutgram $bot) { $bot->message()->|");
    assert_eq!(labels, s(&["dump", "isAdmin"]));
    // A sibling type only gets the BaseType macro.
    let labels = f.labels("app/a.php", "<?php\nuse SergiX44\\Nutgram\\Nutgram;\nfunction x(Nutgram $bot) { $bot->message()->from->|");
    assert_eq!(labels, s(&["dump"]));
    // @var annotations
    let labels = f.labels(
        "app/a.php",
        "<?php\nuse SergiX44\\Nutgram\\Telegram\\Types\\Message\\Message;\n/** @var Message $m */\n$m = foo();\n$m->is|",
    );
    assert_eq!(labels, s(&["dump", "isAdmin"]));
}

#[test]
fn macros_on_handlers_and_groups() {
    let mut f = fixture(false, false, false);
    let labels = f.labels("app/a.php", "<?php\n$bot->onCommand('x', fn() => 1)->description('a')->|");
    assert_eq!(labels, s(&["onlyAdmins"]));
    let labels = f.labels("app/a.php", "<?php\n$bot->onText('x', fn() => 1)->|");
    assert_eq!(labels, s(&["onlyAdmins"]));
    let labels = f.labels("app/a.php", "<?php\n$bot->group(function () {})->middleware('x')->|");
    assert_eq!(labels, s(&["forAdmins", "forUsers"]));
    let items = f.complete_at("app/a.php", "<?php\n$bot->group(function () {})->for|");
    let admins = items.iter().find(|i| i.label == "forAdmins").unwrap();
    assert_eq!(admins.detail.as_deref(), Some("forAdmins(string $role)"));
}

#[test]
fn named_parameters_in_closure() {
    let mut f = fixture(false, false, false);
    let labels = f.labels(
        "app/a.php",
        "<?php\n$bot->onCommand('start {name} {age}', function (Nutgram $bot, $|) {});",
    );
    assert_eq!(labels, s(&["$age", "$name"]));
    let labels = f.labels(
        "app/a.php",
        "<?php\n$bot->onCommand('start {name} {age}', fn (Nutgram $bot, string $name, $|) => 1);",
    );
    assert_eq!(labels, s(&["$age"]));
    // Not on the first parameter.
    let labels = f.labels("app/a.php", "<?php\n$bot->onCommand('start {name}', function ($|) {});");
    assert!(labels.is_empty());
}

#[test]
fn named_parameters_in_class_handlers() {
    let mut f = fixture(false, false, false);
    let labels = f.labels(
        "app/Commands/StartCommand.php",
        "<?php\nnamespace App\\Commands;\nclass StartCommand { public function __invoke(Nutgram $bot, $|) {} }",
    );
    assert_eq!(labels, s(&["$age", "$name"]));
    let labels = f.labels(
        "app/Commands/HelpCommand.php",
        "<?php\nnamespace App\\Commands;\nclass HelpCommand { public function show(Nutgram $bot, $t|) {} }",
    );
    assert_eq!(labels, s(&["$topic"]));
}

#[test]
fn tags_and_data_keys() {
    let mut f = fixture(false, false, false);
    assert_eq!(f.labels("app/a.php", "<?php\n$bot->currentHandler()->getTag('|');"), s(&["admin", "premium"]));
    assert_eq!(f.labels("app/a.php", "<?php\n$h->hasTag('|');"), s(&["admin", "premium"]));
    assert_eq!(f.labels("app/a.php", "<?php\n$bot->getGlobalData('|');"), s(&["maintenance"]));
    assert_eq!(f.labels("app/a.php", "<?php\n$bot->getUserData('|');"), s(&["language"]));
    assert_eq!(f.labels("app/a.php", "<?php\n$bot->get('|');"), s(&["current_user"]));
    // `get` on something that is not a bot.
    assert!(f.labels("app/a.php", "<?php\n$cache->get('|');").is_empty());
}

#[test]
fn conversation_steps() {
    let mut f = fixture(false, false, false);
    let header = "<?php\nnamespace App\\Conversations;\nuse SergiX44\\Nutgram\\Conversations\\InlineMenu;\nuse SergiX44\\Nutgram\\Telegram\\Types\\Keyboard\\InlineKeyboardButton;\n";
    let steps = s(&["cancel", "handleColor", "start"]);
    let src = format!("{}class ColorMenu extends InlineMenu {{\n public function start(Nutgram $bot) {{ $this->next('|'); }}\n public function handleColor(Nutgram $bot) {{}}\n protected function cancel(Nutgram $bot) {{}}\n}}", header);
    assert_eq!(f.labels("app/Conversations/ColorMenu.php", &src), steps);
    let src = format!("{}class ColorMenu extends InlineMenu {{\n public function start(Nutgram $bot) {{ $this->step = '|'; }}\n public function handleColor(Nutgram $bot) {{}}\n protected function cancel(Nutgram $bot) {{}}\n}}", header);
    assert_eq!(f.labels("app/Conversations/ColorMenu.php", &src), steps);
    let src = format!("{}class ColorMenu extends InlineMenu {{\n protected ?string $step = '|';\n public function start(Nutgram $bot) {{}}\n public function handleColor(Nutgram $bot) {{}}\n protected function cancel(Nutgram $bot) {{}}\n}}", header);
    assert_eq!(f.labels("app/Conversations/ColorMenu.php", &src), steps);
    let src = format!("{}class ColorMenu extends InlineMenu {{\n public function start(Nutgram $bot) {{ $this->menuText('x')->orNext('|'); }}\n public function handleColor(Nutgram $bot) {{}}\n protected function cancel(Nutgram $bot) {{}}\n}}", header);
    // orNext chained on `$this->menuText(...)`
    assert_eq!(f.labels("app/Conversations/ColorMenu.php", &src), steps);
    let src = format!("{}class ColorMenu extends InlineMenu {{\n public function start(Nutgram $bot) {{ $this->orNext('|'); }}\n public function handleColor(Nutgram $bot) {{}}\n protected function cancel(Nutgram $bot) {{}}\n}}", header);
    assert_eq!(f.labels("app/Conversations/ColorMenu.php", &src), steps);

    // callback_data: only after '@'
    let src = format!("{}class ColorMenu extends InlineMenu {{\n public function start(Nutgram $bot) {{ $this->addButtonRow(InlineKeyboardButton::make('Red', callback_data: 'red@|')); }}\n public function handleColor(Nutgram $bot) {{}}\n protected function cancel(Nutgram $bot) {{}}\n}}", header);
    let items = f.complete_at("app/Conversations/ColorMenu.php", &src);
    let mut labels: Vec<_> = items.iter().map(|i| i.label.clone()).collect();
    labels.sort();
    assert_eq!(labels, steps);
    let src = format!("{}class ColorMenu extends InlineMenu {{\n public function start(Nutgram $bot) {{ $this->addButtonRow(new InlineKeyboardButton('Red', callback_data: 're|')); }}\n public function handleColor(Nutgram $bot) {{}}\n}}", header);
    assert!(f.labels("app/Conversations/ColorMenu.php", &src).is_empty());
    let src = format!("{}class ColorMenu extends InlineMenu {{\n public function start(Nutgram $bot) {{ $this->addButtonRow(new InlineKeyboardButton('Red', null, null, 'red@ha|')); }}\n public function handleColor(Nutgram $bot) {{}}\n}}", header);
    assert_eq!(f.labels("app/Conversations/ColorMenu.php", &src), s(&["handleColor", "start"]));

    // Not a conversation
    let src = "<?php\nclass Foo { public function a() { $this->next('|'); } public function b() {} }";
    assert!(f.labels("app/Foo.php", src).is_empty());
}

#[test]
fn laravel_config() {
    let mut f = fixture(true, false, true);
    let labels = f.labels("config/nutgram.php", "<?php\nreturn [\n 'token' => env('X'),\n 'config' => [\n  '|'\n ],\n];");
    assert!(labels.contains(&"api_url".to_string()));
    assert!(labels.contains(&"polling".to_string()));
    assert!(!labels.contains(&"limit".to_string()));
    let labels = f.labels("config/nutgram.php", "<?php\nreturn [\n 'config' => [\n  'polling' => ['|'],\n ],\n];");
    assert_eq!(labels, s(&["allowed_updates", "limit", "timeout"]));
    // Bare key
    let items = f.complete_at("config/nutgram.php", "<?php\nreturn [\n 'config' => [\n  api|\n ],\n];");
    let item = items.iter().find(|i| i.label == "api_url").unwrap();
    match item.text_edit.as_ref().unwrap() {
        tower_lsp_server::ls_types::CompletionTextEdit::Edit(e) => assert_eq!(e.new_text, "'api_url' => "),
        _ => panic!(),
    }
    // Values are not keys
    assert!(f.labels("config/nutgram.php", "<?php\nreturn [\n 'config' => [\n  'api_url' => '|'\n ],\n];").is_empty());
    // Not installed => nothing
    let mut f = fixture(false, false, false);
    assert!(f.labels("config/nutgram.php", "<?php\nreturn [\n 'config' => [\n  '|'\n ],\n];").is_empty());
}

#[test]
fn laravel_mixins() {
    // Disabled
    let mut f = fixture(true, false, true);
    assert!(!f.labels("app/a.php", "<?php\n$bot->|").contains(&"downloadFileToDisk".to_string()));
    // Enabled, from vendor sources
    let mut f = fixture(true, true, true);
    assert!(f.labels("app/a.php", "<?php\n$bot->|").contains(&"downloadFileToDisk".to_string()));
    let labels = f.labels("app/a.php", "<?php\n$bot->getFile('x')->|");
    assert!(labels.contains(&"saveToDisk".to_string()));
    assert!(labels.contains(&"dump".to_string()));
    // Enabled, builtin fallback
    let mut f = fixture(true, true, false);
    assert!(f.labels("app/a.php", "<?php\n$bot->|").contains(&"downloadFileToDisk".to_string()));
    assert!(f.labels("app/a.php", "<?php\n$bot->getFile('x')->|").contains(&"saveToDisk".to_string()));
}

#[test]
fn laravel_facade() {
    let mut f = fixture(true, false, true);
    let labels = f.labels("app/a.php", "<?php\nuse Nutgram\\Laravel\\Facades\\Telegram;\nTelegram::|");
    assert!(labels.contains(&"onCommand".to_string()));
    assert!(labels.contains(&"getGlobalData".to_string()));
    assert!(!labels.contains(&"internal".to_string()));
    assert!(!labels.contains(&"__construct".to_string()));
    // Chaining from the facade
    let labels = f.labels("app/a.php", "<?php\nuse Nutgram\\Laravel\\Facades\\Telegram;\nTelegram::onCommand('a', fn() => 1)->|");
    assert_eq!(labels, s(&["onlyAdmins"]));
    // Without laravel, no facade
    let mut f = fixture(false, false, false);
    assert!(f.labels("app/a.php", "<?php\nuse Nutgram\\Laravel\\Facades\\Telegram;\nTelegram::|").is_empty());
}

