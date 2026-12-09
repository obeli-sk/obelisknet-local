//! The SQL integration table of app.toml, `[cloud.integrations.<name>]` with `type = "sql"`, and
//! its refinery-compatible migration files. No runtime, so it builds for WASM.
use anyhow::{Context as _, Result, bail, ensure};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::hash::{Hash as _, Hasher as _};

pub const KIND: &str = "sql";
/// refinery's history table, shared so refinery and this runner can migrate the same database.
pub const HISTORY_TABLE: &str = "refinery_schema_history";
/// Total size of the files an app.toml may reference.
pub const MAX_FILES_BYTES: usize = 1 << 20;

/// The only SQL integration of an app.toml.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Integration {
    pub name: String,
    /// Directory of the migration files, relative to app.toml and normalized.
    pub migrations: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SqlToml {
    migrations: Option<FileRef>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileRef {
    dir: String,
}

/// The SQL integration of an app.toml as JSON.
pub fn integration(app: &serde_json::Value) -> Result<Option<Integration>> {
    let mut sql = app["cloud"]["integrations"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, table)| table["type"] == KIND);
    let Some((name, table)) = sql.next() else {
        return Ok(None);
    };
    if let Some((other, _)) = sql.next() {
        bail!("Only one sql integration is allowed, found `{name}` and `{other}`");
    }
    let table = table
        .as_object()
        .with_context(|| format!("Cloud integration `{name}` is not a table"))?;
    let settings: serde_json::Map<_, _> = table
        .iter()
        .filter(|(key, _)| *key != "type" && *key != "env")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let settings: SqlToml = serde_json::from_value(settings.into())
        .map_err(|err| anyhow::anyhow!("Cloud integration `{name}`: {err}"))?;
    let migrations = settings
        .migrations
        .map(|reference| {
            normalize(&reference.dir)
                .with_context(|| format!("Cloud integration `{name}`: migrations"))
        })
        .transpose()?;
    Ok(Some(Integration {
        name: name.clone(),
        migrations,
    }))
}

/// A path relative to app.toml without `.`, `..` or empty segments.
pub fn normalize(path: &str) -> Result<String> {
    ensure!(
        !path.starts_with('/') && !path.contains('\\'),
        "`{path}` must be a relative path"
    );
    let segments: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect();
    ensure!(!segments.is_empty(), "`{path}` names no file");
    ensure!(
        !segments.contains(&".."),
        "`{path}` must not leave the app.toml directory"
    );
    Ok(segments.join("/"))
}

/// A migration file `V{version}__{name}.sql`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Migration {
    pub version: i32,
    pub name: String,
    pub sql: String,
}

impl Migration {
    pub fn new(file_name: &str, sql: String) -> Result<Self> {
        let parsed = file_name
            .strip_suffix(".sql")
            .and_then(|stem| stem.strip_prefix('V'))
            .and_then(|rest| rest.split_once("__"))
            .and_then(|(version, name)| {
                let valid = !version.is_empty()
                    && version.bytes().all(|b| b.is_ascii_digit())
                    && !name.is_empty()
                    && name.chars().all(|c| c.is_alphanumeric() || c == '_');
                valid
                    .then(|| version.parse().ok())
                    .flatten()
                    .map(|version| (version, name))
            });
        let Some((version, name)) = parsed else {
            bail!("Migration `{file_name}` is not named `V{{version}}__{{name}}.sql`");
        };
        Ok(Self {
            version,
            name: name.to_owned(),
            sql,
        })
    }

    /// refinery's checksum, as its history table stores it.
    pub fn checksum(&self) -> String {
        let mut hasher = siphasher::sip::SipHasher13::new();
        self.name.hash(&mut hasher);
        self.version.hash(&mut hasher);
        self.sql.hash(&mut hasher);
        hasher.finish().to_string()
    }
}

impl std::fmt::Display for Migration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "V{}__{}", self.version, self.name)
    }
}

/// The migrations among `files` (paths relative to app.toml) directly in `dir`, by version.
pub fn migrations(dir: &str, files: &BTreeMap<String, String>) -> Result<Vec<Migration>> {
    let prefix = format!("{dir}/");
    let mut migrations = files
        .iter()
        .filter_map(|(path, sql)| {
            let file_name = path.strip_prefix(&prefix)?;
            (!file_name.contains('/') && file_name.ends_with(".sql"))
                .then(|| Migration::new(file_name, sql.clone()))
        })
        .collect::<Result<Vec<_>>>()?;
    migrations.sort_by_key(|migration| migration.version);
    if let Some(pair) = migrations
        .windows(2)
        .find(|pair| pair[0].version == pair[1].version)
    {
        bail!("Migrations {} and {} share a version", pair[0], pair[1]);
    }
    Ok(migrations)
}

/// A row of the history table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub version: i32,
    pub name: String,
    pub checksum: String,
}

/// The migrations to apply. `known` must be a prefix of the applied history, with equal names
/// and checksums: applied versions newer than every known one belong to a newer configuration.
pub fn pending<'a>(applied: &[Applied], known: &'a [Migration]) -> Result<Vec<&'a Migration>> {
    let newest_known = known.iter().map(|m| m.version).max();
    for app in applied {
        match known.iter().find(|m| m.version == app.version) {
            Some(migration) => ensure!(
                migration.name == app.name && migration.checksum() == app.checksum,
                "Applied migration V{}__{} differs from {migration}: applied migrations must not change",
                app.version,
                app.name
            ),
            None => ensure!(
                newest_known.is_none_or(|newest| app.version > newest),
                "Applied migration V{}__{} is missing",
                app.version,
                app.name
            ),
        }
    }
    let current = applied.iter().map(|app| app.version).max();
    let mut pending = Vec::new();
    for migration in known {
        let is_applied = applied.iter().any(|app| app.version == migration.version);
        if !is_applied {
            ensure!(
                current.is_none_or(|current| migration.version > current),
                "Migration {migration} is older than the applied version {}",
                current.unwrap_or_default()
            );
            pending.push(migration);
        }
    }
    Ok(pending)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn migration(file_name: &str) -> Migration {
        Migration::new(file_name, format!("-- {file_name}")).unwrap()
    }

    fn applied(migration: &Migration) -> Applied {
        Applied {
            version: migration.version,
            name: migration.name.clone(),
            checksum: migration.checksum(),
        }
    }

    #[test]
    fn checksum_matches_refinery() {
        // As refinery-core 0.10 computes it for `V1__init.sql` containing `CREATE TABLE t(x);\n`.
        let migration = Migration::new("V1__init.sql", "CREATE TABLE t(x);\n".into()).unwrap();
        assert_eq!(migration.checksum(), "592166534743997381");
    }

    #[test]
    fn integration_reads_the_migrations_directory() {
        let app = json!({"cloud": {"integrations": {
            "db": {"type": "sql", "env": "DATABASE_URL", "migrations": {"dir": "./db//migrations/"}},
            "llm": {"type": "llm", "env": "LLM_BASE_URL"},
        }}});
        assert_eq!(
            integration(&app).unwrap(),
            Some(Integration {
                name: "db".into(),
                migrations: Some("db/migrations".into()),
            })
        );
        let escaping = json!({"cloud": {"integrations": {
            "db": {"type": "sql", "migrations": {"dir": "../shared"}},
        }}});
        assert!(integration(&escaping).is_err());
    }

    #[test]
    fn migrations_are_files_directly_in_the_directory() {
        let files = BTreeMap::from([
            ("db/V2__b.sql".to_owned(), "b".to_owned()),
            ("db/V1__a.sql".to_owned(), "a".to_owned()),
            ("db/README.md".to_owned(), String::new()),
            ("db/old/V3__c.sql".to_owned(), String::new()),
            ("other/V9__x.sql".to_owned(), String::new()),
        ]);
        let found = migrations("db", &files).unwrap();
        assert_eq!(
            found.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["V1__a", "V2__b"]
        );
        let duplicate = BTreeMap::from([
            ("db/V1__a.sql".to_owned(), String::new()),
            ("db/V01__b.sql".to_owned(), String::new()),
        ]);
        assert!(migrations("db", &duplicate).is_err());
        let misnamed = BTreeMap::from([("db/1_a.sql".to_owned(), String::new())]);
        assert!(migrations("db", &misnamed).is_err());
    }

    #[test]
    fn known_migrations_must_be_a_prefix_of_the_history() {
        let [v1, v2, v3] = ["V1__a.sql", "V2__b.sql", "V3__c.sql"].map(migration);
        let known = [v1.clone(), v2.clone(), v3.clone()];
        let versions =
            |pending: Vec<&Migration>| pending.iter().map(|m| m.version).collect::<Vec<_>>();
        assert_eq!(versions(pending(&[applied(&v1)], &known).unwrap()), [2, 3]);
        // A last-good configuration after a newer one migrated.
        assert!(
            pending(&[applied(&v1), applied(&v2), applied(&v3)], &known[..2])
                .unwrap()
                .is_empty()
        );
        // Edited, missing in the middle, or added below the applied version.
        let mut edited = applied(&v1);
        edited.checksum = "0".into();
        assert!(pending(&[edited], &known).is_err());
        assert!(pending(&[applied(&v1), applied(&v2)], &[v1.clone(), v3.clone()]).is_err());
        assert!(pending(&[applied(&v1), applied(&v3)], &known).is_err());
    }
}
