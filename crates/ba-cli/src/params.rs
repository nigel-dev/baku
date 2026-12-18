//! Typed flag coercion driven by each command's registry JSON Schema.
//!
//! Examples:
//!   --count 4 --factor -0.5 --enabled --location "[1,2,3]" --dof.fstop 2.8
//!
//! Grammar:
//! * Every parameter is a typed flag, `--name value` or `--name=value`. Its text is read as the
//!   parameter's type; a bare boolean flag means true; dotted keys nest (`--dof.fstop 2.8`,
//!   `--links.0.to_socket 1`); `null` is null where the schema allows null.
//! * A union type (for example `["number", "boolean"]`) tries its types in declared order and
//!   the first that reads the text wins, so a string member accepts any text that the members
//!   before it rejected. A parameter without a type takes JSON, else the raw text as a string.
//! * `--json OBJ` (or `--params OBJ`) gives the whole params object; OBJ may also be `-` for stdin
//!   or `@file`. Several of them deep-merge in argv order, the later one winning per key.
//! * Typed flags override that object per key wherever they stand on the line, and every other
//!   key of the object is kept.
//! * On a command that declares a parameter named `params` (script.run, session.open),
//!   `--params` is that parameter's typed flag; pass the whole object with `--json`.
//! * Flag names are the schema's parameter names, snake_case (`--timeout_ms`, `--module_paths`);
//!   a hyphenated spelling is refused with a hint naming the snake_case flag.
//!
//! Validation uses ba-spec's `validate_params`, the same validator the daemon runs, and every
//! problem is reported locally as VALIDATION_ERROR (exit 2) before any daemon starts. Every such
//! error says what is wrong (the expected type, enum or range) and carries a fix_hint naming the
//! flag to change.

use crate::error::CliError;
use ba_spec::CommandSpec;
use serde_json::{Map, Value, json};
use std::io::Read;

enum Slot<'a> {
    Known(&'a Value),
    /// Additional property with no declared schema; accept JSON or a raw string.
    Open,
}

/// Hint for errors that shell quoting most often causes.
const QUOTING_HINT: &str = "If the shell mangled the quoting, put the params in a file and pass --json @params.json, or pipe them in with --json -.";

pub fn coerce_params(spec: &CommandSpec, tokens: &[String]) -> Result<Value, CliError> {
    coerce_params_with_stdin(spec, tokens, &mut std::io::stdin())
}

/// [`coerce_params`] reading `--json -` / `--params -` from `stdin` instead of the process's
/// standard input.
pub fn coerce_params_with_stdin(
    spec: &CommandSpec,
    tokens: &[String],
    stdin: &mut dyn Read,
) -> Result<Value, CliError> {
    let params_is_parameter = declares_property(&spec.params_schema, "params");
    let mut root = Value::Object(Map::new());
    let mut flags: Vec<(Vec<String>, Value, String)> = Vec::new();
    let mut positionals: Vec<String> = Vec::new();
    let mut i = 0;

    while i < tokens.len() {
        let token = tokens[i].clone();
        if token == "--" {
            positionals.extend(tokens[i + 1..].iter().cloned());
            break;
        }
        let Some(body) = token.strip_prefix("--") else {
            positionals.push(token);
            i += 1;
            continue;
        };
        let (key, inline) = match body.split_once('=') {
            Some((key, value)) => (key.to_string(), Some(value.to_string())),
            None => (body.to_string(), None),
        };
        let key = if spec.name == "scene.lint" || spec.category == "spatial" {
            key.replace('-', "_")
        } else if spec.name == "render.sequence" && key == "farm-calibration" {
            "farm_calibration".to_owned()
        } else {
            key
        };
        if key.is_empty() {
            return Err(CliError::validation("empty flag name '--'")
                .with_hint("Use --name value or --name=value."));
        }

        if key == "json" || (key == "params" && !params_is_parameter) {
            if key == "params" {
                eprintln!("[ba] warning: --params is deprecated; use --json instead");
            }
            let raw = match inline {
                Some(value) => value,
                None => {
                    i += 1;
                    tokens.get(i).cloned().ok_or_else(|| {
                        CliError::validation(format!(
                            "--{key} expects a JSON object, '-' for stdin, or '@file'"
                        ))
                        .with_hint(format!(
                            "Example: --{key} '{{\"width\": 320}}', --{key} @params.json or --{key} - (stdin)."
                        ))
                    })?
                }
            };
            let text = read_json_source(&key, &raw, stdin)?;
            let parsed: Value = serde_json::from_str(&text).map_err(|error| {
                // Inline text that is not JSON is most often mangled by shell quoting.
                let hint = if raw == "-" || raw.starts_with('@') {
                    "Pass a JSON object, e.g. {\"width\": 320}.".to_string()
                } else {
                    format!("Pass a JSON object, e.g. --json '{{\"width\": 320}}'. {QUOTING_HINT}")
                };
                CliError::validation(format!("--{key}: invalid JSON: {error}")).with_hint(hint)
            })?;
            let Value::Object(object) = parsed else {
                return Err(CliError::validation(format!(
                    "--{key} must be a JSON object, got {}",
                    json_kind(&parsed)
                ))
                .with_hint(format!(
                    "Wrap the parameters in an object, e.g. --{key} '{{\"width\": 320}}'; set one parameter with --name value."
                )));
            };
            merge_object(&mut root, object);
            i += 1;
            continue;
        }

        let path: Vec<String> = key.split('.').map(|segment| segment.to_string()).collect();
        let Some(slot) =
            resolve_slot(&spec.params_schema, &path).or_else(|| deprecated_slot(spec, &path))
        else {
            return Err(unknown_parameter(
                spec,
                &key,
                &supplied_params(&root, tokens),
            ));
        };

        let is_bool =
            matches!(&slot, Slot::Known(schema) if flag_types(schema).first() == Some(&"boolean"));
        let flag = |raw: &str| {
            coerce_value(
                ba_spec::deprecated::canonical_value(&spec.name, &key, raw),
                &slot,
                &key,
            )
        };
        let (value, extra) = match inline {
            Some(raw) => (flag(&raw)?, 0),
            None if is_bool => match tokens.get(i + 1) {
                // A boolean/object union accepts both --bloom and --bloom '{"size":7}'.
                Some(next)
                    if next.trim_start().starts_with('{')
                        && matches!(&slot, Slot::Known(schema) if flag_types(schema).contains(&"object")) =>
                {
                    (flag(next)?, 1)
                }
                Some(next) if !next.starts_with("--") && parse_bool(next).is_some() => {
                    (Value::Bool(parse_bool(next).unwrap()), 1)
                }
                _ => (Value::Bool(true), 0),
            },
            None => {
                let next = tokens
                    .get(i + 1)
                    .filter(|next| !next.starts_with("--"))
                    .ok_or_else(|| {
                        CliError::validation(format!("--{key} expects a value")).with_hint(format!(
                            "Pass --{key} VALUE or --{key}=VALUE; run \"ba describe {}\" to see parameter types.",
                            spec.name
                        ))
                    })?;
                (flag(next)?, 1)
            }
        };
        flags.push((path, value, key));
        i += 1 + extra;
    }

    // Typed flags override the --json/--params base per key, wherever they stood.
    for (path, value, key) in flags {
        set_path(&mut root, &path, value, &key)?;
    }
    assign_positionals(spec, &mut root, positionals)?;
    // Deprecated names are validated as their canonical keys but sent unchanged, so the
    // daemon rewrites them and warns exactly as for MCP or direct calls.
    let mut checked = root.clone();
    if let Err(message) = ba_spec::deprecated::canonicalize(&spec.name, &mut checked) {
        return Err(CliError::validation(format!(
            "Invalid parameters for '{}': {message}",
            spec.name
        ))
        .with_hint(format!(
            "Run \"ba describe {}\" to see the parameter names.",
            spec.name
        )));
    }
    ba_spec::coerce_params(&mut checked, &spec.params_schema);
    let mut errors = ba_spec::validate_params(&checked, &spec.params_schema);
    if errors.is_empty() {
        return Ok(root);
    }
    let fix = ba_spec::fix_for(&spec.name, &checked, &spec.params_schema);
    // A failed root anyOf/oneOf only says "no variant matched": add the problems of the
    // alternative that came closest, so the message and hint name the offending flag.
    let closest = if errors.iter().any(|error| error.starts_with("params: ")) {
        closest_alternative(&checked, &spec.params_schema)
    } else {
        Vec::new()
    };
    let hint = validation_hint(spec, &errors, &closest);
    if !closest.is_empty() {
        errors.push(format!("closest alternative: {}", closest.join("; ")));
    }
    let mut details = json!({ "command": spec.name, "errors": errors });
    if let Some(fix) = fix {
        details["fix"] = fix;
    }
    Err(CliError::validation(format!(
        "Invalid parameters for '{}': {}",
        spec.name,
        errors.join("; ")
    ))
    .with_hint(hint)
    .with_details(details))
}

/// The validation problems of the root anyOf/oneOf alternative with the fewest of them (each
/// alternative merged with the root's own keywords), or none when the schema has no root
/// alternatives.
fn closest_alternative(params: &Value, schema: &Value) -> Vec<String> {
    let Some(base) = schema.as_object() else {
        return Vec::new();
    };
    let mut base = base.clone();
    base.remove("anyOf");
    base.remove("oneOf");
    branches(schema)
        .filter_map(|branch| {
            let mut merged = base.clone();
            for (key, value) in branch.as_object()? {
                match (key.as_str(), merged.get_mut(key), value) {
                    ("properties", Some(Value::Object(own)), Value::Object(extra)) => {
                        own.extend(extra.clone())
                    }
                    ("required", Some(Value::Array(own)), Value::Array(extra)) => {
                        own.extend(extra.iter().cloned())
                    }
                    _ => {
                        merged.insert(key.clone(), value.clone());
                    }
                }
            }
            Some(ba_spec::validate_params(params, &Value::Object(merged)))
        })
        .min_by_key(|errors| errors.len())
        .unwrap_or_default()
}

fn read_json_source(key: &str, raw: &str, stdin: &mut dyn Read) -> Result<String, CliError> {
    if raw == "-" {
        let mut text = String::new();
        stdin.read_to_string(&mut text).map_err(|error| {
            CliError::validation(format!("failed to read --{key} from stdin: {error}")).with_hint(
                format!(
                    "Pipe a UTF-8 JSON object into --{key} -, or pass it inline: --{key} '{{...}}'."
                ),
            )
        })?;
        Ok(text)
    } else if let Some(path) = raw.strip_prefix('@') {
        // cmd.exe does not expand ~; do it here so @~\params.json works everywhere.
        let file = ba_protocol::platform::expand_home(path);
        std::fs::read_to_string(&file).map_err(|error| {
            CliError::validation(format!(
                "failed to read --{key} file '{}': {error}",
                file.display()
            ))
            .with_hint(format!(
                "Check that '{}' exists and is readable, or pass the object inline: --{key} '{{...}}'.",
                file.display()
            ))
        })
    } else {
        Ok(raw.to_string())
    }
}

fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

fn merge_object(root: &mut Value, incoming: Map<String, Value>) {
    for (key, value) in incoming {
        match (root.get_mut(&key), value) {
            (Some(Value::Object(existing)), Value::Object(new)) => {
                merge_value_object(existing, new)
            }
            (Some(slot), new) => *slot = new,
            (None, new) => {
                if let Value::Object(map) = root {
                    map.insert(key, new);
                }
            }
        }
    }
}

fn merge_value_object(existing: &mut Map<String, Value>, incoming: Map<String, Value>) {
    for (key, value) in incoming {
        match (existing.get_mut(&key), value) {
            (Some(Value::Object(old)), Value::Object(new)) => merge_value_object(old, new),
            (Some(slot), new) => *slot = new,
            (None, new) => {
                existing.insert(key, new);
            }
        }
    }
}

/// Whether `schema` (or one of its anyOf/oneOf branches) declares the property `name`.
fn declares_property(schema: &Value, name: &str) -> bool {
    schema
        .get("properties")
        .and_then(|value| value.as_object())
        .is_some_and(|properties| properties.contains_key(name))
        || branches(schema).any(|branch| declares_property(branch, name))
}

fn branches(schema: &Value) -> impl Iterator<Item = &Value> {
    ["anyOf", "oneOf"]
        .into_iter()
        .filter_map(|key| schema.get(key).and_then(|value| value.as_array()))
        .flatten()
}

/// The slot of a deprecated parameter name: its canonical key's (see [`ba_spec::deprecated`]).
fn deprecated_slot<'a>(spec: &'a CommandSpec, path: &[String]) -> Option<Slot<'a>> {
    let entry = ba_spec::deprecated::lookup(&spec.name, path.first()?)?;
    let mut canonical = path.to_vec();
    canonical[0] = entry.canonical.to_string();
    resolve_slot(&spec.params_schema, &canonical)
}

fn resolve_slot<'a>(root: &'a Value, path: &[String]) -> Option<Slot<'a>> {
    let mut current = root;
    for segment in path {
        match descend(current, segment)? {
            Slot::Known(schema) => current = schema,
            Slot::Open => return Some(Slot::Open),
        }
    }
    Some(Slot::Known(current))
}

/// The slot one segment below `schema`: its own properties first, then the properties its
/// anyOf/oneOf branches declare, then array items; otherwise an open key where additional
/// properties are allowed.
fn descend<'a>(schema: &'a Value, segment: &str) -> Option<Slot<'a>> {
    let properties = schema.get("properties").and_then(|value| value.as_object());
    if let Some(property) = properties.and_then(|properties| properties.get(segment)) {
        return Some(Slot::Known(property));
    }
    for branch in branches(schema) {
        if let Some(Slot::Known(found)) = descend(branch, segment) {
            return Some(Slot::Known(found));
        }
    }
    if !segment.is_empty() && segment.chars().all(|c| c.is_ascii_digit()) {
        match schema.get("items") {
            Some(Value::Array(tuple)) => {
                return segment
                    .parse::<usize>()
                    .ok()
                    .and_then(|index| tuple.get(index))
                    .map(Slot::Known);
            }
            Some(items) => return Some(Slot::Known(items)),
            None => {}
        }
    }
    let types = flag_types(schema);
    let objectish = properties.is_some() || types.is_empty() || types.contains(&"object");
    let closed = schema
        .get("additionalProperties")
        .and_then(|value| value.as_bool())
        == Some(false);
    (objectish && !closed).then_some(Slot::Open)
}

/// The parameter names a call already supplies: every flag on the line (parsed or not) and the
/// root object's keys, so a suggestion never names a parameter the caller already gave.
fn supplied_params(root: &Value, tokens: &[String]) -> Map<String, Value> {
    let mut supplied = Map::new();
    for token in tokens {
        let Some(body) = token.strip_prefix("--") else {
            continue;
        };
        let name = body.split_once('=').map_or(body, |(name, _)| name);
        let name = name.split('.').next().unwrap_or(name);
        if !name.is_empty() {
            supplied.insert(name.to_string(), Value::Null);
        }
    }
    if let Some(object) = root.as_object() {
        for key in object.keys() {
            supplied.insert(key.clone(), Value::Null);
        }
    }
    supplied
}

fn unknown_parameter(spec: &CommandSpec, key: &str, supplied: &Map<String, Value>) -> CliError {
    let properties = spec
        .params_schema
        .get("properties")
        .and_then(Value::as_object);
    // Every parameter, in the schema's order (the daemon's hint and details list the same).
    let available = ba_spec::accepted_params(properties);
    // A key of a nested object (script.run's params) passed at the top level.
    let name = key.split('.').next().unwrap_or(key);
    let owner = spec
        .params_schema
        .get("properties")
        .and_then(|value| value.as_object())
        .into_iter()
        .flatten()
        .find(|(_, schema)| schema.pointer(&format!("/properties/{name}")).is_some())
        .map(|(owner, _)| owner);
    if let Some(owner) = owner {
        return CliError::validation(format!(
            "params.{key}: unknown parameter ({name} is not a top-level parameter; pass it inside \
             {owner}: {{\"{name}\": ...}})"
        ))
        .with_hint(format!(
            "--{key} is not a parameter here; pass --{owner}.{key} VALUE instead."
        ))
        .with_details(json!({ "command": spec.name, "parameter": key, "inside": owner }));
    }
    // A hyphenated flag whose snake_case spelling is a parameter: name it at once.
    let snake = key.replace('-', "_");
    if key.contains('-')
        && !supplied.contains_key(&snake)
        && properties.is_some_and(|properties| properties.contains_key(&snake))
    {
        return CliError::validation(format!(
            "params.{key}: unknown parameter (command flags use snake_case: did you mean {snake}?)"
        ))
        .with_hint(format!(
            "--{key} is not a parameter of '{}'; command flags use snake_case: did you mean --{snake}?",
            spec.name
        ))
        .with_details(json!({
            "command": spec.name,
            "parameter": key,
            "available": available,
            "fix": {"param": format!("params.{key}"), "accepted": [snake]},
        }));
    }
    let similar = ba_spec::similar_params(key, properties, Some(supplied));
    let hint = if available.is_empty() {
        format!("Remove --{key}: '{}' takes no parameters.", spec.name)
    } else if !similar.is_empty() {
        let flags: Vec<String> = similar.iter().map(|name| format!("--{name}")).collect();
        format!(
            "--{key} is not a parameter of '{}'; did you mean {}? Its parameters: {}",
            spec.name,
            flags.join(" or "),
            available.join(", ")
        )
    } else {
        format!(
            "--{key} is not a parameter of '{}'. Its parameters: {}",
            spec.name,
            available.join(", ")
        )
    };
    let message = match similar.is_empty() {
        true => format!("params.{key}: unknown parameter"),
        false => format!(
            "params.{key}: unknown parameter (did you mean {}?)",
            similar.join(" or ")
        ),
    };
    CliError::validation(message)
        .with_hint(hint)
        .with_details(json!({
            "command": spec.name,
            "parameter": key,
            "available": available,
            "fix": {"param": format!("params.{key}"), "accepted": available},
        }))
}

/// Hint for failed schema validation: which flag to change and how, from the first problem
/// (for a failed root alternative, from the closest alternative's first problem).
fn validation_hint(spec: &CommandSpec, errors: &[String], closest: &[String]) -> String {
    let describe = format!(
        "Run \"ba describe {}\" for every parameter with its type and default.",
        spec.name
    );
    let only_missing = !closest.is_empty()
        && closest
            .iter()
            .all(|error| error.ends_with(": missing required parameter"));
    let alternatives = required_alternatives(&spec.params_schema);
    let first = match (closest.first(), &alternatives) {
        (Some(_), Some(alternatives)) if only_missing => {
            return format!("Pass {alternatives}. {describe}");
        }
        (Some(first), _) => first,
        (None, _) => match errors.first() {
            Some(first) => first,
            None => return describe,
        },
    };
    let (path, problem) = first.split_once(": ").unwrap_or((first.as_str(), ""));
    let fix = match flag_for_path(path) {
        Some(flag) if problem == "missing required parameter" => format!("Pass {flag} VALUE."),
        Some(flag) if problem == "unexpected parameter" => {
            format!("Remove {flag}: it is not a parameter here.")
        }
        Some(flag) if problem.starts_with("unexpected parameter (did you mean ") => {
            let similar = problem
                .trim_start_matches("unexpected parameter (did you mean ")
                .trim_end_matches("?)")
                .split(" or ")
                .map(|name| format!("--{name}"))
                .collect::<Vec<_>>();
            format!(
                "{flag} is not a parameter here; did you mean {}?",
                similar.join(" or ")
            )
        }
        Some(flag) if problem.starts_with("unexpected parameter (") => {
            let owner = problem
                .split(" inside ")
                .nth(1)
                .and_then(|rest| rest.split(':').next());
            let key = path.rsplit('.').next().unwrap_or(path);
            match owner.and_then(|owner| flag_for_path(&format!("params.{owner}.{key}"))) {
                Some(nested) => {
                    format!("{flag} is not a parameter here; pass {nested} VALUE instead.")
                }
                None => format!("Fix {flag}: {problem}."),
            }
        }
        Some(flag) => match variants_at(&spec.params_schema, path) {
            Some(expected) if problem.contains("schema variant") => {
                format!("Fix {flag}: {problem}; expected {expected}.")
            }
            _ => format!("Fix {flag}: {problem}."),
        },
        None => format!("Fix the params object: {problem}."),
    };
    format!("{fix} {describe}")
}

/// What the anyOf/oneOf at a validator path accepts: its description, else one short
/// description per alternative ("array of 3-4 number, or string matching ^#...$").
fn variants_at(root: &Value, path: &str) -> Option<String> {
    let rest = path.strip_prefix("params.")?;
    let segments: Vec<String> = rest
        .replace('[', ".")
        .replace(']', "")
        .split('.')
        .map(str::to_string)
        .collect();
    let Slot::Known(schema) = resolve_slot(root, &segments)? else {
        return None;
    };
    let mut options: Vec<String> = Vec::new();
    for option in branches(schema).map(describe_variant) {
        if !options.contains(&option) {
            options.push(option);
        }
    }
    if options.is_empty() {
        return None;
    }
    let mut text = options.join(", or ");
    if let Some(description) = schema.get("description").and_then(|value| value.as_str()) {
        text = format!("{text} ({})", description.trim_end_matches('.'));
    }
    Some(text)
}

fn describe_variant(schema: &Value) -> String {
    let types = flag_types(schema);
    let mut text = if types.is_empty() {
        "any value".to_string()
    } else {
        types.join(" or ")
    };
    let count = |key: &str| schema.get(key).and_then(|value| value.as_u64());
    match (count("minItems"), count("maxItems")) {
        (Some(min), Some(max)) if min == max => text = format!("{text} of {min}"),
        (Some(min), Some(max)) => text = format!("{text} of {min}-{max}"),
        (Some(min), None) => text = format!("{text} of at least {min}"),
        (None, Some(max)) => text = format!("{text} of at most {max}"),
        (None, None) => {}
    }
    if let Some(items) = schema.get("items").filter(|items| items.is_object()) {
        let item_types = flag_types(items);
        if !item_types.is_empty() {
            text = format!("{text} {}", item_types.join("/"));
        }
    }
    if let Some(pattern) = schema.get("pattern").and_then(|value| value.as_str()) {
        text = format!("{text} matching {pattern}");
    }
    if let Some(options) = schema.get("enum").and_then(|value| value.as_array()) {
        let options: Vec<String> = options.iter().map(Value::to_string).collect();
        text = format!("{text} in [{}]", options.join(", "));
    }
    // Tagged objects (mesh.bmesh_ops ops): name the tag value, e.g. op="subdivide".
    let tags: Vec<String> = schema
        .get("properties")
        .and_then(|value| value.as_object())
        .into_iter()
        .flatten()
        .filter_map(|(name, property)| {
            let tag = property.get("const").or_else(|| {
                property
                    .get("enum")
                    .and_then(|value| value.as_array())
                    .filter(|options| options.len() == 1)
                    .and_then(|options| options.first())
            })?;
            Some(format!("{name}={tag}"))
        })
        .collect();
    if !tags.is_empty() {
        text = format!("{text} with {}", tags.join(", "));
    }
    if let Some(required) = schema.get("required").and_then(|value| value.as_array()) {
        let names: Vec<&str> = required.iter().filter_map(|name| name.as_str()).collect();
        text = format!("{text} with {}", names.join(", "));
    }
    text
}

/// `params.a.b[0].c` -> `--a.b.0.c`; None for the params object itself.
fn flag_for_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix("params.")?;
    let dotted = rest.replace('[', ".").replace(']', "");
    Some(format!("--{dotted}"))
}

/// For a root anyOf/oneOf of required-only branches (addon.install): "--path or --package".
fn required_alternatives(schema: &Value) -> Option<String> {
    let options: Vec<String> = branches(schema)
        .map(|branch| {
            let names: Vec<String> = branch
                .get("required")?
                .as_array()?
                .iter()
                .filter_map(|name| name.as_str().map(|name| format!("--{name}")))
                .collect();
            (!names.is_empty()).then(|| names.join(" and "))
        })
        .collect::<Option<_>>()?;
    (!options.is_empty()).then(|| options.join(" or "))
}

fn assign_positionals(
    spec: &CommandSpec,
    root: &mut Value,
    positionals: Vec<String>,
) -> Result<(), CliError> {
    if positionals.is_empty() {
        return Ok(());
    }
    let required: Vec<String> = spec
        .params_schema
        .get("required")
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(|name| name.to_string()))
                .collect()
        })
        .unwrap_or_default();
    for positional in positionals {
        let target = required
            .iter()
            .find(|name| root.get(name.as_str()).is_none())
            .cloned()
            .or_else(|| {
                // Only fall back when the command has exactly one parameter, so a
                // bare positional is never guessed wrongly on multi-flag commands.
                let properties = spec
                    .params_schema
                    .get("properties")
                    .and_then(|value| value.as_object())?;
                if properties.len() != 1 {
                    return None;
                }
                let name = properties.keys().next()?.clone();
                if root.get(name.as_str()).is_some() {
                    return None;
                }
                Some(name)
            });
        let Some(name) = target else {
            return Err(CliError::validation(format!(
                "unexpected positional argument '{positional}'"
            ))
            .with_hint(format!(
                "Pass values as --name value; run \"ba describe {}\" for the parameter names.",
                spec.name
            )));
        };
        let path = vec![name.clone()];
        let slot = resolve_slot(&spec.params_schema, &path).unwrap_or(Slot::Open);
        let value = coerce_value(&positional, &slot, &name)?;
        set_path(root, &path, value, &name)?;
    }
    Ok(())
}

fn coerce_value(raw: &str, slot: &Slot<'_>, key: &str) -> Result<Value, CliError> {
    let schema = match slot {
        Slot::Known(schema) => *schema,
        Slot::Open => return Ok(parse_open(raw)),
    };
    let value = coerce_known(raw, schema, key)?;
    if let Some(allowed) = schema.get("enum").and_then(|value| value.as_array())
        && !allowed.contains(&value)
    {
        let options: Vec<String> = allowed.iter().map(|item| item.to_string()).collect();
        return Err(
            CliError::validation(format!("params.{key}: '{raw}' is not an allowed value"))
                .with_hint(format!(
                    "Allowed values for --{key}: {}",
                    options.join(", ")
                )),
        );
    }
    Ok(value)
}

/// Read `raw` as the schema's type; a union tries its types in declared order.
fn coerce_known(raw: &str, schema: &Value, key: &str) -> Result<Value, CliError> {
    if raw.trim() == "null" && allows_null(schema) {
        return Ok(Value::Null);
    }
    let types = flag_types(schema);
    if types.is_empty() {
        return Ok(parse_open(raw));
    }
    if let Some(value) = types.iter().find_map(|name| coerce_as(raw, name)) {
        return Ok(value);
    }
    let expected = types.join(" or ");
    let hints: Vec<String> = types.iter().map(|name| type_example(name, key)).collect();
    let mut hint = hints.join(" Or: ");
    // A JSON array/object flag that does not parse is most often mangled by shell quoting.
    if types.iter().any(|name| matches!(*name, "array" | "object")) {
        hint = format!("{hint} {QUOTING_HINT}");
    }
    Err(
        CliError::validation(format!("params.{key}: expected {expected}, got '{raw}'"))
            .with_hint(hint),
    )
}

fn coerce_as(raw: &str, name: &str) -> Option<Value> {
    let trimmed = raw.trim();
    match name {
        "boolean" => parse_bool(trimmed).map(Value::Bool),
        "integer" => trimmed.parse::<i64>().ok().map(Value::from),
        "number" => trimmed
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
            .and_then(serde_json::Number::from_f64)
            .map(Value::Number),
        "string" => Some(Value::String(raw.to_string())),
        "array" => serde_json::from_str::<Value>(raw)
            .ok()
            .filter(|value| value.is_array()),
        "object" => serde_json::from_str::<Value>(raw)
            .ok()
            .filter(|value| value.is_object()),
        _ => None,
    }
}

fn type_example(name: &str, key: &str) -> String {
    match name {
        "boolean" => format!("--{key} takes true/false (or 1/0, yes/no, on/off)."),
        "integer" => format!("--{key} takes a whole number, e.g. --{key} 4."),
        "number" => format!("--{key} takes a number, e.g. --{key} 0.5."),
        "array" => format!("--{key} takes a JSON array, e.g. --{key} '[0, 0, 0]'."),
        "object" => format!("--{key} takes a JSON object, e.g. --{key} '{{\"x\": 1}}'."),
        other => format!("--{key} takes a {other}."),
    }
}

fn parse_open(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
}

fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// The declared types other than null, in declared order; empty when the schema has no type.
fn flag_types(schema: &Value) -> Vec<&str> {
    match schema.get("type") {
        Some(Value::String(name)) if name != "null" => vec![name.as_str()],
        Some(Value::Array(names)) => names
            .iter()
            .filter_map(|name| name.as_str())
            .filter(|name| *name != "null")
            .collect(),
        _ => Vec::new(),
    }
}

fn allows_null(schema: &Value) -> bool {
    match schema.get("type") {
        Some(Value::String(name)) => name == "null",
        Some(Value::Array(names)) => names.iter().any(|name| name.as_str() == Some("null")),
        _ => branches(schema).any(allows_null),
    }
}

fn set_path(root: &mut Value, path: &[String], value: Value, key: &str) -> Result<(), CliError> {
    match path.split_first() {
        None => {
            *root = value;
            Ok(())
        }
        Some((segment, rest)) => {
            if let Ok(index) = segment.parse::<usize>() {
                match root {
                    Value::Array(array) => {
                        while array.len() <= index {
                            array.push(Value::Null);
                        }
                        if !rest.is_empty() && !array[index].is_object() {
                            array[index] = Value::Object(Map::new());
                        }
                        set_path(&mut array[index], rest, value, key)
                    }
                    _ => Err(CliError::validation(format!(
                        "--{key}: expected an array before index {segment}"
                    ))
                    .with_hint(format!(
                        "Index {segment} needs an array there: set the whole array with --json, or drop the index from --{key}."
                    ))),
                }
            } else {
                match root {
                    Value::Object(map) => {
                        if !rest.is_empty() && !map.contains_key(segment) {
                            map.insert(segment.clone(), Value::Object(Map::new()));
                        }
                        let entry = map
                            .entry(segment.clone())
                            .or_insert_with(|| Value::Object(Map::new()));
                        set_path(entry, rest, value, key)
                    }
                    _ => Err(CliError::validation(format!(
                        "--{key}: '{segment}' is not an object"
                    ))
                    .with_hint(format!(
                        "Set '{segment}' through an object: give the parent as a JSON object (--json) or drop '.{segment}' from --{key}."
                    ))),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ba_spec::schema::{CommandExample, CommandPlane};

    fn demo_spec() -> CommandSpec {
        CommandSpec {
            name: "demo.apply".into(),
            category: "demo".into(),
            summary: "Demo".into(),
            description: "Demo".into(),
            side_effects: "None".into(),
            cost_hint: "< 1 ms".into(),
            params_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "count": {"type": "integer"},
                    "factor": {"type": "number"},
                    "enabled": {"type": "boolean"},
                    "location": {"type": "array", "items": {"type": "number"}},
                    "metadata": {"type": "object"},
                    "dof": {
                        "type": "object",
                        "properties": {
                            "enabled": {"type": "boolean"},
                            "fstop": {"type": "number"}
                        },
                        "additionalProperties": false
                    }
                },
                "additionalProperties": false
            }),
            result_schema: json!({"type": "object", "properties": {}}),
            examples: vec![CommandExample {
                params: json!({}),
                note: "Demo".into(),
            }],
            mutating: false,
            scene_write: ba_spec::schema::SceneWrite::Never,
            returns_image: false,
            plane: CommandPlane::Scene,
        }
    }

    #[test]
    fn deprecated_names_validate_as_canonical_and_pass_through() {
        let spec = ba_spec::SpecRegistry::find_command("render.contact_sheet").unwrap();
        let params = coerce_params(&spec, &tokens(&["--preview_mode", "eevee_fast"])).unwrap();
        assert_eq!(
            params,
            json!({"preview_mode": "eevee_fast"}),
            "the daemon rewrites and warns"
        );
        let both = coerce_params(
            &spec,
            &tokens(&["--preview_mode", "eevee_fast", "--preset", "workbench"]),
        )
        .unwrap_err();
        assert!(
            both.message.contains("pass only 'preset'"),
            "{}",
            both.message
        );
        let wrong_type =
            coerce_params(&spec, &tokens(&["--json", r#"{"preview_mode": 3}"#])).unwrap_err();
        assert!(
            wrong_type.message.contains("params.preset"),
            "{}",
            wrong_type.message
        );
    }

    fn tokens(list: &[&str]) -> Vec<String> {
        list.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn coerces_types_and_dotted_keys() {
        let params = coerce_params(
            &demo_spec(),
            &tokens(&[
                "--name",
                "Hero",
                "--count",
                "4",
                "--factor",
                "-0.5",
                "--enabled",
                "true",
                "--location",
                "[1, 2, 3]",
                "--metadata",
                "{\"a\": 1}",
                "--dof.enabled",
                "false",
                "--dof.fstop",
                "2.8",
            ]),
        )
        .expect("coerce");
        assert_eq!(
            params,
            json!({
                "name": "Hero",
                "count": 4,
                "factor": -0.5,
                "enabled": true,
                "location": [1, 2, 3],
                "metadata": {"a": 1},
                "dof": {"enabled": false, "fstop": 2.8}
            })
        );
    }

    #[test]
    fn explicit_eevee_aliases_reach_device_admission() {
        let spec = ba_spec::SpecRegistry::find_command("render.frame").unwrap();
        for args in [
            tokens(&["--engine", "EEVEE"]),
            tokens(&["--engine=BLENDER_EEVEE_NEXT"]),
        ] {
            assert_eq!(
                coerce_params(&spec, &args).unwrap()["engine"],
                "BLENDER_EEVEE"
            );
        }
    }

    #[test]
    fn bare_boolean_flag() {
        let params = coerce_params(&demo_spec(), &tokens(&["--enabled"])).expect("bare bool");
        assert_eq!(params, json!({"enabled": true}));
    }

    #[test]
    fn rejects_bad_integer_and_unknown_flag() {
        let err = coerce_params(&demo_spec(), &tokens(&["--count", "4.5"])).expect_err("float");
        assert_eq!(err.code, "VALIDATION_ERROR");
        assert!(err.message.contains("count"));

        let err = coerce_params(&demo_spec(), &tokens(&["--unknown", "1"])).expect_err("unknown");
        assert_eq!(err.code, "VALIDATION_ERROR");
        assert!(err.message.contains("unknown"));
        // Scalar type errors are not quoting problems.
        assert!(!err.fix_hint.unwrap_or_default().contains("@params.json"));
    }

    #[test]
    fn json_parse_failures_point_at_json_files() {
        let quoting = |err: CliError| {
            err.fix_hint
                .unwrap_or_default()
                .contains("--json @params.json")
        };
        // Shell-stripped quotes in a JSON flag or --json text.
        let err = coerce_params(&demo_spec(), &tokens(&["--location", "[a, b]"])).unwrap_err();
        assert!(quoting(err));
        let err = coerce_params(&demo_spec(), &tokens(&["--json", "{width: 320}"])).unwrap_err();
        assert!(err.message.contains("invalid JSON"), "{err:?}");
        assert!(quoting(err));
        // A malformed file or stdin is not a quoting problem.
        let mut stdin = std::io::Cursor::new(b"{width: 320}".to_vec());
        let err = coerce_params_with_stdin(&demo_spec(), &tokens(&["--json", "-"]), &mut stdin)
            .unwrap_err();
        assert!(!quoting(err));
        let err = coerce_params(&demo_spec(), &tokens(&["--count", "x"])).unwrap_err();
        assert!(!quoting(err));
    }

    #[test]
    fn json_then_flags_override_deep() {
        let params = coerce_params(
            &demo_spec(),
            &tokens(&[
                "--json",
                "{\"count\": 1, \"dof\": {\"fstop\": 8}}",
                "--count",
                "2",
            ]),
        )
        .expect("merge");
        assert_eq!(params, json!({"count": 2, "dof": {"fstop": 8}}));
    }

    #[test]
    fn positional_maps_to_required_property() {
        let mut spec = demo_spec();
        spec.params_schema = json!({
            "type": "object",
            "properties": {"path": {"type": "string"}, "copy": {"type": "boolean"}},
            "required": ["path"],
            "additionalProperties": false
        });
        let params =
            coerce_params(&spec, &tokens(&["/tmp/a.blend", "--copy"])).expect("positional");
        assert_eq!(params, json!({"path": "/tmp/a.blend", "copy": true}));
    }

    #[test]
    fn missing_required_is_reported() {
        let mut spec = demo_spec();
        spec.params_schema = json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"],
            "additionalProperties": false
        });
        let err = coerce_params(&spec, &[]).expect_err("required");
        assert_eq!(err.code, "VALIDATION_ERROR");
        assert!(err.message.contains("path"));
    }

    #[test]
    fn enum_values_are_enforced() {
        let mut spec = demo_spec();
        spec.params_schema = json!({
            "type": "object",
            "properties": {"mode": {"type": "string", "enum": ["a", "b"]}},
            "additionalProperties": false
        });
        let err = coerce_params(&spec, &tokens(&["--mode", "c"])).expect_err("enum");
        assert_eq!(err.code, "VALIDATION_ERROR");
        assert!(err.message.contains("mode"));
    }

    #[test]
    fn bloom_accepts_a_flag_or_options_without_swallowing_the_next_flag() {
        let spec = ba_spec::SpecRegistry::find_command("render.frame").unwrap();
        for (args, expected) in [
            (
                vec!["--bloom", "--samples", "1"],
                json!({"bloom":true,"samples":1}),
            ),
            (vec!["--bloom", "false"], json!({"bloom":false})),
            (
                vec!["--bloom", r#"{"size":7}"#],
                json!({"bloom":{"size":7}}),
            ),
        ] {
            assert_eq!(coerce_params(&spec, &tokens(&args)).unwrap(), expected);
        }
    }

    #[test]
    fn farm_calibration_is_a_sequence_only_cli_alias() {
        let spec = ba_spec::SpecRegistry::find_command("render.sequence").unwrap();
        for mode in ["default", "strict", "off"] {
            let p = coerce_params(
                &spec,
                &tokens(&["--out_dir", "test", "--farm-calibration", mode]),
            )
            .unwrap();
            assert_eq!(p["farm_calibration"], mode);
        }
        assert!(
            coerce_params(
                &spec,
                &tokens(&["--out_dir", "test", "--farm-calibration", "loose"])
            )
            .is_err()
        );
    }

    #[test]
    fn render_sequence_farm_remote_is_an_opt_in_placement() {
        let spec = ba_spec::SpecRegistry::find_command("render.sequence").unwrap();
        for mode in ["shared", "remote"] {
            let p = coerce_params(&spec, &tokens(&["--out_dir", "test", "--farm", mode])).unwrap();
            assert_eq!(p["farm"], mode);
        }
        for refused in ["local", "split", "auto", "REMOTE"] {
            assert!(
                coerce_params(&spec, &tokens(&["--out_dir", "test", "--farm", refused])).is_err(),
                "{refused}"
            );
        }
        assert!(
            coerce_params(&spec, &tokens(&["--out_dir", "test"])).unwrap()["farm"].is_null(),
            "shared stays the default without a value on the wire"
        );
    }

    #[test]
    fn render_frame_farm_is_an_opt_in_placement() {
        let spec = ba_spec::SpecRegistry::find_command("render.frame").unwrap();
        for mode in ["local", "remote", "split", "auto"] {
            let p = coerce_params(&spec, &tokens(&["--farm", mode])).unwrap();
            assert_eq!(p["farm"], mode);
        }
        assert!(coerce_params(&spec, &tokens(&["--farm", "cloud"])).is_err());
        assert!(coerce_params(&spec, &tokens(&["--farm", "AUTO"])).is_err());
        assert!(
            coerce_params(&spec, &tokens(&["--frame", "1"])).unwrap()["farm"].is_null(),
            "local stays the default without a value on the wire"
        );
    }

    #[test]
    fn a_hyphenated_flag_names_its_snake_case_parameter() {
        let spec = ba_spec::SpecRegistry::find_command("script.run").unwrap();
        let err = coerce_params(&spec, &tokens(&["--max-heap-mb", "64"])).unwrap_err();
        assert_eq!(
            err.message,
            "params.max-heap-mb: unknown parameter (command flags use snake_case: did you mean max_heap_mb?)"
        );
        let hint = err.fix_hint.clone().unwrap_or_default();
        assert!(
            hint.contains("command flags use snake_case: did you mean --max_heap_mb?"),
            "{err:?}"
        );
        // --module-paths is the same typo: --module_paths is the one spelling.
        let err = coerce_params(&spec, &tokens(&["--module-paths", "kit"])).unwrap_err();
        let hint = err.fix_hint.clone().unwrap_or_default();
        assert!(hint.contains("did you mean --module_paths?"), "{err:?}");
    }

    #[test]
    fn an_unknown_flag_lists_every_parameter_the_given_ones_included() {
        let spec = ba_spec::SpecRegistry::find_command("session.open").unwrap();
        let err = coerce_params(
            &spec,
            &tokens(&["--path", "/tmp/a.blend", "--allow_scripts", "true"]),
        )
        .unwrap_err();
        let hint = err.fix_hint.clone().unwrap_or_default();
        let details = err.details.clone().unwrap_or_default();
        let accepted: Vec<&str> = details["fix"]["accepted"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap())
            .collect();
        assert!(accepted.contains(&"path"), "{err:?}");
        assert!(
            hint.ends_with(&format!("Its parameters: {}", accepted.join(", "))),
            "{err:?}"
        );
    }

    #[test]
    fn an_unknown_flag_does_not_suggest_a_parameter_already_given() {
        let spec = ba_spec::SpecRegistry::find_command("render.frame").unwrap();
        let err = coerce_params(
            &spec,
            &tokens(&["--path", "/tmp/a.png", "--pathh", "/tmp/b.png"]),
        )
        .unwrap_err();
        // pathh is no spelling of a parameter not yet given: no "did you mean path".
        assert_eq!(err.message, "params.pathh: unknown parameter");

        let spec = ba_spec::SpecRegistry::find_command("scene.object_inspect").unwrap();
        let err = coerce_params(&spec, &tokens(&["--framez", "10"])).unwrap_err();
        assert!(
            err.message.ends_with("(did you mean frame or frames?)"),
            "{}",
            err.message
        );
    }
}
