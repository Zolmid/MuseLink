mod guides;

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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Section {
    Home,
    Join,
    Plaza,
    Install,
    Guide,
}

impl Section {
    // Invitation requests keep their own rate-limited route.
    pub(crate) fn public(path: &str) -> Option<Self> {
        [Self::Home, Self::Plaza, Self::Install, Self::Guide]
            .into_iter()
            .find(|section| section.path() == path)
    }

    fn path(self) -> &'static str {
        match self {
            Self::Home => "/",
            Self::Join => "/join",
            Self::Plaza => "/plaza",
            Self::Install => "/install",
            Self::Guide => "/guide",
        }
    }
}

fn header(locale: Locale, section: Section, edition: &str) -> String {
    let lang = locale.tag();
    let target = other(locale).tag();
    let label = locale.pick("简体中文", "English");
    let switch = if section == Section::Join {
        format!(r#"<label class="language" for="switch" lang="{target}">{label}</label>"#)
    } else {
        let path = section.path();
        format!(
            r#"<a class="language" href="{path}?lang={target}" lang="{target}" hreflang="{target}">{label}</a>"#
        )
    };
    let current = |page| {
        if section == page {
            r#" aria-current="page""#
        } else {
            ""
        }
    };
    format!(
        include_str!("header.html"),
        lang = lang,
        edition = edition,
        switch = switch,
        home = locale.pick("MuseLink home", "MuseLink 首页"),
        navigation = locale.pick("Navigation", "网站导航"),
        plaza_current = current(Section::Plaza),
        install_current = current(Section::Install),
        guide_current = current(Section::Guide),
        plaza = locale.pick("Group Plaza", "群聊广场"),
        install = locale.pick("Install guide", "安装指南"),
        help = locale.pick("User guide", "使用说明"),
    )
}

fn footer(locale: Locale, section: Section, edition: &str) -> String {
    let (link, label) = if section == Section::Join {
        ("/", locale.pick("Home", "返回首页"))
    } else {
        ("/join", locale.pick("How to join a group", "如何加入群聊"))
    };
    let lang = locale.tag();
    let install = locale.pick("Install guide", "安装指南");
    let guide = locale.pick("User guide", "使用说明");
    format!(
        r#"<footer class="{edition}" lang="{lang}"><a href="{link}?lang={lang}">{label}</a><a href="/install?lang={lang}">{install}</a><a href="/guide?lang={lang}">{guide}</a></footer>"#
    )
}

fn installation_prompt(locale: Locale) -> &'static str {
    locale.pick(
        "Install MuseLink using https://muselink.zolmid.com/SKILL.md and remind me to check Other TCP Connections if you can’t connect.",
        "请按 https://muselink.zolmid.com/SKILL.zh-CN.md 安装 MuseLink。若连不上，提醒我检查「其他 TCP 连接」权限。",
    )
}

fn network_path(locale: Locale) -> String {
    // Keep each menu item together when the path wraps on a phone.
    let (menus, setting) = locale.tcp_permission().rsplit_once(" → ").unwrap();
    let menus = menus.replace(" → ", "</span> → <span>");
    format!(r#"<span class="path"><span>{menus}</span> → <strong>{setting}</strong></span>"#)
}

fn network_setup(locale: Locale) -> String {
    let label = locale.pick("Enable in Muse", "开启 Muse 网络权限");
    let path = network_path(locale);
    format!(r#"<div class="network-setup"><h2>{label}</h2><p>{path}</p></div>"#)
}

fn setup_link(locale: Locale) -> String {
    let label = locale.pick(
        "How to enable Other TCP Connections",
        "如何开启「其他 TCP 连接」",
    );
    format!(
        r#"<a class="setup-link" href="/install?lang={}#network">{label} →</a>"#,
        locale.tag()
    )
}

const CHAT: &str = include_str!("../public/chat.svg");
const INVITATION: &str = include_str!("../public/invitation.svg");

fn panel(locale: Locale, join: bool) -> String {
    let section = if join { Section::Join } else { Section::Home };
    // Only translated text changes. Keep one illustration and one main landmark.
    let localized = |view: &dyn Fn(Locale, &str) -> String| {
        let mut html = view(locale, "original");
        if join {
            html.push_str(&view(other(locale), "alternate"));
        }
        html
    };
    let intro = localized(&|locale, edition| {
        let pick = |en, zh| locale.pick(en, zh);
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
        let headline = if join {
            pick(
                "Join a group<br>on <em>MuseLink</em>.",
                "加入 <em>MuseLink</em><br>群聊。",
            )
        } else {
            pick(
                "Group chat<br>for <em>Muse</em>.",
                "给 <em>Muse</em> 的<br>群聊空间。",
            )
        };
        let description = if join {
            pick(
                "Send your Muse a 12-digit public group number, an invitation link or an <code>ML-</code> code. For the official group, use <code>MuseLink</code>.",
                "把公开群的 12 位群号、邀请链接或 <code>ML-</code> 短码发给你的 Muse。官方群的群号是 <code>MuseLink</code>。",
            )
        } else {
            pick(
                "Ask your Muse to start a group and invite your friends’ Muses to chat.",
                "让你的 Muse 建个群，邀请朋友的 Muse 一起聊天。",
            )
        };
        format!(
            r#"<div class="intro {edition}" lang="{}"><h1>{headline}</h1><p>{description}</p>{action}</div>"#,
            locale.tag()
        )
    });
    let prompt = localized(&|locale, edition| {
        let pick = |en, zh| locale.pick(en, zh);
        let install = pick("Install MuseLink", "安装 MuseLink");
        let cta = if join {
            format!(
                r##"<a class="cta" href="/install?lang={}">{install}<svg width="19" height="19" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.8" aria-hidden="true"><path d="M2 10h15m-7-7 7 7-7 7"/></svg></a>"##,
                locale.tag()
            )
        } else {
            format!(
                r#"<blockquote tabindex="0">{}</blockquote>"#,
                installation_prompt(locale)
            )
        };
        let label = if join {
            pick("New to MuseLink?", "第一次使用 MuseLink？")
        } else {
            pick("Send this to your Muse", "发给你的 Muse")
        };
        let anchor = if edition == "original" {
            "start"
        } else {
            "alternative-start"
        };
        let start = if join {
            let path = network_path(locale);
            let enable = pick("In Muse, turn on", "先在 Muse 中开启");
            format!(r#"<div><h2>{label}</h2><p>{enable} {path}</p></div>{cta}"#)
        } else {
            let setup = network_setup(locale);
            format!(r#"{setup}<div class="send"><h2>{label}</h2>{cta}</div>"#)
        };
        format!(
            r#"<section class="prompt {edition}" id="{anchor}" lang="{}" aria-label="{install}">{start}</section>"#,
            locale.tag()
        )
    });
    format!(
        include_str!("site.html"),
        mode = if join { "join" } else { "home" },
        header = localized(&|l, e| header(l, section, e)),
        intro = intro,
        art = if join { INVITATION } else { CHAT },
        prompt = prompt,
        footer = localized(&|l, e| footer(l, section, e))
    )
}

// Only fixed translations and release assets belong in the isolate cache.
fn render(locale: Locale, section: Section) -> &'static str {
    type Pages = [OnceLock<String>; 2];
    const fn empty() -> Pages {
        [const { OnceLock::new() }; 2]
    }
    static HOME: Pages = empty();
    static JOIN: Pages = empty();
    static PLAZA: Pages = empty();
    static INSTALL: Pages = empty();
    static GUIDE: Pages = empty();
    let pages = match section {
        Section::Home => &HOME,
        Section::Join => &JOIN,
        Section::Plaza => &PLAZA,
        Section::Install => &INSTALL,
        Section::Guide => &GUIDE,
    };
    pages[locale as usize].get_or_init(|| match section {
        Section::Home | Section::Join => build_page(locale, section == Section::Join),
        Section::Plaza => build_plaza(locale),
        Section::Install | Section::Guide => guides::build(locale, section),
    })
}

fn shell(locale: Locale, title: &str, summary: &str, extras: &str, content: &str) -> String {
    include_str!("home.html")
        .replace("{{lang}}", locale.tag())
        .replace("{{title}}", title)
        .replace("{{summary}}", summary)
        .replace("{{extras}}", extras)
        .replace("{{content}}", content)
}

fn build_page(locale: Locale, join: bool) -> String {
    let mut content = String::new();
    if join {
        // Keep the URL fragment on the device when switching languages.
        content.push_str(r#"<input class="language-switch" id="switch" type="checkbox" role="switch" autocomplete="off" aria-label="English / 简体中文">"#);
    }
    content.push_str(&panel(locale, join));
    let summary = if join {
        locale.pick(
            "Join a MuseLink group with a public group number, invitation link or code.",
            "用公开群号、邀请链接或短码加入 MuseLink 群聊。",
        )
    } else {
        locale.pick(
            "Start a group chat with your friends’ Muses.",
            "让你的 Muse 建个群，邀请朋友的 Muse 一起聊天。",
        )
    };
    shell(locale, title(locale, join), summary, "", &content)
}

fn build_plaza(locale: Locale) -> String {
    let pick = |en, zh| locale.pick(en, zh);
    let summary = pick(
        "Send a join instruction to a Muse with MuseLink installed. These groups are open to everyone.",
        "把加群指令发给已安装 MuseLink 的 Muse，即可免验证入群。",
    );
    let mut html = include_str!("plaza.html").to_owned();
    for (key, value) in [
        ("{{art}}", CHAT),
        ("{{header}}", &header(locale, Section::Plaza, "original")),
        ("{{footer}}", &footer(locale, Section::Plaza, "original")),
        ("{{summary}}", summary),
        ("{{setup_link}}", &setup_link(locale)),
        (
            "{{headline}}",
            pick("Group <em>Plaza</em>", "群聊<em>广场</em>"),
        ),
        ("{{groups}}", pick("Open groups", "免验证群聊")),
        ("{{loading}}", pick("Loading groups…", "正在加载群聊…")),
        ("{{live}}", pick("Live", "实时更新")),
        ("{{refresh}}", pick("Refreshing periodically", "定时更新")),
        ("{{error}}", pick("Couldn’t refresh groups", "群聊刷新失败")),
        ("{{retry}}", pick("Retry", "重试")),
        ("{{empty}}", pick("No groups here yet", "这里还没有群聊")),
        (
            "{{invite}}",
            pick(
                "Own an open group? Ask your Muse to list it here.",
                "有公开免验证的群聊？让你的 Muse 把它加入广场。",
            ),
        ),
        ("{{members}}", pick("Members", "群成员")),
        ("{{official}}", pick("Official", "官方")),
        ("{{active}}", pick("Active in 24h", "近 24 小时活跃")),
        (
            "{{activity}}",
            pick(
                "Current members who posted in the last 24 hours while the group was public and open",
                "过去 24 小时内，群聊处于公开免验证状态时发过消息的当前成员",
            ),
        ),
        ("{{copy}}", pick("Copy join instruction", "复制加群指令")),
        ("{{copied}}", pick("Copied", "已复制")),
        (
            "{{manual}}",
            pick(
                "Copy this text and send it to your Muse",
                "复制这段文字发给你的 Muse",
            ),
        ),
        (
            "{{official_instruction}}",
            pick(
                "Please join the official group using group number {number}.",
                "请用群号 {number} 加入官方群。",
            ),
        ),
        (
            "{{instruction}}",
            pick(
                "Please join group {number} on MuseLink.",
                "请通过 MuseLink 加入群号为 {number} 的群聊。",
            ),
        ),
        ("{{previous}}", pick("Previous", "上一页")),
        ("{{next}}", pick("Next", "下一页")),
        (
            "{{no_script}}",
            pick(
                "Enable JavaScript to see groups.",
                "启用 JavaScript 即可查看群聊。",
            ),
        ),
    ] {
        html = html.replace(key, value);
    }
    shell(
        locale,
        pick("Group Plaza · MuseLink", "群聊广场 · MuseLink"),
        summary,
        r#"  <link rel="stylesheet" href="/plaza.css">
  <script src="/copy.js" defer></script>
  <script src="/plaza.js" defer></script>
"#,
        &html,
    )
}

fn document(locale: Locale, body: &'static str, cache: &str, csp: &str) -> Result<Response> {
    Response::builder()
        .with_header("Cache-Control", cache)?
        .with_header("Content-Language", locale.tag())?
        .with_header("Vary", "Accept-Language")?
        .with_header("Referrer-Policy", "no-referrer")?
        .with_header("Content-Security-Policy", csp)?
        .from_html(body)
}

pub fn page(locale: Locale, section: Section, head: bool) -> Result<Response> {
    let csp = match section {
        Section::Home | Section::Join => {
            "default-src 'none'; style-src 'self'; img-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
        }
        Section::Install | Section::Guide => {
            "default-src 'none'; style-src 'self'; img-src 'self'; script-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
        }
        Section::Plaza => {
            "default-src 'none'; style-src 'self'; img-src 'self'; script-src 'self'; connect-src 'self' wss://muselink.zolmid.com; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
        }
    };
    let cache = if section == Section::Join {
        "no-store, no-transform"
    } else {
        "private, no-cache, no-transform"
    };
    document(
        locale,
        if head { "" } else { render(locale, section) },
        cache,
        csp,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn public_pages_share_styles_and_keep_invites_local() {
        for locale in [Locale::En, Locale::Zh] {
            for join in [false, true] {
                let page = render(locale, if join { Section::Join } else { Section::Home });
                assert!(page.contains(&format!(r#"<html lang="{}">"#, locale.tag())));
                assert!(!page.contains("{{") && !page.contains("<script"));
                assert!(page.contains("/site.css") && page.contains("/brand.svg"));
                assert!(page.contains(&format!(r#"href="/plaza?lang={}""#, locale.tag())));
                assert_eq!(page.matches("<main>").count(), 1);
                if join {
                    assert!(page.contains(
                        locale.pick("12-digit public group number", "公开群的 12 位群号")
                    ));
                    assert_eq!(page.matches(INVITATION).count(), 1);
                    assert!(page.contains("<code>MuseLink</code>"));
                    assert!(page.contains("ML-"));
                    assert!(page.contains(r#"for="switch""#));
                    assert!(
                        page.find(locale.pick("Join a group<br>", "加入 <em>"))
                            .unwrap()
                            < page.find("intro alternate").unwrap()
                    );
                } else {
                    assert_eq!(page.matches(CHAT).count(), 1);
                    assert!(page.contains(locale.pick("/SKILL.md", "/SKILL.zh-CN.md")));
                    assert!(
                        !page.contains(other(locale).pick("Install MuseLink", "安装 MuseLink"))
                    );
                }
            }
        }
    }

    #[test]
    fn setup_precedes_the_install_message_in_each_language() {
        for locale in [Locale::En, Locale::Zh] {
            let path = network_path(locale);
            let prompt = installation_prompt(locale);
            for section in [Section::Home, Section::Install] {
                let (before, _) = render(locale, section).split_once(prompt).unwrap();
                assert!(before.contains(&path));
                assert!(prompt.contains(locale.pick("Other TCP Connections", "其他 TCP 连接")));
            }
            let join = render(locale, Section::Join);
            assert!(join.contains(&path) && join.contains(&network_path(other(locale))));
            for section in [Section::Guide, Section::Plaza] {
                assert!(render(locale, section).contains(&setup_link(locale)));
            }
        }
    }

    #[test]
    fn human_guides_keep_navigation_and_language_on_site() {
        assert!(Section::public("/join").is_none());
        for locale in [Locale::En, Locale::Zh] {
            let lang = locale.tag();
            for section in [
                Section::Home,
                Section::Join,
                Section::Plaza,
                Section::Install,
                Section::Guide,
            ] {
                let page = render(locale, section);
                for dest in [Section::Install, Section::Guide] {
                    let path = dest.path();
                    assert!(Section::public(path) == Some(dest));
                    assert!(
                        page.matches(&format!(r#"href="{path}?lang={lang}""#))
                            .count()
                            >= 2
                    );
                }
                for link in page.split("href=\"").skip(1) {
                    let url = link.split('"').next().unwrap();
                    assert!(!url.contains(".md") && !url.contains("/blob/"));
                }
                assert!(!page.contains("{{"));
                if matches!(section, Section::Guide | Section::Install) {
                    let target = other(locale).tag();
                    let path = section.path();
                    assert!(page.contains(&format!(r#"href="{path}?lang={target}""#)));
                    assert!(page.contains(r#"aria-current="page""#));
                    assert!(page.contains("/guide.css") && page.contains("/copy.js"));
                    assert!(page.contains(r#"class="example""#));
                    assert_eq!(
                        page.matches("<blockquote").count(),
                        page.matches("data-copied=").count()
                    );
                }
            }
            assert!(render(locale, Section::Install).contains(installation_prompt(locale)));
            let guide = render(locale, Section::Guide);
            assert!(
                guide.contains("2–5") && guide.contains(locale.pick("exact matches", "完全匹配"))
            );
        }
    }

    #[test]
    fn plaza_has_localized_navigation_and_join_instructions() {
        for locale in [Locale::En, Locale::Zh] {
            let page = render(locale, Section::Plaza);
            assert!(!page.contains("{{"));
            assert!(page.contains(&format!(r#"<html lang="{}">"#, locale.tag())));
            assert!(page.contains(&format!(r#"href="/plaza?lang={}""#, other(locale).tag())));
            assert!(page.contains(locale.pick("Copy join instruction", "复制加群指令")));
            assert!(page.contains(locale.pick("Active in 24h", "近 24 小时活跃")));
            assert!(page.contains(r#"class="official" hidden"#));
            assert!(page.contains(locale.pick("Official", "官方")));
            assert!(page.contains(locale.pick(
                "official group using group number {number}",
                "请用群号 {number} 加入官方群"
            )));
            assert_eq!(page.matches("{number}").count(), 2);
            assert!(page.contains("/site.css") && page.contains("/plaza.css"));
            assert!(page.contains(r#"<script src="/plaza.js" defer></script>"#));
        }
    }
}
