//! Checks the arguments of a tool call against the tool's own schema. The protocol library does
//! not, and an argument dropped in silence can turn a limit order into a market order.

use crate::ToolError;
use rmcp::model::Tool;
use serde_json::{Map, Value};

/// Refuse unknown arguments and wrong types. Ranges and formats are left to the tool.
pub(crate) fn check(
    tools: &[Tool],
    tool: &str,
    args: &Map<String, Value>,
) -> Result<(), ToolError> {
    let Some(tool) = tools.iter().find(|t| t.name == tool) else {
        return Ok(());
    };
    let known = tool
        .input_schema
        .get("properties")
        .and_then(Value::as_object);
    let allowed = || match known {
        Some(known) if !known.is_empty() => {
            let names: Vec<&str> = known.keys().map(String::as_str).collect();
            format!("`{}` takes {}", tool.name, names.join(", "))
        }
        _ => format!("`{}` takes no arguments", tool.name),
    };
    for (key, value) in args {
        let Some(property) = known.and_then(|known| known.get(key)) else {
            return Err(ToolError::invalid(format!(
                "unknown argument `{key}`: {}",
                allowed()
            )));
        };
        let wrong = match property["type"].as_str() {
            Some("string") => match value.as_str() {
                Some(text) if text.trim().is_empty() => {
                    return Err(ToolError::invalid(format!(
                        "argument `{key}` is empty; leave it out if you do not need it: {}",
                        allowed()
                    )));
                }
                Some(_) => None,
                // A JSON number has been through binary floating point by now.
                None => Some("a string, also when it is a number, such as \"50.25\""),
            },
            Some("integer") => (!value.is_u64()).then_some("a whole number, without quotes"),
            Some("boolean") => (!value.is_boolean()).then_some("true or false, without quotes"),
            Some("array") => (!value.is_array()).then_some("a JSON array"),
            _ => None,
        };
        if let Some(wanted) = wrong {
            return Err(ToolError::invalid(format!(
                "argument `{key}` must be {wanted}, got {value}; leave it out if you do not need it: {}",
                allowed()
            )));
        }
    }
    Ok(())
}
