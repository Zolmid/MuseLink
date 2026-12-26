//! Shared wire selectors for the Worker and the daemon's membership snapshot.
use serde_json::Value;

/// The cloud change feed and the user-facing list have independent cursors.
pub const DIRECTORY_PAGE_SIZE: usize = 128;
/// The only non-numeric group number, matched verbatim.
pub const OFFICIAL_NUMBER: &str = "MuseLink";

pub struct ListPage<'a> {
    pub after: &'a str,
    pub limit: usize,
}

impl<'a> ListPage<'a> {
    pub fn parse(body: &'a Value) -> Option<Self> {
        let after = body.get("after_group_id").map_or(Some(""), Value::as_str)?;
        let limit = body.get("limit").map_or(Some(50), Value::as_u64)?;
        ((after.is_empty() || valid_group(after)) && (1..=100).contains(&limit)).then_some(Self {
            after,
            limit: limit as usize,
        })
    }
}

pub fn valid_group(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn numeric_group_number(s: &str) -> bool {
    s.len() == 12 && !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit())
}

pub fn valid_group_number(s: &str) -> bool {
    s == OFFICIAL_NUMBER || numeric_group_number(s)
}

pub fn group_number(value: &Value) -> Option<String> {
    match value {
        Value::String(s) if valid_group_number(s) => Some(s.clone()),
        // Older requests may include spaces around a decimal number.
        Value::String(s) => numeric_group_number(s.trim()).then(|| s.trim().to_owned()),
        _ => Some(value.as_i64()?.to_string()).filter(|s| numeric_group_number(s)),
    }
}

pub enum Selector<'a> {
    Id(&'a str),
    Number(String),
    Query(&'a str),
}

impl<'a> Selector<'a> {
    pub fn parse(body: &'a Value) -> Option<Self> {
        match (
            body.get("group_id"),
            body.get("group_number"),
            body.get("query"),
        ) {
            (Some(id), None, None) => id.as_str().filter(|id| valid_group(id)).map(Self::Id),
            (None, Some(number), None) => group_number(number).map(Self::Number),
            (None, None, Some(q)) => Some(Self::Query(q.as_str()?.trim())),
            (None, None, None) => Some(Self::Query("")),
            _ => None,
        }
    }

    /// Call only on the authenticated Muse's own memberships, after reconciliation.
    pub fn filter_memberships(&self, groups: &mut Vec<Value>) {
        match self {
            Self::Id(id) => groups.retain(|g| g["group_id"] == *id),
            Self::Number(n) => groups.retain(|g| g["group_number"] == *n),
            Self::Query("") => (),
            Self::Query(q) => {
                let needle = q.to_lowercase();
                groups.retain(|g| {
                    g["group_id"] == *q
                        || g["group_number"] == *q
                        || ["group_name", "alias"].iter().any(|key| {
                            g[*key]
                                .as_str()
                                .is_some_and(|s| s.to_lowercase().contains(&needle))
                        })
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn page_bounds_do_not_coerce_invalid_cursors_or_limits() {
        let first = ListPage::parse(&Value::Null).unwrap();
        assert_eq!((first.after, first.limit), ("", 50));
        for limit in [1, 100] {
            let request = json!({"after_group_id":"g_a","limit":limit});
            let page = ListPage::parse(&request).unwrap();
            assert_eq!((page.after, page.limit), ("g_a", limit));
        }
        for bad in [
            json!({"limit":0}),
            json!({"limit":101}),
            json!({"limit":-1}),
            json!({"limit":"2"}),
            json!({"after_group_id":null}),
            json!({"after_group_id":"a/b"}),
        ] {
            assert!(ListPage::parse(&bad).is_none());
        }
    }

    #[test]
    fn exact_lookup_does_not_confuse_names_and_ids() {
        let filter = |request: Value| {
            let mut rows = vec![
                json!({"group_id":"a","group_number":"123456789012","group_name":"Été"}),
                json!({"group_id":"b","group_name":"Été","alias":"a"}),
            ];
            Selector::parse(&request)
                .unwrap()
                .filter_memberships(&mut rows);
            rows
        };
        assert_eq!(filter(json!({"query":" ÉTÉ "})).len(), 2);
        assert_eq!(filter(json!({"query":"a"})).len(), 2);
        let only_a = filter(json!({"group_id":"a"}));
        assert_eq!(only_a.len(), 1);
        assert_eq!(only_a, filter(json!({"group_number":123456789012_i64})));
        assert_eq!(filter(json!({})).len(), 2);
        assert!(filter(json!({"group_id":"unknown"})).is_empty());
    }

    #[test]
    fn official_number_is_case_sensitive_and_independent_of_names() {
        let mut rows = vec![
            json!({"group_id":"a","group_number":"123456789012","group_name":"MuseLink Official"}),
            json!({"group_id":"b","group_number":"MuseLink","group_name":"Renamed"}),
        ];
        Selector::parse(&json!({"group_number":"MuseLink"}))
            .unwrap()
            .filter_memberships(&mut rows);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["group_id"], "b");
        for bad in [
            "muselink",
            "MuseLINK",
            " MuseLink",
            "MuseLink ",
            "MuseLink Official",
        ] {
            assert!(group_number(&json!(bad)).is_none());
        }
    }

    #[test]
    fn invalid_selectors_never_expand_to_all_groups() {
        for bad in [
            json!({"query":null}),
            json!({"group_id":""}),
            json!({"group_id":1}),
            json!({"group_id":"a/b"}),
            json!({"group_number":"023456789012"}),
            json!({"group_id":"a","query":"name"}),
            json!({"group_id":"a","group_number":"123456789012"}),
            json!({"query":"","group_number":"123456789012"}),
        ] {
            assert!(Selector::parse(&bad).is_none());
        }
    }
}
