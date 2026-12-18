//! Knowledge about the Nutgram framework.

pub const NUTGRAM: &str = "SergiX44\\Nutgram\\Nutgram";
pub const FAKE_NUTGRAM: &str = "SergiX44\\Nutgram\\Testing\\FakeNutgram";
pub const BASE_TYPE: &str = "SergiX44\\Nutgram\\Telegram\\Types\\Internal\\BaseType";
pub const TYPES_NS: &str = "SergiX44\\Nutgram\\Telegram\\Types\\";
pub const HANDLER: &str = "SergiX44\\Nutgram\\Handlers\\Handler";
pub const INTERNAL_COMMAND: &str = "SergiX44\\Nutgram\\Handlers\\Type\\InternalCommand";
pub const CONVERSATION: &str = "SergiX44\\Nutgram\\Conversations\\Conversation";
pub const INLINE_MENU: &str = "SergiX44\\Nutgram\\Conversations\\InlineMenu";
pub const INLINE_KEYBOARD_BUTTON: &str =
    "SergiX44\\Nutgram\\Telegram\\Types\\Keyboard\\InlineKeyboardButton";
pub const FILE: &str = "SergiX44\\Nutgram\\Telegram\\Types\\Media\\File";
pub const LARAVEL_FACADE: &str = "Nutgram\\Laravel\\Facades\\Telegram";

/// Parents of well known framework classes, used when the vendor sources
/// are not available.
pub fn known_parent(fqcn: &str) -> Option<&'static str> {
    let f = fqcn.trim_start_matches('\\');
    if f.eq_ignore_ascii_case(INTERNAL_COMMAND) {
        return Some(HANDLER);
    }
    if f.eq_ignore_ascii_case(INLINE_MENU) {
        return Some(CONVERSATION);
    }
    if f.eq_ignore_ascii_case(FAKE_NUTGRAM) {
        return Some(NUTGRAM);
    }
    if f.starts_with(TYPES_NS) && !f.eq_ignore_ascii_case(BASE_TYPE) {
        return Some(BASE_TYPE);
    }
    None
}

/// Classes of the framework: their methods are never conversation steps.
pub fn is_framework_class(fqcn: &str) -> bool {
    fqcn.starts_with("SergiX44\\Nutgram\\")
}

pub fn is_nutgram_class(fqcn: &str) -> bool {
    let f = fqcn.trim_start_matches('\\');
    f.eq_ignore_ascii_case(NUTGRAM) || f.eq_ignore_ascii_case(FAKE_NUTGRAM) || f == "Nutgram"
}

/// The Laravel facade (`Telegram::...`), imported or through the global alias.
pub fn is_facade(fqcn: &str) -> bool {
    let f = fqcn.trim_start_matches('\\');
    f.eq_ignore_ascii_case(LARAVEL_FACADE) || f.eq_ignore_ascii_case("Telegram")
}

/// Handlers whose first argument is a pattern that can contain `{named}`
/// parameters.
pub fn is_pattern_handler(method: &str) -> bool {
    matches!(
        method,
        "onCommand"
            | "onText"
            | "onCallbackQueryData"
            | "onInlineQueryText"
            | "onChosenInlineResultQuery"
            | "onChosenInlineResultId"
            | "onPreCheckoutQueryPayload"
            | "onSuccessfulPaymentPayload"
            | "onRefundedPaymentPayload"
            | "onPaidMediaPurchasedPayload"
            | "onChatJoinRequestQuery"
            | "onBotSubscriptionUpdatedPayload"
            | "onWidgetQueryData"
            | "onSharedWidgetQueryData"
            | "onApiError"
    )
}

/// Methods that register handlers on a bot instance: calling them after
/// `run()` has no effect.
pub fn is_handler_registration(method: &str) -> bool {
    if method.len() > 2 && method.starts_with("on") && method[2..].starts_with(|c: char| c.is_ascii_uppercase()) {
        return true;
    }
    matches!(
        method,
        "group"
            | "middleware"
            | "middlewares"
            | "fallback"
            | "fallbackOn"
            | "registerCommand"
            | "beforeApiRequest"
            | "afterApiRequest"
    )
}

/// Named parameters of a handler pattern: `start {name} {age}`.
pub fn pattern_params(pattern: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = pattern.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            let start = i + 1;
            let mut j = start;
            while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
                j += 1;
            }
            if j < bytes.len()
                && bytes[j] == b'}'
                && j > start
                && bytes[start].is_ascii_alphabetic()
            {
                let name = &pattern[start..j];
                if !out.iter().any(|n| n == name) {
                    out.push(name.to_string());
                }
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn params() {
        assert_eq!(pattern_params("start {name} {age}"), vec!["name", "age"]);
        assert_eq!(pattern_params("x {1} {1,2} {_a} {first_name} {n1}"), vec!["first_name", "n1"]);
    }

    #[test]
    fn registrations() {
        assert!(is_handler_registration("onCommand"));
        assert!(is_handler_registration("group"));
        assert!(!is_handler_registration("one"));
        assert!(!is_handler_registration("run"));
    }
}
