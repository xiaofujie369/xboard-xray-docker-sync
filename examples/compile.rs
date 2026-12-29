//! Used by tests/differential.py: one JSON case per input line, one config per output line.
use serde_json::{json, Value};
use std::io::BufRead;
use xbr::compile::*;

fn main() {
    for line in std::io::stdin().lock().lines() {
        let case: Value = serde_json::from_str(&line.unwrap()).unwrap();
        println!("{}", run(&case).unwrap_or_else(|e| json!({"error": e})));
    }
}

fn run(case: &Value) -> xbr::Result<Value> {
    let dir = case["cert_dir"].as_str().unwrap();
    let opt = Options {
        cert_dir: dir.as_ref(),
        panel_routes: true,
        panel_dns: true,
        panel_default_dns: case["default_dns"].as_bool().unwrap(),
    };
    let (mut nodes, mut users) = (vec![], vec![]);
    for n in case["nodes"].as_array().unwrap() {
        let (id, proto) = (n["id"].as_str().unwrap(), Proto::parse(n["type"].as_str().unwrap())?);
        nodes.push(compile_node(id, proto, n["config"].to_string().as_bytes(), &opt)?);
        users.push(parse_users(n["user"].to_string().as_bytes(), id, proto)?);
    }
    let rt = Runtime { error_log: "/var/log/xray/error.log", access_log: Some("/var/log/xray/access.log"), buffer_kb: None };
    let mut out = vec![];
    render(&mut out, &skeleton(&nodes, &rt)?, &nodes, &users).unwrap();
    Ok(json!({"text": String::from_utf8(out).unwrap()}))
}
