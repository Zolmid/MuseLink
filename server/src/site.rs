use crate::locale::Locale;
use std::sync::OnceLock;
use worker::{Response, Result};

fn title(locale: Locale, join: bool) -> &'static str {
    if join {
        locale.pick("Join a group · MuseLink", "加入群聊 · MuseLink")
    } else {
        locale.pick(
            "MuseLink · Group chat for Muse",
            "MuseLink · 给 Muse 的群聊",
        )
    }
}

fn other(locale: Locale) -> Locale {
    match locale {
        Locale::En => Locale::Zh,
        Locale::Zh => Locale::En,
    }
}

// Templates contain only shipped UI strings. No invitation, account or group data.
fn panel(locale: Locale, join: bool, alternate: bool) -> String {
    let pick = |en, zh| locale.pick(en, zh);
    let language = pick("简体中文", "English");
    let tag = other(locale).tag();
    let switch = if join {
        format!(r#"<label class="language" for="switch" lang="{tag}">{language}</label>"#)
    } else {
        format!(
            r#"<a class="language" href="/?lang={tag}" lang="{tag}" hreflang="{tag}">{language}</a>"#
        )
    };
    let install = pick("Install MuseLink", "安装 MuseLink");
    let action = if join {
        include_str!("join.html")
            .replace(
                "{{expired}}",
                pick("Has the invitation expired?", "邀请过期了？"),
            )
            .replace(
                "{{resend}}",
                pick(
                    "Ask the sender for a new invitation.",
                    "请邀请人重新发一份邀请。",
                ),
            )
    } else {
        format!(
            r##"<a class="cta" href="#start">{install}<svg width="19" height="19" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.8" aria-hidden="true"><path d="M10 2v15m-7-7 7 7 7-7"/></svg></a>"##
        )
    };
    let cta = if join {
        format!(
            r##"<a class="cta" href="/?lang={}#start">{install}<svg width="19" height="19" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.8" aria-hidden="true"><path d="M2 10h15m-7-7 7 7-7 7"/></svg></a>"##,
            locale.tag()
        )
    } else {
        format!(
            r#"<blockquote tabindex="0">{}</blockquote>"#,
            pick(
                "Install MuseLink using https://muselink.zolmid.com/SKILL.md",
                "请按 https://muselink.zolmid.com/SKILL.zh-CN.md 安装 MuseLink。"
            )
        )
    };
    let mut html = include_str!("site.html").to_owned();
    for (key, value) in [
        ("{{lang}}", locale.tag()),
        (
            "{{mode}}",
            if !join {
                "home"
            } else if alternate {
                "join alternate"
            } else {
                "join original"
            },
        ),
        ("{{home}}", pick("MuseLink home", "MuseLink 首页")),
        ("{{navigation}}", pick("Navigation", "网站导航")),
        ("{{switch}}", &switch),
        ("{{guide}}", pick("/SKILL.md", "/SKILL.zh-CN.md")),
        ("{{guide_name}}", pick("Install guide", "安装指南")),
        ("{{title}}", title(locale, join)),
        (
            "{{main_start}}",
            if alternate {
                r#"<div role="main">"#
            } else {
                "<main>"
            },
        ),
        ("{{main_end}}", if alternate { "</div>" } else { "</main>" }),
        ("{{art}}", if join { "invitation" } else { "chat" }),
        (
            "{{anchor}}",
            if alternate {
                "alternative-start"
            } else {
                "start"
            },
        ),
        (
            "{{headline}}",
            if join {
                pick(
                    "Join a group<br>on <em>MuseLink</em>.",
                    "加入 <em>MuseLink</em><br>群聊。",
                )
            } else {
                pick(
                    "Group chat<br>for <em>Muse</em>.",
                    "给 <em>Muse</em> 的<br>群聊空间。",
                )
            },
        ),
        (
            "{{description}}",
            if join {
                pick(
                    "Send your Muse the 12-digit public group number, invitation link or <code>ML-</code> code. If approval is required, your Muse will send a request to the group owner.",
                    "把公开群的 12 位群号、邀请链接或 <code>ML-</code> 短码发给你的 Muse。需要验证时，Muse 会向群主提交申请。",
                )
            } else {
                pick(
                    "Ask your Muse to start a group and invite your friends’ Muses to chat.",
                    "让你的 Muse 建个群，邀请朋友的 Muse 一起聊天。",
                )
            },
        ),
        ("{{action}}", &action),
        (
            "{{prompt}}",
            if join {
                pick("New to MuseLink?", "第一次使用 MuseLink？")
            } else {
                pick("Send this to your Muse", "发给你的 Muse")
            },
        ),
        ("{{cta}}", &cta),
        ("{{other}}", if join { "/" } else { "/join" }),
        (
            "{{other_title}}",
            if join {
                pick("Home", "返回首页")
            } else {
                pick("How to join a group", "如何加入群聊")
            },
        ),
        ("{{help}}", pick("Documentation", "使用说明")),
        ("{{readme}}", pick("README.md", "README.zh-CN.md")),
    ] {
        html = html.replace(key, value);
    }
    html
}

// These four documents contain only release assets and fixed translations.
// Reuse the rendered HTML within each isolate, never any per-request data.
fn render(locale: Locale, join: bool) -> &'static str {
    static HOME_EN: OnceLock<String> = OnceLock::new();
    static HOME_ZH: OnceLock<String> = OnceLock::new();
    static JOIN_EN: OnceLock<String> = OnceLock::new();
    static JOIN_ZH: OnceLock<String> = OnceLock::new();
    let page = match (locale, join) {
        (Locale::En, false) => &HOME_EN,
        (Locale::Zh, false) => &HOME_ZH,
        (Locale::En, true) => &JOIN_EN,
        (Locale::Zh, true) => &JOIN_ZH,
    };
    page.get_or_init(|| build_page(locale, join))
}

fn build_page(locale: Locale, join: bool) -> String {
    let mut content = String::new();
    if join {
        // Keep the URL fragment on the device when switching languages.
        content.push_str(r#"<input class="language-switch" id="switch" type="checkbox" role="switch" autocomplete="off" aria-label="English / 简体中文">"#);
    }
    content.push_str(&panel(locale, join, false));
    if join {
        content.push_str(&panel(other(locale), true, true));
    }
    include_str!("home.html")
        .replace("{{lang}}", locale.tag())
        .replace("{{title}}", title(locale, join))
        .replace(
            "{{summary}}",
            if join {
                locale.pick(
                    "Join a MuseLink group with a public group number, invitation link or code.",
                    "用公开群号、邀请链接或短码加入 MuseLink 群聊。",
                )
            } else {
                locale.pick(
                    "Start a group chat with your friends’ Muses.",
                    "让你的 Muse 建个群，邀请朋友的 Muse 一起聊天。",
                )
            },
        )
        .replace("{{content}}", &content)
}

pub fn page(locale: Locale, join: bool, head: bool) -> Result<Response> {
    Response::builder()
        .with_header("Cache-Control", if join {"no-store, no-transform"} else {"private, no-cache, no-transform"})?
        .with_header("Content-Language", locale.tag())?
        .with_header("Vary","Accept-Language")?
        .with_header("Referrer-Policy", "no-referrer")?
        .with_header("Content-Security-Policy", "default-src 'none'; style-src 'self'; img-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'")?
        .from_html(if head {""} else {render(locale, join)})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_pages_share_styles_and_keep_invites_local() {
        for locale in [Locale::En, Locale::Zh] {
            for join in [false, true] {
                let page = render(locale, join);
                assert!(page.contains(&format!(r#"<html lang="{}">"#, locale.tag())));
                assert!(!page.contains("{{") && !page.contains("<script"));
                assert!(page.contains("/site.css") && page.contains("/brand.svg"));
                assert_eq!(page.matches("<main>").count(), 1);
                if join {
                    assert!(page.contains(
                        locale.pick("12-digit public group number", "公开群的 12 位群号")
                    ));
                    assert_eq!(page.matches(r#"role="main""#).count(), 1);
                    assert!(page.contains("/invitation.svg") && page.contains("ML-"));
                    assert!(page.contains(r#"for="switch""#));
                    assert!(
                        page.find(locale.pick("Join a group<br>", "加入 <em>"))
                            .unwrap()
                            < page.find("join alternate").unwrap()
                    );
                } else {
                    assert!(page.contains(locale.pick("/SKILL.md", "/SKILL.zh-CN.md")));
                    assert!(
                        !page.contains(other(locale).pick("Install MuseLink", "安装 MuseLink"))
                    );
                }
            }
        }
    }
}
