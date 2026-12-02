use serde_json::Value;

use crate::{looks_sensitive_token, redact_sensitive_text_with, SECRET_LABELS};

pub fn redact_diagnostic_text(input: &str) -> String {
    redact_sensitive_text_with(input, looks_sensitive_diagnostic_token)
}

pub fn redact_diagnostic_json(value: &mut Value) {
    match value {
        Value::String(text) => *text = redact_diagnostic_text(text),
        Value::Array(items) => items.iter_mut().for_each(redact_diagnostic_json),
        Value::Object(fields) => {
            for (key, field) in fields {
                let secret = SECRET_LABELS
                    .iter()
                    .any(|label| key.eq_ignore_ascii_case(label));
                if secret && !matches!(field, Value::Null | Value::Bool(_)) {
                    *field = Value::String("<redacted>".to_string());
                } else {
                    redact_diagnostic_json(field);
                }
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn looks_sensitive_diagnostic_token(run: &str) -> bool {
    let id = match run.split_once('=') {
        Some((key, value)) if key == "id" || key.ends_with("_id") => value,
        _ => run,
    };
    let is_record_id = id.len() == 36 && uuid::Uuid::try_parse(id).is_ok();
    !is_record_id && looks_sensitive_token(run)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use serde_json::json;

    use super::{redact_diagnostic_json, redact_diagnostic_text};

    const RECORD_ID: &str = "00000000-0000-7000-8000-000000000001";
    const LONG_PLACEHOLDER: &str = "PLACEHOLDER_NOT_A_REAL_CREDENTIAL_000000";

    #[test]
    fn diagnostic_text_keeps_record_ids_and_hides_secrets() {
        let line = format!(
            "WARN receipt_id={RECORD_ID} operation {RECORD_ID} failed token={RECORD_ID} \
             blob {LONG_PLACEHOLDER}"
        );

        assert_eq!(
            redact_diagnostic_text(&line),
            format!(
                "WARN receipt_id={RECORD_ID} operation {RECORD_ID} failed <redacted> \
                 blob <redacted>"
            )
        );
    }

    #[test]
    fn diagnostic_json_redacts_nested_values_and_keeps_structure() {
        let mut value = json!({
            "operation_id": RECORD_ID,
            "Access_Token": "placeholder-short",
            "client_secret_present": true,
            "attempts": 3,
            "nested": [{
                "password": { "value": "placeholder-nested" },
                "error_message": "provider said {\"refresh_token\":\"placeholder-quoted\"} twice",
                "detail": "request failed api_key=placeholder-query"
            }]
        });

        redact_diagnostic_json(&mut value);

        assert_eq!(
            value,
            json!({
                "operation_id": RECORD_ID,
                "Access_Token": "<redacted>",
                "client_secret_present": true,
                "attempts": 3,
                "nested": [{
                    "password": "<redacted>",
                    "error_message": "provider said {<redacted>} twice",
                    "detail": "request failed <redacted>"
                }]
            })
        );
    }
}
