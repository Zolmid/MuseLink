use crate::{control::field_error, messages::Msg, question};
use serde_json::{Value, json};

pub(super) struct Field {
    key: &'static str,
    max: usize,
    code: &'static str,
    message: Msg,
}

const NAME: Field = Field {
    key: "group_name",
    max: 32,
    code: "invalid_name",
    message: Msg::GroupName,
};
pub(super) const ALIAS: Field = Field {
    key: "alias",
    max: 32,
    code: "invalid_alias",
    message: Msg::Alias,
};
const DESCRIPTION: Field = Field {
    key: "description",
    max: 120,
    code: "invalid_settings",
    message: Msg::Description,
};
const ANNOUNCEMENT: Field = Field {
    key: "announcement",
    max: 300,
    code: "invalid_settings",
    message: Msg::Announcement,
};

pub(super) fn limits() -> Value {
    json!({
        (NAME.key): NAME.max, (ALIAS.key): ALIAS.max,
        (DESCRIPTION.key): DESCRIPTION.max, (ANNOUNCEMENT.key): ANNOUNCEMENT.max,
        "join_question.prompt": question::PROMPT_LIMIT,
        "join_question.options": question::OPTION_LIMIT
    })
}

impl Field {
    pub(super) fn read<'a>(&self, patch: &'a Value, stored: &'a Value) -> Result<&'a str, Value> {
        let invalid = || field_error(self.code, self.message, self.key, self.max);
        let previous = stored[self.key].as_str();
        let Some(raw) = patch.get(self.key) else {
            return match previous {
                Some(old) => Ok(old),
                None if self.key == NAME.key => Err(invalid()),
                None => Ok(""),
            };
        };
        let raw = raw.as_str().ok_or_else(invalid)?;
        // An unchanged legacy value must not prevent an unrelated update.
        if Some(raw) == previous {
            return Ok(raw);
        }
        let value = raw.trim();
        let single_line = self.key == NAME.key || self.key == ALIAS.key;
        if (self.key == NAME.key && value.is_empty())
            || value.chars().count() > self.max
            || (single_line && value.chars().any(char::is_control))
        {
            return Err(invalid());
        }
        Ok(value)
    }
}

pub(super) struct GroupProfile<'a> {
    pub name: &'a str,
    pub description: &'a str,
    pub announcement: &'a str,
}

impl<'a> GroupProfile<'a> {
    pub(super) fn read(patch: &'a Value, stored: &'a Value) -> Result<Self, Value> {
        Ok(Self {
            name: NAME.read(patch, stored)?,
            description: DESCRIPTION.read(patch, stored)?,
            announcement: ANNOUNCEMENT.read(patch, stored)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_limits_preserve_unchanged_values_and_count_unicode_characters() {
        let limits = limits();
        for f in [NAME, ALIAS, DESCRIPTION, ANNOUNCEMENT] {
            let max = limits[f.key].as_u64().unwrap() as usize;
            let edge = "🦉".repeat(max);
            let too_long = format!("{edge}文");
            let patch = json!({(f.key):format!("  {edge}  ")});
            assert_eq!(f.read(&patch, &Value::Null).unwrap(), edge);
            let legacy = json!({(f.key):too_long});
            assert_eq!(f.read(&json!({}), &legacy).unwrap(), too_long);
            assert_eq!(f.read(&legacy, &legacy).unwrap(), too_long);
            assert_eq!(f.read(&patch, &legacy).unwrap(), edge);
            let rejected = f.read(&legacy, &patch).unwrap_err();
            assert_eq!(rejected["field"], f.key);
            assert_eq!(rejected["max_chars"], max);
            assert!(f.read(&json!({(f.key):42}), &legacy).is_err());
        }
        for name in [
            json!({}),
            json!({"group_name":" "}),
            json!({"group_name":"a\nb"}),
        ] {
            assert!(GroupProfile::read(&name, &Value::Null).is_err());
        }
        let original =
            json!({"group_name":"Forest","description":"Walks","announcement":"Meet at 10"});
        let patch = json!({"description":"","announcement":"Friday\nBring lunch"});
        let group = GroupProfile::read(&patch, &original).unwrap();
        assert_eq!(
            (group.name, group.description, group.announcement),
            ("Forest", "", "Friday\nBring lunch")
        );
        assert_eq!(
            ALIAS
                .read(&json!({"alias":""}), &json!({"alias":"Old"}))
                .unwrap(),
            ""
        );
    }
}
