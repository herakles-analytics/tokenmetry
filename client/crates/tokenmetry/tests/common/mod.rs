#![allow(dead_code)]

use std::path::PathBuf;
use tokenmetry::config::Project;

pub fn projects() -> Vec<Project> {
    vec![
        Project { id: "acme-web".into(), paths: vec![PathBuf::from("/src/acme")] },
        Project { id: "acme-billing".into(), paths: vec![PathBuf::from("/src/acme/billing")] },
        Project { id: "other".into(), paths: vec![PathBuf::from("/src/other")] },
    ]
}

pub fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}
