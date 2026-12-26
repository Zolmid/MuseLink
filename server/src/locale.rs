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
        match primary.to_ascii_lowercase().as_str() {
            "en" => Some(Self::En),
            "zh" => Some(Self::Zh),
            _ => None,
        }
    }

    pub fn pick<'a>(self, en: &'a str, zh: &'a str) -> &'a str {
        match self {
            Self::En => en,
            Self::Zh => zh,
        }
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
        let mut best = Self::En;
        let mut preference = 0.0_f32;
        for language in header.split(',') {
            let mut parts = language.split(';');
            let name = parts.next().unwrap_or_default().trim();
            let locale = match name {
                "*" => Self::En,
                _ => match Self::parse(name) {
                    Some(value) => value,
                    None => continue,
                },
            };
            let weight = parts
                .find_map(|param| {
                    let (k, v) = param.split_once('=')?;
                    k.trim()
                        .eq_ignore_ascii_case("q")
                        .then(|| v.trim().parse::<f32>().unwrap_or(0.0))
                })
                .unwrap_or(1.0);
            if weight > preference && weight <= 1.0 {
                preference = weight;
                best = locale;
            }
        }
        best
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
            ("zh;q=NaN, zh;q=2", En),
            ("en;q=0.8,zh;q=0.8", En),
        ] {
            assert_eq!(Locale::negotiate(languages), expected, "{languages}");
        }
    }
}
