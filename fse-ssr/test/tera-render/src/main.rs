//! Reads `[{ "template": "...", "context": {...} }, ...]` as JSON on stdin and
//! prints `[{ "ok": "<output>" } | { "error": "<message>" }, ...]`: each
//! template rendered the way the framework renders a theme page (Tera 1.20,
//! autoescape on every template).

use std::io::Read;

use serde_json::{json, Value};
use tera::{Context, Tera};

fn chain(err: &tera::Error) -> String {
    let mut msg = err.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(cause) = source {
        msg.push_str(": ");
        msg.push_str(&cause.to_string());
        source = cause.source();
    }
    msg
}

fn render(template: &str, context: &Value) -> Value {
    let mut tera = Tera::default();
    tera.autoescape_on(vec![""]);
    if let Err(err) = tera.add_raw_template("page", template) {
        return json!({ "error": chain(&err) });
    }
    let context = match Context::from_value(context.clone()) {
        Ok(context) => context,
        Err(err) => return json!({ "error": chain(&err) }),
    };
    match tera.render("page", &context) {
        Ok(out) => json!({ "ok": out }),
        Err(err) => json!({ "error": chain(&err) }),
    }
}

fn main() {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).expect("read stdin");
    let jobs: Vec<Value> = serde_json::from_str(&input).expect("JSON array on stdin");
    let results: Vec<Value> = jobs
        .iter()
        .map(|job| render(job["template"].as_str().unwrap_or_default(), &job["context"]))
        .collect();
    println!("{}", Value::Array(results));
}
