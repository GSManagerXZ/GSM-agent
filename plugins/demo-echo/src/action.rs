use gsm_plugin_sdk::{Action, CallError, Object};
use serde_json::{Value, json};

const MAX_DELAY_MS: u64 = 10_000;

pub const DELAYED: &str = "echo.delayed";
pub const SUBMIT: &str = "echo.submit";

pub fn schema(name: &str) -> Action {
    let mut action = Action {
        name: name.into(),
        input_schema: json!({
            "type":"object", "title":"\u{56de}\u{663e}",
            "required":["text"],
            "properties":{
                "text":{"type":"string","title":"\u{6587}\u{672c}","default":""},
                "delayMs":{"type":"integer","title":"\u{5ef6}\u{8fdf}\u{6beb}\u{79d2}","minimum":0,"maximum":MAX_DELAY_MS,"default":0}
            }
        }).as_object().unwrap().clone(),
        output_schema: json!({"type":"object","properties":{"text":{"type":"string"}}}).as_object().unwrap().clone(),
    };
    if let Some(Value::Object(properties)) = action.input_schema.get_mut("properties") {
        if name == "echo" {
            properties.remove("delayMs");
        }
        if name == SUBMIT {
            action.output_schema = json!({"type":"object","properties":{"taskId":{"type":"string"},"state":{"type":"string"}}}).as_object().unwrap().clone();
        }
    }
    action
}

pub fn echo(mut input: Object) -> Result<(Object, u64), CallError> {
    let text = match input.remove("text") {
        Some(Value::String(text)) => text,
        _ => return Err(CallError::invalid("text must be a string")),
    };
    let delay = match input.remove("delayMs") {
        Some(value) => value
            .as_u64()
            .or_else(|| {
                value
                    .as_f64()
                    .filter(|n| *n >= 0.0 && n.fract() == 0.0 && *n <= MAX_DELAY_MS as f64)
                    .map(|n| n as u64)
            })
            .filter(|delay| *delay <= MAX_DELAY_MS)
            .ok_or_else(|| CallError::invalid("delayMs must be an integer from 0 to 10000"))?,
        None => 0,
    };
    Ok((
        Object::from_iter([("text".into(), Value::String(text))]),
        delay,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_text_without_interpreting_paths_or_quotes() {
        let text = "C:\\any path\\file 'quoted' \"text\"";
        let (output, delay) = echo(
            json!({"text":text,"delayMs":7.0})
                .as_object()
                .unwrap()
                .clone(),
        )
        .ok()
        .unwrap();
        assert_eq!(output["text"], text);
        assert_eq!(delay, 7);
    }

    #[test]
    fn validates_only_data_contract() {
        assert!(echo(json!({"text":12}).as_object().unwrap().clone()).is_err());
        assert!(
            echo(
                json!({"text":"","delayMs":1.5})
                    .as_object()
                    .unwrap()
                    .clone()
            )
            .is_err()
        );
        assert!(echo(json!({"text":""}).as_object().unwrap().clone()).is_ok());
    }
}
