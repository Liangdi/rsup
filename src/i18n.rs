//! The languages the interface speaks, and the one it is speaking now.
//!
//! Every word the interface shows is a key into `locales/`: the files there are read at compile
//! time and embedded in the binary, so another language is added by adding a file.
//!
//! ```ignore
//! Label::new(tr!("nav.overview"));
//! Notification::warning(tr!("notice.cancelled", subject = job.subject));
//! ```

use std::{
    env, fs,
    path::PathBuf,
    sync::{
        OnceLock, RwLock,
        atomic::{AtomicUsize, Ordering},
    },
};

use anycms_i18n::{I18n, I18nBuilder, embed_locales};

/// The language rsup is written in: what every other translation falls back to, and what the
/// interface opens in until another language is chosen.
pub const ZH_CN: &str = "zh-CN";

/// The other language the interface is translated into.
pub const EN: &str = "en";

/// The languages the interface is translated into, in the order a switch lists them: the tag the
/// translations are kept under, and the name the language calls itself.
pub const LANGUAGES: [(&str, &str); 2] = [(ZH_CN, "中文"), (EN, "English")];

/// The language in use, as an index into [`LANGUAGES`].
static CURRENT: AtomicUsize = AtomicUsize::new(0);

/// The language last written, kept apart from [`CURRENT`] so that the file is only written when
/// the language actually changes.
static SAVED: RwLock<usize> = RwLock::new(0);

/// Reads the language the last run left the interface in, and makes it the one in use.
///
/// Called once at start-up, before the window opens. A language that is not one of [`LANGUAGES`],
/// or a file that cannot be read, leaves the interface in [`ZH_CN`].
pub fn init() {
    let saved = file()
        .and_then(|file| fs::read_to_string(file).ok())
        .and_then(|tag| position(tag.trim()));
    if let Some(position) = saved {
        CURRENT.store(position, Ordering::Relaxed);
        if let Ok(mut saved) = SAVED.write() {
            *saved = position;
        }
    }
    // The `t!` macro of the crate reads the global instance; ours reads the language kept here,
    // so that switching takes effect at once rather than at the next start.
    _ = anycms_i18n::set_global(table().clone());
}

/// The tag of the language in use, e.g. `"en"`.
pub fn now() -> &'static str {
    LANGUAGES[CURRENT.load(Ordering::Relaxed)].0
}

/// Whether the interface is in the language `tag`.
pub fn is(tag: &str) -> bool {
    now() == tag
}

/// Switches the interface to the language `tag`, and remembers it for the next run.
///
/// A tag that is not one of [`LANGUAGES`] changes nothing.
pub fn set(tag: &str) {
    let Some(position) = position(tag) else {
        return;
    };
    CURRENT.store(position, Ordering::Relaxed);
    let changed = match SAVED.write() {
        Ok(mut saved) => {
            let changed = *saved != position;
            *saved = position;
            changed
        }
        Err(_) => true,
    };
    if changed {
        save(LANGUAGES[position].0);
    }
}

/// The text the key `key` stands for in the language in use.
///
/// A key with no translation is shown as it is, so that a missing word is visible rather than
/// silently blank.
pub fn tr(key: &str) -> String {
    table().t_with_locale(key, now())
}

/// The text the key `key` stands for, with its `%{name}` placeholders filled in.
pub fn with(key: &str, args: &[(&str, &str)]) -> String {
    table().t_with_args(key, now(), args)
}

/// The position of the language `tag` in [`LANGUAGES`].
fn position(tag: &str) -> Option<usize> {
    LANGUAGES.iter().position(|(known, _)| *known == tag)
}

/// Where the chosen language is remembered: beside the projects opened before, under the home
/// directory.
fn file() -> Option<PathBuf> {
    env::home_dir().map(|home| home.join(".rsup").join("language"))
}

/// Writes the language where the next run looks for it. A language that cannot be written only
/// costs the next run its memory of it, so nothing is reported.
fn save(tag: &str) {
    let Some(file) = file() else {
        return;
    };
    if let Some(directory) = file.parent() {
        _ = fs::create_dir_all(directory);
    }
    _ = fs::write(file, tag);
}

/// The translations the binary carries, read once: they are embedded, so this cannot fail for
/// any reason a user could run into, and a broken file is a build-time mistake.
fn table() -> &'static I18n {
    static TABLE: OnceLock<I18n> = OnceLock::new();
    TABLE.get_or_init(|| {
        I18nBuilder::new()
            .default_locale(ZH_CN)
            .fallback_locale(ZH_CN)
            .embedded_translations(embed_locales!("locales"))
            .expect("the translations in locales/ do not parse")
            .build()
            .expect("the translations in locales/ name no language")
    })
}

/// A line of text in the language in use.
///
/// `tr!("nav.overview")`, or with placeholders, `tr!("notice.cancelled", subject = task)`.
#[macro_export]
macro_rules! tr {
    ($key:expr) => {
        $crate::i18n::tr($key)
    };
    ($key:expr, $($name:ident = $value:expr),+ $(,)?) => {{
        let args: ::std::vec::Vec<(&str, ::std::string::String)> =
            ::std::vec![$((stringify!($name), ($value).to_string())),+];
        let borrowed: ::std::vec::Vec<(&str, &str)> =
            args.iter().map(|(name, value)| (*name, value.as_str())).collect();
        $crate::i18n::with($key, &borrowed)
    }};
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    /// A language that leaves a word out shows the key instead of the word, and nobody would
    /// notice until they switched: every key the one language has, the other has too.
    #[test]
    fn every_language_says_the_same_things() {
        let backend = table().backend();
        let keys =
            |locale: &str| -> BTreeSet<String> { backend.dump(locale).into_keys().collect() };
        let chinese = keys(ZH_CN);
        let english = keys(EN);
        assert!(
            chinese.difference(&english).next().is_none(),
            "missing from en: {:?}",
            chinese.difference(&english).collect::<Vec<_>>()
        );
        assert!(
            english.difference(&chinese).next().is_none(),
            "not in zh-CN: {:?}",
            english.difference(&chinese).collect::<Vec<_>>()
        );
    }

    /// The interface opens in the language it is written in.
    #[test]
    fn the_interface_is_written_in_chinese() {
        assert_eq!(table().default_locale(), ZH_CN);
        assert_eq!(position(ZH_CN), Some(0));
        assert_eq!(position("en"), Some(1));
        assert_eq!(position("fr"), None);
    }

    /// A placeholder the code fills in has to be in both languages, or the sentence is left with a
    /// hole in it in one of them.
    #[test]
    fn every_language_fills_in_the_same_placeholders() {
        let backend = table().backend();
        let placeholders = |text: &str| -> BTreeSet<String> {
            text.match_indices("%{")
                .filter_map(|(start, _)| {
                    let rest = &text[start + 2..];
                    rest.find('}').map(|end| rest[..end].to_string())
                })
                .collect()
        };
        let chinese = backend.dump(ZH_CN);
        let english = backend.dump(EN);
        for (key, text) in &chinese {
            let other = english.get(key).map_or("", String::as_str);
            assert_eq!(
                placeholders(text),
                placeholders(other),
                "{key} fills in different values in the two languages"
            );
        }
    }

    #[test]
    fn a_placeholder_is_filled_in() {
        assert_eq!(
            with(
                "state.cancelled.subject",
                &[("subject", "更新"), ("worked", "1"), ("undone", "2")]
            ),
            "更新（已完成 1 个，未完成 2 个）"
        );
    }
}
