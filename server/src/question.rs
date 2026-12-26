//! A group has at most one versioned admission question. Only the owner
//! projection and automatic grading need access to the answer key.
use crate::control::{err, field, id};
use crate::messages::Msg;
use serde_json::{Value, json};

#[derive(Debug, PartialEq)]
pub(crate) enum Decision {
    Plain,
    Manual(Value),
    Auto(Value),
}

fn text(value: &Value, limit: usize) -> Option<&str> {
    let s = value.as_str()?.trim();
    (!s.is_empty() && s.chars().count() <= limit).then_some(s)
}

// Both sides use the same set representation. Sorting makes order irrelevant
// without treating duplicates as a valid single or multiple choice.
fn choices(value: &Value, kind: &str, count: usize) -> Option<Value> {
    let items = value.as_array()?;
    if items.is_empty() || items.len() > count || (kind == "single" && items.len() != 1) {
        return None;
    }
    let mut numbers = items
        .iter()
        .map(Value::as_u64)
        .collect::<Option<Vec<_>>>()?;
    numbers.sort_unstable();
    if numbers[0] == 0
        || *numbers.last()? > count as u64
        || numbers.windows(2).any(|w| w[0] == w[1])
    {
        return None;
    }
    Some(json!(numbers))
}

// Rebuild the permitted fields so a supplied id never controls a revision.
fn normalize(input: &Value) -> Option<Value> {
    if input.as_object()?.keys().any(|key| {
        !matches!(
            key.as_str(),
            "id" | "type" | "prompt" | "review" | "options" | "correct"
        )
    }) || input.get("id").is_some_and(|id| !id.is_string())
    {
        return None;
    }
    let kind = field(input, "type");
    let review = input.get("review").map_or(Some("manual"), Value::as_str)?;
    let prompt = text(&input["prompt"], 240)?;
    let mut q = json!({"type":kind,"prompt":prompt,"review":review});
    if kind == "text" {
        return (review == "manual"
            && input.get("options").is_none()
            && input.get("correct").is_none())
        .then_some(q);
    }
    if !matches!(kind, "single" | "multiple") {
        return None;
    }
    let raw = input["options"].as_array()?;
    if !(2..=5).contains(&raw.len()) {
        return None;
    }
    let mut options = Vec::with_capacity(raw.len());
    for option in raw {
        let item = text(option, 80)?;
        if options.contains(&item) {
            return None;
        }
        options.push(item);
    }
    q["options"] = json!(options);
    match review {
        "auto" => q["correct"] = choices(&input["correct"], kind, options.len())?,
        "manual" if input.get("correct").is_none() => {}
        _ => return None,
    }
    Some(q)
}

fn invalid() -> Value {
    err("invalid_question", Msg::InvalidQuestion)
}

// SQL NULL alone means there is no question. A damaged record must not turn
// a graded admission into an ordinary application.
fn stored(group: &Value) -> Result<Value, Value> {
    let raw = &group["join_question"];
    if raw.is_null() {
        return Ok(Value::Null);
    }
    let row: Value =
        serde_json::from_str(raw.as_str().ok_or_else(invalid)?).map_err(|_| invalid())?;
    let mut q = normalize(&row).ok_or_else(invalid)?;
    if field(&row, "id").is_empty() {
        return Err(invalid());
    }
    q["id"] = row["id"].clone();
    Ok(q)
}

fn without_key(mut question: Value) -> Value {
    if let Some(fields) = question.as_object_mut() {
        fields.remove("correct");
    }
    question
}

pub(crate) fn public(group: &Value) -> Value {
    without_key(stored(group).unwrap_or_default())
}

pub(crate) fn for_member(group: &Value) -> Value {
    if group["role"] == "owner" {
        stored(group).unwrap_or_default()
    } else {
        public(group)
    }
}

pub(crate) struct Setting {
    pub(crate) encoded: String,
    pub(crate) visible: Value,
    pub(crate) changed: bool,
}

pub(crate) fn configure(group: &Value, body: &Value, mode: &str) -> Result<Setting, Value> {
    let previous = stored(group)?;
    let next = match body.get("join_question") {
        None if mode == "approval" => previous.clone(),
        None | Some(Value::Null) => Value::Null,
        Some(raw) if mode == "approval" => {
            let mut q = normalize(raw).ok_or_else(invalid)?;
            q["id"] = previous["id"].clone();
            if q != previous {
                q["id"] = json!(id("question"));
            }
            q
        }
        _ => return Err(invalid()),
    };
    Ok(Setting {
        changed: next != previous,
        encoded: next.to_string(),
        visible: without_key(next),
    })
}

pub(crate) fn check(group: &Value, body: &Value) -> Result<Decision, Value> {
    let q = stored(group)?;
    let error = |code, message| {
        let mut response = err(code, message);
        response["join_question"] = without_key(q.clone());
        response
    };
    let Some(submitted) = body.get("join_answer") else {
        return if q.is_null() {
            Ok(Decision::Plain)
        } else {
            Err(error("answer_required", Msg::AnswerRequired))
        };
    };
    let malformed = || error("invalid_answer", Msg::InvalidAnswer);
    if q.is_null() {
        return Err(error("question_changed", Msg::QuestionChanged));
    }
    if !submitted["question_id"].is_string() {
        return Err(malformed());
    }
    if submitted["question_id"] != q["id"] {
        return Err(error("question_changed", Msg::QuestionChanged));
    }
    let Some(answer) = submitted.get("answer") else {
        return Err(error("answer_required", Msg::AnswerRequired));
    };
    let kind = field(&q, "type");
    let normalized = if kind == "text" {
        json!(text(answer, 500).ok_or_else(malformed)?)
    } else {
        let count = q["options"].as_array().ok_or_else(invalid)?.len();
        choices(answer, kind, count).ok_or_else(malformed)?
    };
    if q["review"] == "manual" {
        Ok(Decision::Manual(json!({"question":q, "answer":normalized})))
    } else if normalized == q["correct"] {
        Ok(Decision::Auto(normalized))
    } else {
        Err(error("incorrect_answer", Msg::IncorrectAnswer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(spec: Value) -> (Value, Value) {
        let setting = configure(&Value::Null, &json!({"join_question":spec}), "approval").unwrap();
        (json!({"join_question":setting.encoded}), setting.visible)
    }

    fn auto() -> Value {
        json!({"type":"multiple","prompt":"Choose two","review":"auto",
            "options":["A","B","C"],"correct":[3,1]})
    }

    fn submitted(q: &Value, answer: Value) -> Value {
        json!({"join_answer":{"question_id":q["id"],"answer":answer}})
    }

    #[test]
    fn revisions_follow_normalized_content_including_the_private_key() {
        let (group, visible) = setup(auto());
        assert!(visible["id"].is_string());
        assert!(visible.get("correct").is_none());
        assert_eq!(public(&group), visible);
        let mut same = auto();
        same["correct"] = json!([1, 3]);
        same["id"] = json!("not-server-issued");
        for body in [json!({}), json!({"join_question":same})] {
            let setting = configure(&group, &body, "approval").unwrap();
            assert!(!setting.changed);
            assert_eq!(setting.visible, visible);
            assert_eq!(setting.encoded, group["join_question"]);
        }
        let mut modified = auto();
        modified["id"] = visible["id"].clone();
        modified["correct"] = json!([2, 3]);
        let changed = configure(&group, &json!({"join_question":modified}), "approval").unwrap();
        assert!(changed.changed);
        assert_ne!(changed.visible["id"], visible["id"]);
        assert!(changed.visible.get("correct").is_none());
        for (mode, body) in [
            ("approval", json!({"join_question":null})),
            ("open", json!({})),
        ] {
            let removed = configure(&group, &body, mode).unwrap();
            assert!(removed.changed);
            assert!(removed.visible.is_null());
            assert_eq!(removed.encoded, "null");
        }
        assert!(configure(&group, &json!({"join_question":auto()}), "open").is_err());
    }

    #[test]
    fn configuration_enforces_choice_counts_and_manual_boundaries() {
        for invalid in [
            json!({"type":"text","prompt":"  "}),
            json!({"type":"text","prompt":"A","options":[]}),
            json!({"type":"text","prompt":"A","review":"auto","correct":[1]}),
            json!({"type":"single","prompt":"A","options":["a","b"],"correct":[1]}),
            json!({"type":"single","prompt":"A","options":["a","b"],"review":"auto","correct":[1,2]}),
            json!({"type":"multiple","prompt":"A","options":["a","b"],"review":"auto"}),
            json!({"type":"unknown","prompt":"A"}),
        ] {
            let error = configure(&Value::Null, &json!({"join_question":invalid}), "approval")
                .err()
                .unwrap();
            assert_eq!(error["code"], "invalid_question");
            assert!(error.get("join_question").is_none());
        }
        for (key, value) in [
            ("options", json!(["a"])),
            ("options", json!(["a", "b", "c", "d", "e", "f"])),
            ("options", json!(["a", "b", " a "])),
            ("options", json!(["a", "b", " "])),
            ("options", json!(["a", "b", "世".repeat(81)])),
            ("prompt", json!("题".repeat(241))),
            ("correct", json!([])),
            ("correct", json!([0])),
            ("correct", json!([1, 1])),
            ("correct", json!([4])),
            ("correct", json!(["1"])),
            ("review", json!("invalid")),
        ] {
            let mut bad = auto();
            bad[key] = value;
            assert!(normalize(&bad).is_none(), "{key}");
        }
        assert!(
            normalize(&json!({"type":"multiple","prompt":"题".repeat(240),
            "options":["项".repeat(80),"b","c","d","e"]}))
            .is_some()
        );
    }

    #[test]
    fn automated_grading_requires_the_exact_set_and_never_discloses_the_key() {
        let (group, visible) = setup(auto());
        for selections in [json!([1, 3]), json!([3, 1])] {
            assert_eq!(
                check(&group, &submitted(&visible, selections)),
                Ok(Decision::Auto(json!([1, 3])))
            );
        }
        for (body, code) in [
            (json!({}), "answer_required"),
            (
                json!({"join_answer":{"question_id":visible["id"]}}),
                "answer_required",
            ),
            (
                json!({"join_answer":{"question_id":"old","answer":[1,3]}}),
                "question_changed",
            ),
            (json!({"join_answer":true}), "invalid_answer"),
            (submitted(&visible, json!([])), "invalid_answer"),
            (submitted(&visible, json!([1, 1, 3])), "invalid_answer"),
            (submitted(&visible, json!([1, 4])), "invalid_answer"),
            (submitted(&visible, json!([1, 2.0])), "invalid_answer"),
            (submitted(&visible, json!([1])), "incorrect_answer"),
            (submitted(&visible, json!([1, 2, 3])), "incorrect_answer"),
        ] {
            let response = check(&group, &body).unwrap_err();
            assert_eq!(response["code"], code);
            assert_eq!(response["join_question"], visible);
            assert!(response["join_question"].get("correct").is_none());
        }
        let (single, q) = setup(json!({"type":"single","prompt":"?","options":["A","B"],
            "review":"auto","correct":[2]}));
        assert_eq!(
            check(&single, &submitted(&q, json!([2]))),
            Ok(Decision::Auto(json!([2])))
        );
        assert_eq!(
            check(&single, &submitted(&q, json!([1, 2]))).unwrap_err()["code"],
            "invalid_answer"
        );
    }

    #[test]
    fn manual_review_preserves_the_question_and_normalized_answer() {
        let (text, q) = setup(json!({"type":"text","prompt":" Why? "}));
        assert_eq!(q["review"], "manual");
        assert_eq!(q["prompt"], "Why?");
        let value = "文".repeat(500);
        assert_eq!(
            check(&text, &submitted(&q, json!(format!(" {value} ")))),
            Ok(Decision::Manual(json!({"question":q,"answer":value})))
        );
        for invalid in [json!("文".repeat(501)), json!(" "), json!(["no"])] {
            assert_eq!(
                check(&text, &submitted(&q, invalid)).unwrap_err()["code"],
                "invalid_answer"
            );
        }
        let (choices, q) = setup(json!({"type":"multiple","prompt":"?","options":["A","B"]}));
        assert_eq!(
            check(&choices, &submitted(&q, json!([2, 1]))),
            Ok(Decision::Manual(json!({"question":q,"answer":[1,2]})))
        );
        assert_eq!(
            check(&json!({"join_question":null}), &json!({})),
            Ok(Decision::Plain)
        );
        let stale = check(&json!({}), &submitted(&q, json!([2]))).unwrap_err();
        assert_eq!(stale["code"], "question_changed");
        assert_eq!(stale.get("join_question"), Some(&Value::Null));
        assert_eq!(
            check(&json!({"join_question":"bad"}), &json!({})).unwrap_err()["code"],
            "invalid_question"
        );
    }
}
