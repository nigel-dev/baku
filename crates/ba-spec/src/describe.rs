//! The short form of a command's description (`ba describe X`, MCP `ba_describe`): one
//! signature line with types, units and defaults, the summary's first sentence, the result's
//! keys within [`SHORT_MAX_BYTES`], and one example on its own line. The full form is the spec itself
//! (`ba describe X --full`, `ba_describe {"full": true}`).

use crate::job_options::JOB_OPTION_KEYS;
use crate::schema::{CommandExample, CommandSpec};
use serde_json::{Map, Value, json};

/// Size cap of the short text: about 150 tokens at 4 bytes per token. An example that does not fit
/// beside the signature is shown past it rather than dropped.
pub const SHORT_MAX_BYTES: usize = 610;

/// The signature's share of [`SHORT_MAX_BYTES`] when long examples compete for it.
const MIN_SIGNATURE_BYTES: usize = 240;
/// Defaults longer than this (compact JSON) show as `=…`.
const MAX_DEFAULT_BYTES: usize = 16;
/// Enums with more values show the first ones and `|…`.
const MAX_ENUM_VALUES: usize = 5;
/// Required result keys listed after `->`.
const MAX_RESULT_KEYS: usize = 6;
/// An example note longer than this is left out.
const MAX_NOTE_BYTES: usize = 90;

/// The short form as JSON: what `ba describe X --json` prints and `ba_describe` returns.
/// `more` says how to get the full form.
pub fn short_value(spec: &CommandSpec, more: &str) -> Value {
    let (signature, example) = parts(spec, more.len());
    let mut value = Map::new();
    value.insert("name".into(), json!(spec.name));
    value.insert("mcp_name".into(), json!(spec.mcp_endpoint()));
    value.insert("signature".into(), json!(signature));
    value.insert("summary".into(), json!(first_sentence(&spec.summary)));
    if let Some(example) = example {
        value.insert("example".into(), example.params.clone());
    }
    value.insert("more".into(), json!(more));
    Value::Object(value)
}

/// The short form as text; `more` is the last line (how to get the full form).
pub fn short_text(spec: &CommandSpec, more: &str) -> String {
    let (signature, example) = parts(spec, more.len());
    let mut text = format!("{signature}\n{}\n", first_sentence(&spec.summary));
    if let Some(example) = example {
        let params = serde_json::to_string(&example.params).unwrap_or_default();
        let note = one_line(&example.note);
        if note.is_empty() || note.len() > MAX_NOTE_BYTES {
            text.push_str(&format!("e.g. {params}\n"));
        } else {
            text.push_str(&format!("e.g. {params}  ({note})\n"));
        }
    }
    text.push_str(more);
    text.push('\n');
    text
}

/// The signature and the example: the signature gets the room [`SHORT_MAX_BYTES`] leaves beside
/// the summary, a `more`-byte footer and the shortest example (at least [`MIN_SIGNATURE_BYTES`]);
/// then the first example that still fits, else the shortest (a command with examples always
/// shows one).
fn parts(spec: &CommandSpec, more: usize) -> (String, Option<&CommandExample>) {
    let room = SHORT_MAX_BYTES.saturating_sub(first_sentence(&spec.summary).len() + more + 3);
    // Viewpoints are discoverable here rather than in the wire catalogue.
    // Reserve room for the concrete vector syntax even on a long sheet signature.
    let reserve = match spec.name.as_str() {
        "render.frame" | "render.contact_sheet" => {
            spec.examples.first().map(|e| example_bytes(e) + 16)
        }
        _ => spec.examples.iter().map(example_bytes).min(),
    }
    .unwrap_or(0);
    let signature = signature(spec, room.saturating_sub(reserve).max(MIN_SIGNATURE_BYTES));
    let left = room.saturating_sub(signature.len());
    let example = spec
        .examples
        .iter()
        .find(|example| example_bytes(example) <= left)
        .or_else(|| spec.examples.iter().min_by_key(|e| example_bytes(e)));
    (signature, example)
}

/// The bytes of an example's line in [`short_text`].
fn example_bytes(example: &CommandExample) -> usize {
    let note = one_line(&example.note).len();
    let note = if note == 0 || note > MAX_NOTE_BYTES {
        0
    } else {
        note + 4
    };
    "e.g. \n".len() + example.params.to_string().len() + note
}

/// `name a:str b=1 c?:int[mm] mode=x|y -> {k1,k2,…}`: required parameters first, then the
/// sheet's sources and dimensions, then those the first example uses, then the rest. Job options (background, priority, job_name) are
/// left out (every command but job.* takes them). Past `budget` bytes the remaining parameters
/// are listed by name only, then counted.
pub fn signature(spec: &CommandSpec, budget: usize) -> String {
    let schema = &spec.params_schema;
    let empty = Map::new();
    let properties = schema
        .get("properties")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let required = string_list(schema.get("required"));
    let in_example: Vec<String> = spec
        .examples
        .first()
        .and_then(|example| example.params.as_object())
        .map(|params| params.keys().cloned().collect())
        .unwrap_or_default();
    let mut names: Vec<(usize, &String)> = properties
        .keys()
        .enumerate()
        .filter(|(_, name)| !JOB_OPTION_KEYS.contains(&name.as_str()))
        .collect();
    // A views example cannot also use images or frames. Keep alternate
    // sources and the destination visible even in the guide's narrow form.
    let sheet_keys = [
        "path",
        "views",
        "images",
        "frames",
        "tile_width",
        "tile_height",
        "cols",
    ];
    names.sort_by_key(|(position, name)| {
        (
            !required.contains(name),
            match spec.name.as_str() {
                "render.contact_sheet" => sheet_keys
                    .iter()
                    .position(|k| *k == name.as_str())
                    .unwrap_or(usize::MAX),
                "render.frame" => usize::from(name.as_str() != "path"),
                "render.sequence" => usize::from(name.as_str() != "out_dir"),
                _ => 0,
            },
            !in_example.contains(name),
            *position,
        )
    });

    let result = result_keys(&spec.result_schema);
    let budget = budget.saturating_sub(result.len() + 4);
    let mut line = spec.name.clone();
    let mut rest: Vec<&String> = Vec::new();
    for (_, name) in names {
        let item = param(name, &properties[name.as_str()], required.contains(name));
        if rest.is_empty() && line.len() + item.len() < budget {
            line.push(' ');
            line.push_str(&item);
        } else {
            rest.push(name);
        }
    }
    if !rest.is_empty() {
        let mut listed = 0;
        let mut also = String::new();
        for name in &rest {
            if line.len() + also.len() + name.len() + 12 > budget {
                break;
            }
            also.push_str(if listed == 0 { " +" } else { "," });
            also.push_str(name);
            listed += 1;
        }
        if listed < rest.len() {
            also.push_str(&format!(" +{} more", rest.len() - listed));
        }
        line.push_str(&also);
    }
    if !result.is_empty() {
        line.push_str(" -> ");
        line.push_str(&result);
    }
    line
}

/// One parameter: `name:type` when required, `name?:type` when optional without a default,
/// `name=default`, an enum as `name=a|b|c` (default first), and the unit in brackets when the
/// description states one the name doesn't.
pub(crate) fn param(name: &str, property: &Value, required: bool) -> String {
    let unit = unit(name, property)
        .map(|unit| format!("[{unit}]"))
        .unwrap_or_default();
    let default = property.get("default").filter(|_| !required);
    if let Some(values) = property.get("enum").and_then(Value::as_array) {
        let mut shown: Vec<String> = default.map(plain).into_iter().collect();
        for value in values.iter().map(plain) {
            if !shown.contains(&value) {
                shown.push(value);
            }
        }
        let more = shown.len() > MAX_ENUM_VALUES;
        shown.truncate(MAX_ENUM_VALUES);
        let mark = match (required, default.is_some()) {
            (true, _) => ":",
            (false, true) => "=",
            (false, false) => "?:",
        };
        return format!(
            "{name}{mark}{}{}{unit}",
            shown.join("|"),
            if more { "|…" } else { "" }
        );
    }
    match default {
        Some(default) => {
            let text = default.to_string();
            if text.len() > MAX_DEFAULT_BYTES {
                format!("{name}=…{unit}")
            } else {
                format!("{name}={text}{unit}")
            }
        }
        None => format!(
            "{name}{}{}{unit}",
            if required { ":" } else { "?:" },
            kind(property)
        ),
    }
}

/// An enum value or default without JSON quotes.
fn plain(value: &Value) -> String {
    value
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| value.to_string())
}

/// Compact type: str, int, num, bool, [str], {} and unions as `a|b`.
fn kind(property: &Value) -> String {
    let short = |name: &str| -> String {
        match name {
            "string" => "str".into(),
            "integer" => "int".into(),
            "number" => "num".into(),
            "boolean" => "bool".into(),
            "object" => object_keys(property),
            "array" => format!(
                "[{}]",
                property
                    .get("items")
                    .map(kind)
                    .unwrap_or_else(|| "any".into())
            ),
            other => other.into(),
        }
    };
    match property.get("type") {
        Some(Value::String(name)) => short(name),
        Some(Value::Array(names)) => names
            .iter()
            .filter_map(Value::as_str)
            .map(short)
            .collect::<Vec<_>>()
            .join("|"),
        _ => {
            let branches = property
                .get("anyOf")
                .or_else(|| property.get("oneOf"))
                .and_then(Value::as_array);
            let mut names: Vec<String> = Vec::new();
            for name in branches.into_iter().flatten().map(kind) {
                if !names.contains(&name) {
                    names.push(name);
                }
            }
            if names.is_empty() {
                "any".into()
            } else {
                names.join("|")
            }
        }
    }
}

/// An object's keys, `{a,b,c,…}` (required first, at most four), or `{}`.
fn object_keys(property: &Value) -> String {
    let Some(properties) = property.get("properties").and_then(Value::as_object) else {
        return "{}".into();
    };
    let required = string_list(property.get("required"));
    let mut keys: Vec<&String> = properties.keys().collect();
    keys.sort_by_key(|key| !required.contains(key));
    let more = keys.len() > 4;
    keys.truncate(4);
    let keys: Vec<&str> = keys.into_iter().map(String::as_str).collect();
    format!("{{{}{}}}", keys.join(","), if more { ",…" } else { "" })
}

/// The unit a parameter's description states, unless its name already ends in one.
fn unit(name: &str, property: &Value) -> Option<&'static str> {
    const NAMED: &[&str] = &["_ms", "_s", "_secs", "_deg", "_mm", "_px", "_mib", "_bytes"];
    const PHRASES: &[(&str, &str)] = &[
        ("in degrees", "deg"),
        ("(degrees)", "deg"),
        ("in radians", "rad"),
        ("(radians)", "rad"),
        ("in millimet", "mm"),
        ("(mm)", "mm"),
        ("in pixels", "px"),
        ("(pixels)", "px"),
        ("in metres", "m"),
        ("in meters", "m"),
        ("in blender units", "m"),
        ("in milliseconds", "ms"),
        ("in seconds", "s"),
        ("in frames", "frames"),
    ];
    if NAMED.iter().any(|suffix| name.ends_with(suffix)) {
        return None;
    }
    let description = property
        .get("description")
        .and_then(Value::as_str)?
        .to_lowercase();
    PHRASES
        .iter()
        .find(|(phrase, _)| description.contains(phrase))
        .map(|(_, unit)| *unit)
}

/// Up to [`MAX_RESULT_KEYS`] required result keys, `…` when the result has more.
fn result_keys(schema: &Value) -> String {
    let required = string_list(schema.get("required"));
    let total = schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|properties| properties.len())
        .unwrap_or(0)
        .max(required.len());
    let mut keys: Vec<String> = required.into_iter().take(MAX_RESULT_KEYS).collect();
    if keys.is_empty() {
        return String::new();
    }
    if total > keys.len() {
        keys.push("…".into());
    }
    format!("{{{}}}", keys.join(","))
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// The text up to its first sentence end (". "), on one line.
pub fn first_sentence(text: &str) -> String {
    let text = one_line(text);
    match text.find(". ") {
        Some(end) => text[..=end].to_string(),
        None => text,
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
