//! Reads where an Alembic project keeps its revisions from its `alembic.ini`, statically.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use super::MigrationError;

/// The `[alembic]` settings of an `alembic.ini` that locate its revisions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlembicConfig {
    ini: PathBuf,
    /// Version locations, with `%(here)s` replaced by the directory of the ini file.
    locations: Vec<String>,
    /// `recursive_version_locations = true`.
    pub recursive: bool,
}

impl AlembicConfig {
    /// Reads the `[alembic]` section of `ini`.
    ///
    /// The versions directory is the single `version_locations` entry when there is one, otherwise
    /// `<script_location>/versions`. Without `script_location`, an ini in a subdirectory is
    /// Flask-Migrate's `migrations/alembic.ini`, whose script location is that directory; Alembic
    /// itself fails on such an ini at the root, or reads `script_location` from `pyproject.toml`.
    /// `%(here)s` is the ini's directory as given in `ini`, so relative paths stay relative.
    ///
    /// # Errors
    ///
    /// [`MigrationError::Io`] when the file cannot be read, [`MigrationError::InvalidMetadata`]
    /// when a value uses an interpolation other than `%(here)s` and `%%`.
    pub fn read(ini: &Path) -> Result<Self, MigrationError> {
        let text = fs::read_to_string(ini).map_err(|err| {
            MigrationError::Io(std::io::Error::new(
                err.kind(),
                format!("{}: {err}", ini.display()),
            ))
        })?;
        Self::parse(ini, &text)
    }

    fn parse(ini: &Path, text: &str) -> Result<Self, MigrationError> {
        let here_str = ini
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map_or_else(|| ".".to_owned(), |p| p.to_string_lossy().into_owned());
        let in_subdir = ini
            .parent()
            .is_some_and(|p| p.components().any(|c| c != Component::CurDir));
        let section = alembic_section(text);
        let get = |key: &str| -> Result<Option<String>, MigrationError> {
            section
                .get(key)
                .map(|raw| interpolate(raw, &here_str, ini))
                .transpose()
                .map(|v| v.filter(|v| !v.is_empty()))
        };
        // Alembic compares the ini value with "true" exactly (`get_alembic_boolean_option`).
        let recursive = get("recursive_version_locations")?.as_deref() == Some("true");
        // Split on every separator Alembic's `path_separator` may name: an entry that needs one of
        // them inside a path is reported as several locations and asks for `--out`.
        let locations = if let Some(list) = get("version_locations")? {
            list.split([',', ' ', '\n', ':', ';'])
                .filter(|p| !p.is_empty())
                .map(str::to_owned)
                .collect()
        } else {
            let script = get("script_location")?.or_else(|| in_subdir.then(|| here_str.clone()));
            script
                .map(|s| format!("{s}/versions"))
                .into_iter()
                .collect()
        };
        Ok(Self {
            ini: ini.to_path_buf(),
            locations,
            recursive,
        })
    }

    /// The single versions directory, `./` components removed.
    ///
    /// # Errors
    ///
    /// [`MigrationError::InvalidMetadata`] when there are several locations or a
    /// `package:resource` location.
    pub fn versions_dir(&self) -> Result<PathBuf, MigrationError> {
        let ini = self.ini.display();
        let location = match self.locations.as_slice() {
            [one] => one,
            [] => {
                return Err(MigrationError::InvalidMetadata(format!(
                    "{ini} sets no script_location (Alembic may read it from pyproject.toml); pass --out <versions directory>"
                )));
            }
            several => {
                return Err(MigrationError::InvalidMetadata(format!(
                    "{ini} names several version locations ({}); pass --out <versions directory>",
                    several.join(", ")
                )));
            }
        };
        if location.contains(':') && !Path::new(location).is_absolute() {
            return Err(MigrationError::InvalidMetadata(format!(
                "{ini} names the package resource `{location}`; pass --out <versions directory>"
            )));
        }
        let dir: PathBuf = Path::new(location)
            .components()
            .filter(|c| *c != Component::CurDir)
            .collect();
        Ok(if dir.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            dir
        })
    }
}

/// The keys of the `[alembic]` section, as Python's `configparser` reads them: lowercase keys,
/// `=` or `:` delimiters, full-line `#` and `;` comments, indented continuation lines, section
/// headers followed by other text.
fn alembic_section(text: &str) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    let mut in_section = false;
    let mut last: Option<String> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(['#', ';']) {
            continue;
        }
        // An indented line continues the previous value; with none, it is a key, as in configparser.
        if line.starts_with([' ', '\t'])
            && let Some(value) = last.as_ref().and_then(|key| values.get_mut(key))
        {
            let value: &mut String = value;
            value.push('\n');
            value.push_str(trimmed);
            continue;
        }
        last = None;
        if let Some(name) = section_header(trimmed) {
            in_section = name == "alembic";
        } else if in_section && let Some(at) = trimmed.find(['=', ':']) {
            let key = trimmed[..at].trim().to_lowercase();
            values.insert(key.clone(), trimmed[at + 1..].trim().to_owned());
            last = Some(key);
        }
    }
    values
}

/// The name of the section a stripped line opens, as configparser's `SECTCRE`
/// (`\[(?P<header>.+)\]`) matches it from the start of the line: the name runs to the last `]`
/// and is not empty, and text after that `]`, such as a comment, does not stop the match (F-046).
fn section_header(line: &str) -> Option<&str> {
    let rest = line.strip_prefix('[')?;
    rest.rfind(']')
        .map(|end| &rest[..end])
        .filter(|name| !name.is_empty())
}

fn interpolate(raw: &str, here: &str, ini: &Path) -> Result<String, MigrationError> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some(tail) = rest.strip_prefix("%%") {
            out.push('%');
            rest = tail;
        } else if let Some(tail) = rest.strip_prefix("%(here)s") {
            out.push_str(here);
            rest = tail;
        } else {
            return Err(MigrationError::InvalidMetadata(format!(
                "{}: unsupported interpolation in `{raw}`; pass --out <versions directory>",
                ini.display()
            )));
        }
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::AlembicConfig;

    /// `ini path | [alembic] keys (\n for a newline) | versions directory or part of the error`
    const CASES: &str = r"
        alembic.ini | script_location = %(here)s/alembic | alembic/versions
        alembic.ini | script_location: db\n[x]\nscript_location = x | db/versions
        alembic.ini | script_location = a\nversion_locations = %(here)s/v | v
        migrations/alembic.ini | # Flask-Migrate has no script_location | migrations/versions
        ./alembic.ini | sqlalchemy.url = x | sets no script_location (Alembic may read it from pyproject
        alembic.ini | \n  script_location = db | db/versions
        app/alembic.ini | script_location = %(here)s/db | app/db/versions
        alembic.ini | script_location = 100%%/a | 100%/a/versions
        alembic.ini | version_locations = /srv/v | /srv/v
        alembic.ini | version_locations = a b,c | several version locations (a, b, c)
        alembic.ini | version_locations =\n  x\n  y:z | several version locations (x, y, z)
        alembic.ini | script_location = app:db | package resource `app:db/versions`
        alembic.ini | script_location = %(root)s/a | unsupported interpolation
        alembic.ini | script_location = a\n[post_write_hooks] ; formatting\nversion_locations = b | a/versions
        alembic.ini | script_location = a\n[x] # c\nscript_location = b | a/versions
        alembic.ini | script_location = a\n[alembic]]\nscript_location = b | a/versions";

    #[test]
    fn reads_the_versions_directory_like_alembic() {
        for case in CASES.lines().filter(|l| !l.trim().is_empty()) {
            let [ini, keys, expected] = [0, 1, 2].map(|i| case.split(" | ").nth(i).unwrap().trim());
            let text = format!("[alembic]\n{}\n", keys.replace(r"\n", "\n"));
            match AlembicConfig::parse(Path::new(ini), &text).and_then(|c| c.versions_dir()) {
                Ok(dir) => assert_eq!(dir, Path::new(expected), "{case}"),
                // Expected errors are phrases; a bare path must be read, not merely named.
                Err(err) => assert!(
                    expected.contains(' ') && err.to_string().contains(expected),
                    "{case}: {err}"
                ),
            }
        }

        let recursive = |text| {
            AlembicConfig::parse(Path::new("a.ini"), text)
                .unwrap()
                .recursive
        };
        assert!(recursive("[alembic]\nrecursive_version_locations = true"));
        assert!(!recursive("[alembic]\nrecursive_version_locations = TRUE"));
        assert!(!recursive("[alembic]\nscript_location = alembic"));
        assert!(!recursive("[x]\nrecursive_version_locations = yes"));
        // configparser's SECTCRE `\[(?P<header>.+)\]` is matched, not fullmatched: text after
        // the `]` does not stop a line from being a section header (F-046).
        let dir = |text| {
            AlembicConfig::parse(Path::new("alembic.ini"), text)
                .and_then(|c| c.versions_dir())
                .unwrap()
        };
        assert_eq!(
            dir("[alembic] # main\nscript_location = a"),
            Path::new("a/versions")
        );
    }

    /// F-047 (e): configparser keeps an indented line after a blank or comment line in the value
    /// (Python 3.13: `version_locations = a\n\n  b` gives `'a\n\nb'`).
    #[test]
    fn continues_a_value_across_blank_and_comment_lines() {
        for keys in [
            "version_locations = a\n\n  b",
            "version_locations = a\n# c\n  b",
        ] {
            let text = format!("[alembic]\n{keys}\n");
            let err = AlembicConfig::parse(Path::new("alembic.ini"), &text)
                .and_then(|c| c.versions_dir())
                .expect_err(keys);
            assert!(
                err.to_string().contains("several version locations (a, b)"),
                "{keys:?}: {err}"
            );
        }
    }
}
