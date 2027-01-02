use worker::Request;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Locale {
    #[default]
    En,
    Zh,
}

impl Locale {
    pub fn parse(raw: &str) -> Option<Self> {
        let primary = raw.trim().split(['-', '_', '.']).next()?;
        if primary.eq_ignore_ascii_case("en") {
            Some(Self::En)
        } else if primary.eq_ignore_ascii_case("zh") {
            Some(Self::Zh)
        } else {
            None
        }
    }

    pub fn pick<'a>(self, en: &'a str, zh: &'a str) -> &'a str {
        match self {
            Self::En => en,
            Self::Zh => zh,
        }
    }

    pub fn tcp_permission(self) -> &'static str {
        self.pick(
            "Settings → Permissions → Direct Network Protocols → Other TCP Connections",
            "设置 → 权限 → 直接网络协议 → 其他 TCP 连接",
        )
    }

    pub fn tag(self) -> &'static str {
        self.pick("en", "zh-CN")
    }

    pub fn from_request(req: &Request) -> Self {
        if let Ok(url) = req.url()
            && let Some(lang) = url
                .query_pairs()
                .find_map(|(k, v)| if k == "lang" { Self::parse(&v) } else { None })
        {
            return lang;
        }
        let value = req.headers().get("Accept-Language").ok().flatten();
        Self::negotiate(value.as_deref().unwrap_or_default())
    }

    fn negotiate(header: &str) -> Self {
        let (mut en, mut zh, mut wildcard) = (None, None, None);
        for (index, language) in header.split(',').enumerate() {
            let mut parts = language.split(';');
            let name = parts.next().unwrap_or_default().trim();
            let choice = match Self::parse(name) {
                Some(Self::En) => &mut en,
                Some(Self::Zh) => &mut zh,
                None if name == "*" => &mut wildcard,
                None => continue,
            };
            let weight = parts
                .find_map(|param| {
                    let (k, v) = param.split_once('=')?;
                    k.trim()
                        .eq_ignore_ascii_case("q")
                        .then(|| v.trim().parse::<f32>().unwrap_or(0.0))
                })
                .unwrap_or(1.0);
            if (0.0..=1.0).contains(&weight) && choice.is_none_or(|(previous, _)| weight > previous)
            {
                *choice = Some((weight, index));
            }
        }
        // A wildcard covers only unlisted languages. Explicit q=0 excludes one.
        let fallback = (wildcard.map_or(0.0, |(q, _)| q), usize::MAX);
        let (en_q, en_index) = en.unwrap_or(fallback);
        let (zh_q, zh_index) = zh.unwrap_or(fallback);
        if zh_q > en_q || (zh_q > 0.0 && zh_q == en_q && zh_index < en_index) {
            Self::Zh
        } else {
            Self::En
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Locale::{self, En, Zh};

    #[test]
    fn preference_order_quality_and_default() {
        for (languages, expected) in [
            ("", En),
            ("ja, fr", En),
            ("zh-Hans-CN, en", Zh),
            ("zh-CN;q=0.3, en-US;q=0.7", En),
            ("fr, ZH-tw;q=0.8, en;q=0.6", Zh),
            ("zh;q=0, *;q=0.5", En),
            ("en;q=0, *;q=0.5", Zh),
            ("*;q=0.9, en;q=0.3", Zh),
            ("*;q=0.8, zh;q=0.8", Zh),
            ("en;q=0.3, zh;q=0.4, *", Zh),
            ("en;q=0.7, zh;q=0.8, en-US", En),
            ("zh;q=NaN, zh;q=2", En),
            ("en;q=0.8,zh;q=0.8", En),
        ] {
            assert_eq!(Locale::negotiate(languages), expected, "{languages}");
        }
    }
}
