//! The CI job `alembic` installs only hash-pinned Python packages, dependencies included (F-048).

use std::{fs, path::Path};

fn read(path: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");
    fs::read_to_string(root.join(path)).unwrap_or_else(|err| panic!("{path}: {err}"))
}

/// The logical lines of `text` with backslash continuations joined, blank and comment lines dropped.
fn logical_lines(text: &str) -> Vec<String> {
    text.replace("\\\n", " ")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

/// `name==version` of a requirement line, the name normalized and without extras.
fn pin(requirement: &str) -> String {
    let spec = requirement.split([' ', ';']).next().unwrap_or_default();
    let (name, version) = spec
        .split_once("==")
        .unwrap_or_else(|| panic!("not pinned with ==: {requirement}"));
    let name = name.split('[').next().unwrap_or_default();
    format!("{}=={version}", name.to_lowercase().replace('_', "-"))
}

#[test]
fn installs_python_packages_only_with_require_hashes() {
    let workflow = read(".github/workflows/ci.yml");
    let installs: Vec<String> = logical_lines(&workflow)
        .into_iter()
        .filter(|line| line.contains("pip install") || line.contains("pip\" install"))
        .collect();
    assert!(
        !installs.is_empty(),
        "the alembic job installs its packages with pip"
    );
    for install in installs {
        assert!(
            install.contains("--require-hashes")
                && install.contains("-r .github/alembic-requirements.txt"),
            "pip install without hashes: {install}"
        );
    }
}

#[test]
fn requirements_pin_every_package_with_its_hashes() {
    let locked = logical_lines(&read(".github/alembic-requirements.txt"));
    for requirement in &locked {
        let hashes = requirement.matches("--hash=sha256:").count();
        assert!(hashes > 0, "no hash: {requirement}");
    }
    let pins: Vec<String> = locked.iter().map(|r| pin(r)).collect();
    let wanted = logical_lines(&read(".github/alembic-requirements.in"));
    assert_eq!(wanted.len(), 6, "the six packages of the job");
    for requirement in wanted {
        let pin = pin(&requirement);
        assert!(
            pins.contains(&pin),
            "{pin} is not in alembic-requirements.txt"
        );
    }
    for dependency in ["mako", "werkzeug", "psycopg-binary", "typing-extensions"] {
        let prefix = format!("{dependency}==");
        assert!(
            pins.iter().any(|p| p.starts_with(&prefix)),
            "{dependency} is not pinned"
        );
    }
}
