use crate::locale::Locale;
use worker::{Response, Result};

pub(crate) fn escape_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

// A result from a POST cannot be reloaded to switch language. Only its labels
// change in place, leaving device keys and other result data in a single node.
pub(crate) fn translated(locale: Locale, en: &str, zh: &str) -> String {
    format!(
        r#"<span class="original" lang="{}">{}</span><span class="alternate" lang="{}">{}</span>"#,
        locale.tag(),
        escape_text(locale.pick(en, zh)),
        locale.pick("zh-CN", "en"),
        escape_text(locale.pick(zh, en)),
    )
}

fn layout(locale: Locale, title: &str, content: &str, alternate: Option<&str>) -> String {
    let other = locale.pick("zh-CN", "en");
    let language = locale.pick("简体中文", "English");
    let (switch, navigation, heading) = if let Some(translated_title) = alternate {
        (
            r#"<input type="checkbox" class="language-switch" id="switch" autocomplete="off">"#,
            format!(
                r#"<label class="language" for="switch"><span class="original" lang="{other}">{language}</span><span class="alternate" lang="{}">{}</span></label>"#,
                locale.tag(),
                locale.pick("English", "简体中文")
            ),
            translated_title.to_owned(),
        )
    } else {
        (
            "",
            format!(
                r#"<a class="language" href="?lang={other}" lang="{other}" hreflang="{other}">{language}</a>"#
            ),
            escape_text(title),
        )
    };
    format!(
        include_str!("portal.html"),
        lang = locale.tag(),
        home = locale.pick("MuseLink home", "MuseLink 首页"),
        nav = locale.pick("Language", "语言"),
        switch = switch,
        navigation = navigation,
        heading = heading,
        title = escape_text(title),
        content = content,
    )
}

pub(crate) fn page(locale: Locale, title: &str, content: &str) -> Result<Response> {
    response(locale, layout(locale, title, content, None))
}

pub(crate) fn result(locale: Locale, en: &str, zh: &str, content: &str) -> Result<Response> {
    let heading = translated(locale, en, zh);
    response(
        locale,
        layout(locale, locale.pick(en, zh), content, Some(&heading)),
    )
}

fn response(locale: Locale, html: String) -> Result<Response> {
    let mut out = Response::from_html(html)?;
    let headers = out.headers_mut();
    headers.set("Content-Language", locale.tag())?;
    headers.set("Cache-Control", "private, no-store, no-transform")?;
    headers.set("Referrer-Policy", "strict-origin")?;
    headers.set("X-Content-Type-Options", "nosniff")?;
    headers.set("X-Robots-Tag", "noindex, nofollow, noarchive")?;
    headers.set(
        "Content-Security-Policy",
        "default-src 'none'; style-src 'self'; img-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'",
    )?;
    Ok(out)
}

pub(crate) fn error(
    locale: Locale,
    submitted: bool,
    code: u16,
    en: &str,
    zh: &str,
) -> Result<Response> {
    if submitted {
        Ok(result(locale, en, zh, "")?.with_status(code))
    } else {
        status(locale, code, locale.pick(en, zh), "")
    }
}

pub(crate) fn status(locale: Locale, code: u16, title: &str, detail: &str) -> Result<Response> {
    let content = if detail.is_empty() {
        String::new()
    } else {
        format!("<p>{}</p>", escape_text(detail))
    };
    Ok(page(locale, title, &content)?.with_status(code))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_language_switch_stays_on_the_same_path() {
        for (locale, other) in [(Locale::En, "zh-CN"), (Locale::Zh, "en")] {
            let html = layout(locale, "A & B", "<p>one</p>", None);
            assert!(html.contains(&format!(r#"<html lang="{}">"#, locale.tag())));
            assert!(html.contains(&format!(r#"href="?lang={other}""#)));
            assert!(html.contains(r#"<h1 id="page-title">A &amp; B</h1>"#));
            assert!(html.contains(r#"href="/site.css""#));
            assert!(html.contains(r#"href="/portal.css""#));
            assert!(!html.contains("<script"));
        }
    }

    #[test]
    fn one_time_result_switches_without_reloading_or_repeating_values() {
        let title = translated(Locale::En, "Done", "已完成");
        let html = layout(Locale::En, "Done", "<code>fixture</code>", Some(&title));
        assert!(html.contains(r#"for="switch""#));
        assert!(html.contains("已完成"));
        assert!(!html.contains(r#"href="?lang="#));
        assert_eq!(html.matches("fixture").count(), 1);
    }
}
