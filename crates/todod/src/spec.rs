//! Holds the API to `api/openapi.yaml`. Every request made by the tests in
//! `api.rs` goes through `check`, so a test that covers new behavior also
//! finds a spec that wasn't updated.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde_json::{Value, json};

use crate::api::{Answer, ROUTES, route};

fn folder() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../api")
}

/// The spec, made strict: clients must ignore fields they don't know, but here
/// one that isn't written down is a mistake.
fn spec() -> &'static Value {
    static SPEC: OnceLock<Value> = OnceLock::new();
    SPEC.get_or_init(|| {
        let text = std::fs::read_to_string(folder().join("openapi.yaml")).unwrap();
        let mut spec = serde_yaml_ng::from_str(&text).unwrap();
        close(&mut spec);
        spec
    })
}

fn close(v: &mut Value) {
    match v {
        Value::Object(o) => {
            if o.get("type") == Some(&json!("object")) {
                o.insert("additionalProperties".into(), json!(false));
            }
            o.values_mut().for_each(close);
        }
        Value::Array(a) => a.iter_mut().for_each(close),
        _ => {}
    }
}

/// Follows a `$ref`, if that's what this is.
fn resolve(v: &'static Value) -> &'static Value {
    match v["$ref"].as_str() {
        Some(r) => spec().pointer(&r[1..]).unwrap_or_else(|| panic!("{r}")),
        None => v,
    }
}

fn conforms(schema: &Value, value: &Value, what: &str) {
    let mut schema = schema.clone();
    // Where its references point to.
    schema["components"] = spec()["components"].clone();
    let schema = jsonschema::draft202012::new(&schema).unwrap();
    let problems: Vec<String> = schema
        .iter_errors(value)
        .map(|e| format!("{} at {}", e, e.instance_path()))
        .collect();
    assert!(
        problems.is_empty(),
        "{what} isn't as in api/openapi.yaml: {problems:#?}\n{value:#}"
    );
}

fn operation(method: &str, pattern: &str) -> &'static Value {
    &spec()["paths"][pattern][method.to_lowercase()]
}

fn answer_schema(op: &'static Value, status: u16) -> &'static Value {
    let responses = &op["responses"];
    let response = match &responses[status.to_string()] {
        Value::Null => &responses["default"],
        r => r,
    };
    &resolve(response)["content"]["application/json"]["schema"]
}

/// Checks an answer, and the request too if it was accepted.
pub fn check(method: &str, path: &str, body: &[u8], (status, answer): &Answer) {
    let Some((_, pattern)) = route(method, path) else {
        assert_eq!(*status, 404);
        return conforms(&json!({"$ref": "#/components/schemas/Error"}), answer, path);
    };
    let op = operation(method, pattern);
    let what = format!("the {status} answer of {method} {path}");
    // `http.rs` sends nothing as {}.
    let answer = match answer {
        Value::Null => &json!({}),
        a => a,
    };
    let schema = answer_schema(op, *status);
    assert!(schema.is_object(), "{what} isn't in the spec");
    conforms(schema, answer, &what);
    let request = &op["requestBody"]["content"]["application/json"]["schema"];
    if *status == 200 && request.is_object() {
        let body = serde_json::from_slice(body).unwrap();
        conforms(request, &body, &format!("the body of {method} {path}"));
    }
}

/// For an answer that `http.rs` gave itself.
pub fn check_named(schema: &str, value: &Value) {
    let schema = json!({"$ref": format!("#/components/schemas/{schema}")});
    conforms(&schema, value, "an answer");
}

/// Every operation: method, path, description.
fn operations() -> Vec<(String, String, &'static Value)> {
    let mut all = Vec::new();
    for (path, item) in spec()["paths"].as_object().unwrap() {
        for (method, op) in item.as_object().unwrap() {
            if method != "parameters" {
                all.push((method.to_uppercase(), path.clone(), op));
            }
        }
    }
    all
}

#[test]
fn the_spec_has_every_endpoint_and_no_others() {
    let written: BTreeSet<_> = operations().into_iter().map(|(m, p, _)| (m, p)).collect();
    let real = ROUTES.iter().map(|(m, p)| (m.to_string(), p.to_string()));
    assert_eq!(written, real.collect());
}

#[test]
fn every_example_is_used_and_right() {
    let mut used = BTreeSet::new();
    for (method, path, op) in operations() {
        for (status, response) in op["responses"].as_object().unwrap() {
            let content = &resolve(response)["content"]["application/json"];
            for (_, example) in content["examples"].as_object().into_iter().flatten() {
                let file = example["externalValue"].as_str().unwrap();
                let text = std::fs::read_to_string(folder().join(file)).unwrap();
                let value = serde_json::from_str(&text).unwrap();
                conforms(
                    &content["schema"],
                    &value,
                    &format!("{file} ({method} {path} {status})"),
                );
                used.insert(file.to_string());
            }
        }
    }
    let there = std::fs::read_dir(folder().join("examples")).unwrap();
    let there = there.map(|f| format!("examples/{}", f.unwrap().file_name().to_string_lossy()));
    assert_eq!(used, there.collect());
}

#[test]
fn an_undocumented_field_is_noticed() {
    let changed = |answer: Value| {
        std::panic::catch_unwind(|| check("GET", "/v1/config", b"", &(200, answer))).is_err()
    };
    let text = std::fs::read_to_string(folder().join("examples/config.json")).unwrap();
    let good: Value = serde_json::from_str(&text).unwrap();
    assert!(!changed(good.clone()));
    let mut extra = good.clone();
    extra["features"]["skins"] = json!({});
    assert!(changed(extra), "an extra one, deep inside");
    let mut missing = good;
    missing.as_object_mut().unwrap().remove("time_zone");
    assert!(changed(missing), "a missing one");
}
