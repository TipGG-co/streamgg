//! UI copy from the catalogues in `i18n/<locale>/<namespace>.json` (this crate). Look a message
//! up by `namespace.key.path`:
//!
//! ```ignore
//! t(cx, "common.nav.studio")
//! t_args(cx, "common.header.tipggLiveTips", &[("count", &3)])
//! ```
//!
//! Messages use the ICU subset the catalogues use: `{name}`, `{n, plural, =0 {…} one {…} other {…}}`
//! with `#`, and `{x, select, a {…} other {…}}`. Rich-text tags (`<link>…</link>`) are dropped and
//! their text kept; a screen that needs the parts splits the message itself.

use std::collections::HashMap;
use std::fmt::Display;

use gpui::{App, FontFallbacks, Global, SharedString, Styled};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Locale {
    En,
    Id,
    Ms,
    Fil,
    Vi,
    Th,
    PtBr,
    Es,
    Ja,
    Ko,
    ZhHans,
    ZhHant,
}

impl Locale {
    /// Every catalogue but English, for the tests that check each of them.
    #[cfg(test)]
    pub const TRANSLATED: [Self; 11] = [
        Self::Id,
        Self::Ms,
        Self::Fil,
        Self::Vi,
        Self::Th,
        Self::PtBr,
        Self::Es,
        Self::Ja,
        Self::Ko,
        Self::ZhHans,
        Self::ZhHant,
    ];

    /// The locale of a BCP 47 tag such as `id-ID`: by its language, English for one
    /// without a catalogue.
    pub fn from_tag(tag: &str) -> Self {
        let tag = tag.to_ascii_lowercase();
        let mut parts = tag.split(['-', '_']);
        let language = parts.next().unwrap_or_default();
        match language {
            "id" => Self::Id,
            "ms" => Self::Ms,
            // Some systems still name Filipino by Tagalog's code.
            "fil" | "tl" => Self::Fil,
            "vi" => Self::Vi,
            "th" => Self::Th,
            "pt" => Self::PtBr,
            "es" => Self::Es,
            "ja" => Self::Ja,
            "ko" => Self::Ko,
            // The script when the tag has one (`zh-Hans-HK`), else the region's usual script.
            "zh" => match parts.next() {
                Some("hant" | "tw" | "hk" | "mo") => Self::ZhHant,
                _ => Self::ZhHans,
            },
            _ => Self::En,
        }
    }

    /// The system's language. Settings › General overrides it once the settings are ported.
    pub fn system() -> Self {
        sys_locale::get_locale().map_or(Self::En, |tag| Self::from_tag(&tag))
    }

    fn catalogues(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::En => EN,
            Self::Id => ID,
            Self::Ms => MS,
            Self::Fil => FIL,
            Self::Vi => VI,
            Self::Th => TH,
            Self::PtBr => PT_BR,
            Self::Es => ES,
            Self::Ja => JA,
            Self::Ko => KO,
            Self::ZhHans => ZH_HANS,
            Self::ZhHant => ZH_HANT,
        }
    }
}

macro_rules! catalogues {
    ($locale:literal: $($namespace:literal),*) => {
        &[$(($namespace, include_str!(concat!(
            "../i18n/", $locale, "/", $namespace, ".json"
        )))),*]
    };
}

const EN: &[(&str, &str)] = catalogues!("en": "common", "studio", "goLive", "scenes", "mixer",
    "settings", "clips", "overlays", "tipControl", "firstRun", "tipgg");
const ID: &[(&str, &str)] = catalogues!("id": "common", "studio", "goLive", "scenes", "mixer",
    "settings", "clips", "overlays", "tipControl", "firstRun", "tipgg");
const MS: &[(&str, &str)] = catalogues!("ms": "common", "studio", "goLive", "scenes", "mixer",
    "settings", "clips", "overlays", "tipControl", "firstRun", "tipgg");
const FIL: &[(&str, &str)] = catalogues!("fil": "common", "studio", "goLive", "scenes", "mixer",
    "settings", "clips", "overlays", "tipControl", "firstRun", "tipgg");
const VI: &[(&str, &str)] = catalogues!("vi": "common", "studio", "goLive", "scenes", "mixer",
    "settings", "clips", "overlays", "tipControl", "firstRun", "tipgg");
const TH: &[(&str, &str)] = catalogues!("th": "common", "studio", "goLive", "scenes", "mixer",
    "settings", "clips", "overlays", "tipControl", "firstRun", "tipgg");
const PT_BR: &[(&str, &str)] = catalogues!("pt-BR": "common", "studio", "goLive", "scenes", "mixer",
    "settings", "clips", "overlays", "tipControl", "firstRun", "tipgg");
const ES: &[(&str, &str)] = catalogues!("es": "common", "studio", "goLive", "scenes", "mixer",
    "settings", "clips", "overlays", "tipControl", "firstRun", "tipgg");
const JA: &[(&str, &str)] = catalogues!("ja": "common", "studio", "goLive", "scenes", "mixer",
    "settings", "clips", "overlays", "tipControl", "firstRun", "tipgg");
const KO: &[(&str, &str)] = catalogues!("ko": "common", "studio", "goLive", "scenes", "mixer",
    "settings", "clips", "overlays", "tipControl", "firstRun", "tipgg");
const ZH_HANS: &[(&str, &str)] = catalogues!("zh-Hans": "common", "studio", "goLive", "scenes", "mixer",
    "settings", "clips", "overlays", "tipControl", "firstRun", "tipgg");
const ZH_HANT: &[(&str, &str)] = catalogues!("zh-Hant": "common", "studio", "goLive", "scenes", "mixer",
    "settings", "clips", "overlays", "tipControl", "firstRun", "tipgg");

/// The messages of one locale, by dotted key.
fn load(locale: Locale) -> HashMap<String, String> {
    fn flatten(prefix: String, value: serde_json::Value, out: &mut HashMap<String, String>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, value) in map {
                    flatten(format!("{prefix}.{key}"), value, out);
                }
            }
            serde_json::Value::String(text) => {
                out.insert(prefix, text);
            }
            other => {
                out.insert(prefix, other.to_string());
            }
        }
    }
    let mut out = HashMap::new();
    for (namespace, json) in locale.catalogues() {
        // The catalogues are compiled in; a broken one is a bug that the tests catch.
        let value = serde_json::from_str(json).expect("a catalogue is valid JSON");
        flatten((*namespace).to_owned(), value, &mut out);
    }
    out
}

/// The active locale's messages, with English behind them.
pub struct I18n {
    locale: Locale,
    messages: HashMap<String, String>,
    english: HashMap<String, String>,
}

impl Global for I18n {}

impl I18n {
    pub fn new(locale: Locale) -> Self {
        let english = load(Locale::En);
        let messages = if locale == Locale::En {
            HashMap::new()
        } else {
            load(locale)
        };
        Self {
            locale,
            messages,
            english,
        }
    }

    fn pattern<'a>(&'a self, key: &'a str) -> &'a str {
        match self.messages.get(key).or_else(|| self.english.get(key)) {
            Some(pattern) => pattern,
            None => {
                log::warn!("no message {key}");
                key
            }
        }
    }

    pub fn format(&self, key: &str, args: &[(&str, &dyn Display)]) -> String {
        let mut out = String::new();
        render(self.pattern(key), args, None, self.locale, &mut out);
        out
    }
}

/// Installs the messages of `locale`; call it again when the language setting changes.
pub fn init(locale: Locale, cx: &mut App) {
    cx.set_global(I18n::new(locale));
    cx.refresh_windows();
}

/// The system fonts for the active language's script, tried before the system's own choice: that
/// follows the system's language, so an English system draws Japanese and Traditional Chinese with
/// Simplified Chinese glyphs.
///
/// Set on the frame of each window and on each dialog, which draws outside that frame.
pub fn script_fonts<E: Styled>(mut element: E, cx: &App) -> E {
    let (mac, windows) = match cx.global::<I18n>().locale {
        Locale::Ja => ("Hiragino Sans", "Yu Gothic UI"),
        Locale::Ko => ("Apple SD Gothic Neo", "Malgun Gothic"),
        Locale::ZhHans => ("PingFang SC", "Microsoft YaHei UI"),
        Locale::ZhHant => ("PingFang TC", "Microsoft JhengHei UI"),
        _ => return element,
    };
    let family = if cfg!(windows) { windows } else { mac };
    element.text_style().font_fallbacks = Some(FontFallbacks::from_fonts(vec![family.into()]));
    element
}

/// The message at `key`.
pub fn t(cx: &App, key: &str) -> SharedString {
    t_args(cx, key, &[])
}

/// The message at `key`, with its arguments filled in.
pub fn t_args(cx: &App, key: &str, args: &[(&str, &dyn Display)]) -> SharedString {
    cx.global::<I18n>().format(key, args).into()
}

/// Writes `pattern` to `out`. `count` is the number `#` stands for inside a plural branch.
fn render(
    pattern: &str,
    args: &[(&str, &dyn Display)],
    count: Option<&str>,
    locale: Locale,
    out: &mut String,
) {
    let mut rest = pattern;
    while let Some(c) = rest.chars().next() {
        if c == '{'
            && let Some(end) = closing(rest)
        {
            argument(&rest[1..end], args, count, locale, out);
            rest = &rest[end + 1..];
        } else if c == '#'
            && let Some(count) = count
        {
            out.push_str(count);
            rest = &rest[1..];
        } else if c == '<'
            && let Some(len) = tag(rest)
        {
            rest = &rest[len..];
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
}

/// `{name}`, `{name, plural, …}` or `{name, select, …}`, without its outer braces.
fn argument(
    inner: &str,
    args: &[(&str, &dyn Display)],
    count: Option<&str>,
    locale: Locale,
    out: &mut String,
) {
    let mut parts = inner.splitn(3, ',');
    let name = parts.next().unwrap_or_default().trim();
    let value = args
        .iter()
        .find(|(arg, _)| *arg == name)
        .map(|(_, value)| value.to_string());
    let Some(value) = value else {
        // A missing argument shows as written, so it is seen and fixed.
        out.push('{');
        out.push_str(inner);
        out.push('}');
        return;
    };
    match (parts.next().map(str::trim), parts.next()) {
        (Some("plural"), Some(branches)) => {
            let n: Option<i64> = value.parse().ok();
            let exact = n.map(|n| format!("={n}"));
            // CLDR: English has `one` for 1. The other catalogues write `=1` where 1 reads
            // differently: most of their languages have no `one`, or one that is not just 1.
            let one = n == Some(1) && locale == Locale::En;
            let branch = pick(branches, |selector| {
                Some(selector) == exact.as_deref() || (selector == "one" && one)
            });
            render(branch, args, Some(&value), locale, out);
        }
        (Some("select"), Some(branches)) => {
            render(pick(branches, |s| s == value), args, count, locale, out);
        }
        _ => out.push_str(&value),
    }
}

/// The body of the first branch whose selector `matches`, else of `other`, else nothing.
fn pick(branches: &str, matches: impl Fn(&str) -> bool) -> &str {
    let mut other = "";
    let mut rest = branches;
    loop {
        rest = rest.trim_start();
        let Some(open) = rest.find('{') else {
            return other;
        };
        let selector = rest[..open].trim();
        let Some(end) = closing(&rest[open..]) else {
            return other;
        };
        let body = &rest[open + 1..open + end];
        if matches(selector) {
            return body;
        }
        if selector == "other" {
            other = body;
        }
        rest = &rest[open + end + 1..];
    }
}

/// The index of the `}` that closes the `{` at the start of `text`.
fn closing(text: &str) -> Option<usize> {
    let mut depth = 0;
    for (index, c) in text.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

/// The length of a rich-text tag (`<link>`, `</link>`) at the start of `text`.
fn tag(text: &str) -> Option<usize> {
    let end = text.find('>')?;
    let name = text[1..end].strip_prefix('/').unwrap_or(&text[1..end]);
    (!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric())).then_some(end + 1)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{I18n, Locale, load};

    #[test]
    fn has_the_same_keys_in_every_catalogue() {
        let keys = |locale| load(locale).into_keys().collect::<BTreeSet<_>>();
        for locale in Locale::TRANSLATED {
            assert_eq!(keys(locale), keys(Locale::En), "{locale:?}");
        }
    }

    #[test]
    fn translations_use_the_arguments_english_is_given_and_keep_every_plain_one() {
        /// The names of a message's arguments: `{name}` (plain) and `{name, plural, …}`. A brace
        /// opened at an odd depth is a branch's text (`one {is}`), not an argument.
        fn arguments(message: &str) -> (BTreeSet<&str>, BTreeSet<&str>) {
            let (mut plain, mut all) = (BTreeSet::new(), BTreeSet::new());
            let mut depth = 0;
            for (at, brace) in message.match_indices(['{', '}']) {
                if brace == "}" {
                    depth -= 1;
                    continue;
                }
                depth += 1;
                if depth % 2 == 0 {
                    continue;
                }
                let rest = &message[at + 1..];
                let end = rest
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(rest.len());
                let after = rest[end..].trim_start();
                if end > 0 && after.starts_with(['}', ',']) {
                    all.insert(&rest[..end]);
                    if after.starts_with('}') {
                        plain.insert(&rest[..end]);
                    }
                }
            }
            (plain, all)
        }
        let en = load(Locale::En);
        // A translation may leave out a plural's count, which its language may not inflect, but never a value
        // the reader needs, and it can only use what the code passes for English.
        for locale in Locale::TRANSLATED {
            let translated = load(locale);
            let wrong: Vec<_> = en
                .iter()
                .filter_map(|(key, english)| {
                    let ((plain, all), (_, used)) =
                        (arguments(english), arguments(translated.get(key)?));
                    (!used.is_subset(&all) || !plain.is_subset(&used)).then_some(key)
                })
                .collect();
            assert!(
                wrong.is_empty(),
                "{locale:?}: arguments differ in {wrong:?}"
            );
            // Only English matches `one`: elsewhere the branch would never show.
            let dead: Vec<_> = translated
                .iter()
                .filter_map(|(key, message)| message.contains(" one {").then_some(key))
                .collect();
            assert!(dead.is_empty(), "{locale:?}: `one` in {dead:?}");
        }
    }

    #[test]
    fn formats_arguments_plurals_selects_and_drops_rich_text_tags() {
        let en = I18n::new(Locale::En);
        assert_eq!(en.format("common.nav.studio", &[]), "Studio");
        assert_eq!(
            en.format("common.header.tipggHandle", &[("handle", &"gg")]),
            "TipGG · @gg"
        );
        let tips = |n: i64| en.format("common.header.tipggLiveTips", &[("count", &n)]);
        assert_eq!(
            (tips(1), tips(3)),
            ("TipGG · 1 tip".into(), "TipGG · 3 tips".into())
        );
        assert_eq!(
            en.format("goLive.setup.countdown", &[("seconds", &5)]),
            "Cancel · live in 5"
        );

        let id = I18n::new(Locale::Id);
        // Indonesian has no `one`: 1 takes `other`. `=0` wins over `other`.
        let summary = |widgets: i64| {
            id.format(
                "firstRun.layout.summary",
                &[("layout", &"L"), ("scenes", &"S"), ("widgets", &widgets)],
            )
        };
        assert!(summary(0).contains("tanpa widget TipGG"), "{}", summary(0));
        assert!(
            summary(1).contains("dengan 1 widget TipGG"),
            "{}",
            summary(1)
        );
        // A key Indonesian lacks falls back to English; an unknown key shows itself.
        assert_eq!(id.format("no.such.key", &[]), "no.such.key");
    }

    #[test]
    fn reads_the_language_of_a_locale_tag() {
        assert_eq!(Locale::from_tag("id-ID"), Locale::Id);
        assert_eq!(Locale::from_tag("id"), Locale::Id);
        assert_eq!(Locale::from_tag("ms_MY"), Locale::Ms);
        assert_eq!(Locale::from_tag("fil-PH"), Locale::Fil);
        assert_eq!(Locale::from_tag("tl-PH"), Locale::Fil);
        assert_eq!(Locale::from_tag("vi-VN"), Locale::Vi);
        assert_eq!(Locale::from_tag("th-TH"), Locale::Th);
        assert_eq!(Locale::from_tag("pt-BR"), Locale::PtBr);
        assert_eq!(Locale::from_tag("es-419"), Locale::Es);
        assert_eq!(Locale::from_tag("ja-JP"), Locale::Ja);
        assert_eq!(Locale::from_tag("ko-KR"), Locale::Ko);
        assert_eq!(Locale::from_tag("zh-Hans-HK"), Locale::ZhHans);
        assert_eq!(Locale::from_tag("zh-CN"), Locale::ZhHans);
        assert_eq!(Locale::from_tag("zh-Hant-TW"), Locale::ZhHant);
        assert_eq!(Locale::from_tag("zh_TW"), Locale::ZhHant);
        assert_eq!(Locale::from_tag("en-US"), Locale::En);
        assert_eq!(Locale::from_tag("ind"), Locale::En);
    }
}
