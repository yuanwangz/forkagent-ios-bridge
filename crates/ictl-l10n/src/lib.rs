//! Language of the text that people and agents see: tool descriptions and results, CLI output,
//! `status` / `doctor`, logs and notifications.
//!
//! Every message is written in place as a pair, `tr!("中文", "English")`, so both versions stay next to
//! each other and can be reviewed together; there is no separate catalog to keep in sync.
//! `trf!` is the `format!` counterpart (same placeholders in both literals).
//!
//! The language is read once from `IPHONE_CONTROL_LANG` (`en`/`english`/`en_US…` → English,
//! `zh`/`chinese`/`zh_CN…` → Chinese). When unset or unrecognised, it follows the system locale
//! (`LC_ALL`, `LC_MESSAGES`, `LANG`, plus `LANGUAGE` when `LANG` is neither `C` nor `POSIX`):
//! Chinese (`zh*`) uses Simplified Chinese, and anything else (including unset / `C` / `POSIX`)
//! defaults to English.
//!
//! The client decides: the MCP server and the CLI send their language with every request, and the daemon
//! answers that request in it ([`scope`]). Requests from older clients carry no language and get Chinese.
//! The daemon's own setting applies to what it writes by itself, the event log, log lines and notifications,
//! even while it handles a request in another language: write those with [`log_tr!`] / [`log_trf!`]
//! (or inside [`in_own_lang`]), so the journal and the notifications stay in one language.

use std::cell::Cell;
use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Zh,
    En,
}

/// 0 = not decided yet, 1 = Chinese, 2 = English
static LANG: AtomicU8 = AtomicU8::new(0);

/// Environment variable that selects the language
pub const ENV: &str = "IPHONE_CONTROL_LANG";

/// Parse a language name; `None` for anything unrecognised
pub fn parse(value: &str) -> Option<Lang> {
    let v = value.trim().to_ascii_lowercase();
    let v = v.split(['_', '-', '.', '@']).next().unwrap_or_default();
    match v {
        "en" | "english" => Some(Lang::En),
        "zh" | "chinese" | "cn" => Some(Lang::Zh),
        _ => None,
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|s| !s.trim().is_empty())
}

fn is_posix_c(locale: &str) -> bool {
    let base = locale.trim().split(['.', '@']).next().unwrap_or_default();
    base.eq_ignore_ascii_case("C") || base.eq_ignore_ascii_case("POSIX")
}

/// Resolve the process language from `IPHONE_CONTROL_LANG` and POSIX/GNU locale variables.
fn resolve_with(mut get: impl FnMut(&str) -> Option<String>) -> Lang {
    if let Some(l) = non_empty(get(ENV)).and_then(|v| parse(&v)) {
        return l;
    }
    // POSIX precedence: LC_ALL overrides LC_MESSAGES and LANG (and GNU LANGUAGE).
    if let Some(v) = non_empty(get("LC_ALL")).or_else(|| non_empty(get("LC_MESSAGES"))) {
        return match parse(&v) {
            Some(Lang::Zh) => Lang::Zh,
            _ => Lang::En,
        };
    }
    let Some(lang) = non_empty(get("LANG")) else {
        return Lang::En;
    };
    if is_posix_c(&lang) {
        return Lang::En;
    }
    // GNU gettext preference list (e.g. Ubuntu desktops with LANG=en_US.UTF-8 and LANGUAGE=zh_CN:zh).
    if let Some(list) = non_empty(get("LANGUAGE"))
        && let Some(l) = list.split(':').find_map(parse)
    {
        return l;
    }
    match parse(&lang) {
        Some(Lang::Zh) => Lang::Zh,
        _ => Lang::En,
    }
}

thread_local! {
    /// Per-thread override for [`with_lang`]: 0 = none
    static OVERRIDE: Cell<u8> = const { Cell::new(0) };
}

fn decode(v: u8) -> Option<Lang> {
    match v {
        1 => Some(Lang::Zh),
        2 => Some(Lang::En),
        _ => None,
    }
}

fn encode(l: Lang) -> u8 {
    if l == Lang::En { 2 } else { 1 }
}

tokio::task_local! {
    /// Language of the request being handled (see [`scope`])
    static TASK_LANG: Lang;
}

/// Run `f` (one request) in language `l`: every text it produces, across `.await`s, uses `l`.
/// Work moved to another thread (`spawn_blocking`) has to take [`lang`] along and use [`with_lang`]
pub async fn scope<F: std::future::Future>(l: Lang, f: F) -> F::Output {
    TASK_LANG.scope(l, f).await
}

/// The current language: a [`with_lang`] override, else the request's ([`scope`]), else the process
/// setting (decided on first use)
pub fn lang() -> Lang {
    if let Some(l) = decode(OVERRIDE.with(Cell::get)) {
        return l;
    }
    if let Ok(l) = TASK_LANG.try_with(|l| *l) {
        return l;
    }
    own_lang()
}

/// The process's own setting (`IPHONE_CONTROL_LANG`, or the system locale when unset, decided on first use),
/// ignoring a request's language ([`scope`]) and [`with_lang`]
pub fn own_lang() -> Lang {
    match LANG.load(Ordering::Relaxed) {
        1 => Lang::Zh,
        2 => Lang::En,
        _ => {
            let l = resolve_with(|k| std::env::var(k).ok());
            set(l);
            l
        }
    }
}

/// Run `f` in the process's own language: for text the daemon writes by itself (event log, notifications)
/// while it handles a request that may be in another language
pub fn in_own_lang<T>(f: impl FnOnce() -> T) -> T {
    with_lang(own_lang(), f)
}

/// Override the language for this process
pub fn set(l: Lang) {
    LANG.store(encode(l), Ordering::Relaxed);
}

/// Run `f` with the language set to `l` on this thread only (tests run in parallel and must not
/// change each other's language). The previous value comes back even if `f` panics: blocking-pool threads
/// are reused, and a leftover override would change the language of whatever runs there next
pub fn with_lang<T>(l: Lang, f: impl FnOnce() -> T) -> T {
    struct Restore(u8);
    impl Drop for Restore {
        fn drop(&mut self) {
            OVERRIDE.with(|o| o.set(self.0));
        }
    }
    let _restore = Restore(OVERRIDE.with(|o| o.replace(encode(l))));
    f()
}

pub fn is_en() -> bool {
    lang() == Lang::En
}

impl Lang {
    /// Short name on the wire: `zh` / `en`
    pub fn code(self) -> &'static str {
        match self {
            Lang::Zh => "zh",
            Lang::En => "en",
        }
    }
}

/// Pick the Chinese or English version of a fixed text: `tr!("设备未连接", "Device not connected")`
#[macro_export]
macro_rules! tr {
    ($zh:literal, $en:literal $(,)?) => {
        if $crate::is_en() { $en } else { $zh }
    };
}

/// `format!` in the current language: `trf!("第 {n} 步", "step {n}")`, extra arguments as in `format!`
#[macro_export]
macro_rules! trf {
    ($zh:literal, $en:literal $(, $arg:expr)* $(,)?) => {
        if $crate::is_en() { format!($en $(, $arg)*) } else { format!($zh $(, $arg)*) }
    };
}

/// [`tr!`] for log lines and the event log: always the process's own language ([`own_lang`]), not the
/// language of the request being handled
#[macro_export]
macro_rules! log_tr {
    ($zh:literal, $en:literal $(,)?) => {
        if $crate::own_lang() == $crate::Lang::En { $en } else { $zh }
    };
}

/// [`trf!`] for log lines and the event log (see [`log_tr!`])
#[macro_export]
macro_rules! log_trf {
    ($zh:literal, $en:literal $(, $arg:expr)* $(,)?) => {
        // args that render through tr! (errors) follow the log's language too, not the request's
        $crate::in_own_lang(|| {
            if $crate::own_lang() == $crate::Lang::En { format!($en $(, $arg)*) } else { format!($zh $(, $arg)*) }
        })
    };
}

/// A text in both languages, put into one when shown ([`std::fmt::Display`]: the language current then), not when
/// made. For what a low-level error says: made while a request in one language is handled, it may be shown in another
/// (the daemon's log, in its own language: [`log_trf!`]), where a text fixed in the request's language came out mixed
/// («超时：read device info (15 s)»). Made with [`text!`] / [`textf!`]; a plain `String` or `&str` (an error from
/// elsewhere, a name) is the same in both
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Text {
    zh: std::borrow::Cow<'static, str>,
    en: std::borrow::Cow<'static, str>,
}

impl Text {
    pub const fn pair(zh: &'static str, en: &'static str) -> Self {
        Self { zh: std::borrow::Cow::Borrowed(zh), en: std::borrow::Cow::Borrowed(en) }
    }

    pub fn owned(zh: String, en: String) -> Self {
        Self { zh: zh.into(), en: en.into() }
    }

    /// Render a [`std::fmt::Display`] whose output follows [`lang`] (such as an error enum) in both languages
    pub fn of(d: &impl std::fmt::Display) -> Self {
        Self::owned(with_lang(Lang::Zh, || d.to_string()), with_lang(Lang::En, || d.to_string()))
    }

    /// In language `l`
    pub fn get(&self, l: Lang) -> &str {
        match l {
            Lang::Zh => &self.zh,
            Lang::En => &self.en,
        }
    }

    /// This text, then a time limit: «建隧道（30 秒）» / «open the tunnel (30 s)»
    pub fn with_secs(&self, secs: u64) -> Self {
        Self::owned(format!("{}（{secs} 秒）", self.zh), format!("{} ({secs} s)", self.en))
    }
}

impl std::fmt::Display for Text {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.get(lang()))
    }
}

impl std::error::Error for Text {}

impl From<String> for Text {
    fn from(s: String) -> Self {
        Self { zh: s.clone().into(), en: s.into() }
    }
}

impl From<&'static str> for Text {
    fn from(s: &'static str) -> Self {
        Self::pair(s, s)
    }
}

/// A [`Text`] of fixed words: `text!("设备未连接", "Device not connected")`
#[macro_export]
macro_rules! text {
    ($zh:literal, $en:literal $(,)?) => {
        $crate::Text::pair($zh, $en)
    };
}

/// A [`Text`] formatted in each language, as [`trf!`] does in one: the arguments are formatted in that language too
/// (an error among them comes out in it), so they are evaluated once for each
#[macro_export]
macro_rules! textf {
    ($zh:literal, $en:literal $(, $arg:expr)* $(,)?) => {
        $crate::Text::owned(
            $crate::with_lang($crate::Lang::Zh, || format!($zh $(, $arg)*)),
            $crate::with_lang($crate::Lang::En, || format!($en $(, $arg)*)),
        )
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A text is put into a language when shown, not when made: made while English was current, it still shows in
    /// Chinese where Chinese is current (the daemon's log), arguments formatted in it included
    #[test]
    fn a_text_takes_the_language_it_is_shown_in() {
        let inner = text!("读设备信息", "read device info");
        let made = with_lang(Lang::En, || textf!("超时：{}", "Timed out: {}", inner.with_secs(15)));
        assert_eq!(with_lang(Lang::Zh, || made.to_string()), "超时：读设备信息（15 秒）");
        assert_eq!(with_lang(Lang::En, || made.to_string()), "Timed out: read device info (15 s)");
        let plain: Text = "HID Delete".into();
        assert_eq!(with_lang(Lang::Zh, || plain.to_string()), "HID Delete");
    }

    #[test]
    fn parses_language_names() {
        assert_eq!(parse("en"), Some(Lang::En));
        assert_eq!(parse("en_US.UTF-8"), Some(Lang::En));
        assert_eq!(parse(" English "), Some(Lang::En));
        assert_eq!(parse("zh_CN"), Some(Lang::Zh));
        assert_eq!(parse("zh-Hans"), Some(Lang::Zh));
        assert_eq!(parse("zh@hans"), Some(Lang::Zh));
        assert_eq!(parse("de"), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn resolves_language_from_env_and_system_locale() {
        let resolve = |pairs: &[(&str, &str)]| {
            resolve_with(|k| pairs.iter().find(|(key, _)| *key == k).map(|(_, v)| (*v).to_owned()))
        };
        // Explicit IPHONE_CONTROL_LANG always wins over system locale.
        assert_eq!(resolve(&[(ENV, "zh"), ("LANG", "en_US.UTF-8"), ("LC_ALL", "C")]), Lang::Zh);
        assert_eq!(resolve(&[(ENV, "en"), ("LANG", "zh_CN.UTF-8"), ("LC_ALL", "zh_CN.UTF-8")]), Lang::En);
        // Empty or unrecognised IPHONE_CONTROL_LANG falls through to the system locale.
        assert_eq!(resolve(&[(ENV, ""), ("LANG", "zh_CN.UTF-8")]), Lang::Zh);
        assert_eq!(resolve(&[(ENV, "fr"), ("LANG", "zh_CN.UTF-8")]), Lang::Zh);
        assert_eq!(resolve(&[(ENV, "fr"), ("LANG", "en_US.UTF-8")]), Lang::En);
        // Unset or non-zh locales default to English.
        assert_eq!(resolve(&[]), Lang::En);
        assert_eq!(resolve(&[("LANG", "en_US.UTF-8")]), Lang::En);
        assert_eq!(resolve(&[("LANG", "ja_JP.UTF-8")]), Lang::En);
        assert_eq!(resolve(&[("LANG", "de_DE.UTF-8")]), Lang::En);
        assert_eq!(resolve(&[("LANG", "C")]), Lang::En);
        assert_eq!(resolve(&[("LANG", "C.UTF-8")]), Lang::En);
        assert_eq!(resolve(&[("LANG", "POSIX")]), Lang::En);
        // Chinese locales resolve to Chinese.
        assert_eq!(resolve(&[("LANG", "zh_CN.UTF-8")]), Lang::Zh);
        assert_eq!(resolve(&[("LANG", "zh_TW.UTF-8")]), Lang::Zh);
        assert_eq!(resolve(&[("LANG", "zh_HK.UTF-8")]), Lang::Zh);
        assert_eq!(resolve(&[("LANG", "zh-Hans")]), Lang::Zh);
        // POSIX precedence: LC_ALL > LC_MESSAGES > LANG; empty values are skipped.
        assert_eq!(resolve(&[("LC_ALL", "C"), ("LANG", "zh_CN.UTF-8"), ("LANGUAGE", "zh_CN:zh")]), Lang::En);
        assert_eq!(resolve(&[("LC_ALL", "en_US.UTF-8"), ("LANG", "zh_CN.UTF-8"), ("LANGUAGE", "zh_CN")]), Lang::En);
        assert_eq!(resolve(&[("LC_ALL", "zh_CN.UTF-8"), ("LANG", "en_US.UTF-8")]), Lang::Zh);
        assert_eq!(resolve(&[("LC_ALL", ""), ("LC_MESSAGES", "zh_CN.UTF-8"), ("LANG", "en_US.UTF-8")]), Lang::Zh);
        assert_eq!(resolve(&[("LC_MESSAGES", "en_US.UTF-8"), ("LANG", "zh_CN.UTF-8")]), Lang::En);
        assert_eq!(resolve(&[("LC_ALL", ""), ("LC_MESSAGES", ""), ("LANG", "zh_CN.UTF-8")]), Lang::Zh);
        // GNU LANGUAGE preference list applies when LANG is neither C nor POSIX.
        assert_eq!(resolve(&[("LANG", "en_US.UTF-8"), ("LANGUAGE", "zh_CN:zh:en_US")]), Lang::Zh);
        assert_eq!(resolve(&[("LANG", "zh_CN.UTF-8"), ("LANGUAGE", "en_US:zh_CN")]), Lang::En);
        assert_eq!(resolve(&[("LANG", "en_US.UTF-8"), ("LANGUAGE", "fr:de")]), Lang::En);
        assert_eq!(resolve(&[("LANG", "C.UTF-8"), ("LANGUAGE", "zh_CN:zh")]), Lang::En);
        assert_eq!(resolve(&[("LANG", "POSIX"), ("LANGUAGE", "zh_CN:zh")]), Lang::En);
    }

    #[tokio::test]
    async fn scope_sets_the_language_across_awaits() {
        let inner = scope(Lang::En, async {
            tokio::task::yield_now().await;
            tr!("中", "en")
        })
        .await;
        assert_eq!(inner, "en");
        let inner = scope(Lang::Zh, async { with_lang(Lang::En, || tr!("中", "en")) }).await;
        assert_eq!(inner, "en", "with_lang wins over scope");
    }

    #[test]
    fn with_lang_restores_after_a_panic() {
        let before = lang();
        let other = if before == Lang::En { Lang::Zh } else { Lang::En };
        let r = std::panic::catch_unwind(|| with_lang(other, || panic!("boom")));
        assert!(r.is_err());
        assert_eq!(lang(), before, "the override must not stay on the thread");
    }

    /// Log lines and the event log stay in the process's language while a request in another language is
    /// being handled; tool results follow the request
    #[tokio::test]
    async fn log_texts_ignore_the_request_language() {
        let own = own_lang();
        let other = if own == Lang::En { Lang::Zh } else { Lang::En };
        let (result, log) = scope(other, async { (tr!("中", "en"), log_tr!("中", "en")) }).await;
        assert_eq!(result, if other == Lang::En { "en" } else { "中" });
        assert_eq!(log, if own == Lang::En { "en" } else { "中" });
        let log = scope(other, async { in_own_lang(|| tr!("中", "en")) }).await;
        assert_eq!(log, if own == Lang::En { "en" } else { "中" });
    }

    #[test]
    fn macros_follow_the_language() {
        let n = 3;
        with_lang(Lang::En, || {
            assert_eq!(tr!("设备未连接", "Device not connected"), "Device not connected");
            assert_eq!(trf!("第 {n} 步", "step {n}"), "step 3");
            assert_eq!(trf!("{} 秒", "{} s", 1.5), "1.5 s");
        });
        with_lang(Lang::Zh, || {
            assert_eq!(tr!("设备未连接", "Device not connected"), "设备未连接");
            assert_eq!(trf!("第 {n} 步", "step {n}"), "第 3 步");
        });
    }
}
