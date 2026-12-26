//! The process locale is the default for background work. Requests on the
//! shared daemon socket may come from different CLI and MCP environments.
use std::{env, future::Future, sync::LazyLock};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Language {
    #[default]
    English,
    SimplifiedChinese,
}

impl Language {
    fn parse(value: &str) -> Self {
        let primary = value
            .trim()
            .split(['-', '_', '.', '@'])
            .next()
            .unwrap_or_default();
        if primary.eq_ignore_ascii_case("zh") {
            Self::SimplifiedChinese
        } else {
            Self::English
        }
    }

    fn preferred(get: impl Fn(&str) -> Option<String>) -> Self {
        ["MUSELINK_LANG", "LC_ALL", "LC_MESSAGES", "LANG"]
            .into_iter()
            .filter_map(get)
            .find(|v| !v.trim().is_empty())
            .map(|s| Self::parse(&s))
            .unwrap_or_default()
    }
}

static PROCESS: LazyLock<Language> = LazyLock::new(|| Language::preferred(|k| env::var(k).ok()));
tokio::task_local! { static REQUEST: Language; }

pub async fn with_locale<F: Future>(locale: Option<&str>, work: F) -> F::Output {
    let language = locale.map(Language::parse).unwrap_or(*PROCESS);
    REQUEST.scope(language, work).await
}

pub fn tr(en: &'static str, zh: &'static str) -> &'static str {
    match REQUEST.try_with(|language| *language).unwrap_or(*PROCESS) {
        Language::English => en,
        Language::SimplifiedChinese => zh,
    }
}

pub fn tag() -> &'static str {
    tr("en", "zh-CN")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn locale_precedence_and_fallback() {
        let env = |pairs: &[(&str, &str)]| {
            Language::preferred(|name| pairs.iter().find(|p| p.0 == name).map(|p| p.1.into()))
        };
        assert_eq!(env(&[]), Language::English);
        for name in ["zh", "zh_CN.UTF-8", "ZH-hans-CN", "zh-SG@x", "zh-TW"] {
            assert_eq!(env(&[("LANG", name)]), Language::SimplifiedChinese);
        }
        assert_eq!(
            env(&[("LC_MESSAGES", "de"), ("LANG", "zh")]),
            Language::English
        );
        assert_eq!(
            env(&[("LC_ALL", "C"), ("LC_MESSAGES", "zh")]),
            Language::English
        );
        assert_eq!(
            env(&[("MUSELINK_LANG", "zh-CN"), ("LC_ALL", "C")]),
            Language::SimplifiedChinese
        );
        assert_eq!(
            env(&[("MUSELINK_LANG", ""), ("LC_ALL", "zh")]),
            Language::SimplifiedChinese
        );
    }

    #[tokio::test]
    async fn concurrent_requests_keep_their_language() {
        async fn read() -> &'static str {
            tokio::task::yield_now().await;
            tag()
        }
        let result = tokio::join!(
            with_locale(Some("zh-CN"), read()),
            with_locale(Some("en"), read())
        );
        assert_eq!(result, ("zh-CN", "en"));
    }
}
