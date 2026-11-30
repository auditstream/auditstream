//! Every file of the specification names the version that `spec/README.md` declares.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

fn spec_dir() -> PathBuf {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .map_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")), PathBuf::from)
        .join("../..")
        .join("spec")
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()))
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&read(path))
        .unwrap_or_else(|err| panic!("parse {}: {err}", path.display()))
}

fn files(dir: &Path, extension: &str) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("read {}: {err}", dir.display()))
        .map(|entry| entry.expect("read directory entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == extension))
        .collect();
    found.sort();
    assert!(
        !found.is_empty(),
        "no .{extension} file in {}",
        dir.display()
    );
    found
}

/// The version in `**Version:** X.Y.Z (tag: ...)` of `spec/README.md`.
pub(crate) fn declared_version() -> String {
    let readme = read(&spec_dir().join("README.md"));
    let version = readme
        .lines()
        .find_map(|line| line.strip_prefix("**Version:** "))
        .and_then(|rest| rest.split_whitespace().next())
        .expect("spec/README.md declares a version");
    assert!(
        readme.contains(&format!("**Version:** {version} (tag: `spec-v{version}`)")),
        "spec/README.md names the tag of its version"
    );
    version.to_owned()
}

#[test]
fn every_page_names_the_declared_version() {
    let version = declared_version();
    let header = format!("**Spec version:** {version} (tag: `spec-v{version}`)");

    let mut pages: Vec<PathBuf> = files(&spec_dir(), "md")
        .into_iter()
        .filter(|path| {
            !["AGENTS.md", "CHANGELOG.md", "README.md", "compliance.md"]
                .iter()
                .any(|name| path.ends_with(name))
        })
        .collect();
    pages.push(spec_dir().join("conformance/README.md"));

    for page in pages {
        assert!(
            read(&page).lines().any(|line| line == header),
            "{} has no line `{header}`",
            page.display()
        );
    }

    let changelog = read(&spec_dir().join("CHANGELOG.md"));
    assert!(
        changelog
            .lines()
            .any(|line| line.starts_with(&format!("## [{version}] - "))),
        "spec/CHANGELOG.md has no section for {version}"
    );
}

#[test]
fn every_fixture_and_schema_names_the_declared_version() {
    let version = declared_version();
    let conformance = spec_dir().join("conformance");

    for dir in ["transport", "capture"] {
        for path in files(&conformance.join(dir), "json") {
            assert_eq!(
                read_json(&path)["spec"],
                Value::from(version.as_str()),
                "spec field of {}",
                path.display()
            );
        }
    }

    let fixture_schema = conformance.join("fixture.schema.json");
    assert_eq!(
        read_json(&fixture_schema)["properties"]["spec"]["const"],
        Value::from(version.as_str()),
        "spec const of {}",
        fixture_schema.display()
    );

    let mut schemas = files(&spec_dir().join("schemas"), "json");
    schemas.push(fixture_schema);
    for path in schemas {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("schema file name");
        let schema = read_json(&path);
        assert_eq!(
            schema["$id"],
            Value::from(format!(
                "https://auditstream.dev/schemas/spec/{version}/{name}"
            )),
            "$id of {}",
            path.display()
        );
        assert!(
            schema["description"]
                .as_str()
                .is_some_and(|text| text.contains(&version)),
            "description of {} names {version}",
            path.display()
        );
    }
}

#[test]
fn the_compliance_matrix_declares_the_version_for_the_engine() {
    let version = declared_version();
    let matrix = read(&spec_dir().join("compliance.md"));
    for column in ["engine SQL", "engine Rust"] {
        assert!(
            matrix.contains(&format!("| {column} (`{version}`) |")),
            "spec/compliance.md declares {version} for {column}"
        );
    }
}
