use std::{collections::BTreeMap, fmt, fs, path::Path};

use anyhow::{Context as _, Result, anyhow, bail};
use semver::Version;
use serde::Deserialize;
use serde_json::Value;

use super::{Kind, Package, extra_dirs, repo_path};

pub const MANIFEST: &str = "package.json";
pub const WORKSPACE: &str = "pnpm-workspace.yaml";
const RUNTIME_DEPS: &[&str] = &["dependencies", "peerDependencies", "optionalDependencies"];

const CATALOG: &str = "catalog:";
const DEFAULT_CATALOG: &str = "default";

#[derive(Deserialize, Default)]
struct WorkspaceFile {
    #[serde(default)]
    packages: Vec<String>,
}

type Catalog = BTreeMap<String, String>;

#[derive(Deserialize, Default)]
struct CatalogFile {
    #[serde(default)]
    catalog: Option<Catalog>,
    #[serde(default)]
    catalogs: Option<BTreeMap<String, Option<Catalog>>>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CatalogKey {
    pub catalog: String,
    pub name: String,
}

impl fmt::Display for CatalogKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { catalog, name } = self;
        if catalog == DEFAULT_CATALOG {
            write!(f, "{CATALOG} {name}")
        } else {
            write!(f, "{CATALOG}{catalog} {name}")
        }
    }
}

pub type Catalogs = BTreeMap<CatalogKey, String>;

pub fn catalogs_in(text: &str) -> Result<Catalogs> {
    let file = serde_saphyr::from_str::<Option<CatalogFile>>(text)
        .context(WORKSPACE)?
        .unwrap_or_default();
    let named = file
        .catalogs
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(catalog, entries)| Some((catalog, entries?)));
    Ok(file
        .catalog
        .map(|entries| (DEFAULT_CATALOG.to_owned(), entries))
        .into_iter()
        .chain(named)
        .flat_map(|(catalog, entries)| {
            entries.into_iter().map(move |(name, range)| {
                let catalog = catalog.clone();
                (CatalogKey { catalog, name }, range)
            })
        })
        .collect())
}

fn catalog_deps(manifest: &Value) -> Vec<CatalogKey> {
    let mut out: Vec<CatalogKey> = RUNTIME_DEPS
        .iter()
        .filter_map(|k| manifest.get(*k).and_then(Value::as_object))
        .flatten()
        .filter_map(|(name, spec)| {
            let catalog = match spec.as_str()?.strip_prefix(CATALOG)?.trim() {
                "" => DEFAULT_CATALOG,
                catalog => catalog,
            };
            Some(CatalogKey {
                catalog: catalog.to_owned(),
                name: name.clone(),
            })
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

pub fn discover(root: &Path) -> Result<Vec<Package>> {
    let workspace_file = root.join(WORKSPACE);
    let patterns = if workspace_file.is_file() {
        let text = fs::read_to_string(&workspace_file).context(WORKSPACE)?;
        serde_saphyr::from_str::<Option<WorkspaceFile>>(&text)
            .context(WORKSPACE)?
            .unwrap_or_default()
            .packages
    } else {
        vec![]
    };
    let mut excludes = vec![];
    let mut dirs = vec![root.to_owned()];
    let escaped_root = glob::Pattern::escape(&root.to_string_lossy());
    for pattern in &patterns {
        let pattern = pattern.trim_end_matches('/');
        if let Some(excluded) = pattern.strip_prefix('!') {
            excludes.push(glob::Pattern::new(excluded)?);
            continue;
        }
        for entry in glob::glob(&format!("{escaped_root}/{pattern}"))? {
            let path = entry?;
            if path.join(MANIFEST).is_file() {
                dirs.push(path);
            }
        }
    }
    dirs.sort();
    dirs.dedup();

    let mut out = vec![];
    for dir in dirs {
        let rel = dir.strip_prefix(root)?;
        if rel.components().any(|c| c.as_os_str() == "node_modules") {
            continue;
        }
        let rel_str = rel.to_string_lossy();
        if excludes.iter().any(|p| p.matches(&rel_str)) {
            continue;
        }
        out.extend(read(root, &dir)?);
    }
    Ok(out)
}

pub fn read(root: &Path, dir: &Path) -> Result<Option<Package>> {
    let manifest = dir.join(MANIFEST);
    if !manifest.is_file() {
        return Ok(None);
    }
    let text = fs::read_to_string(&manifest).with_context(|| manifest.display().to_string())?;
    let json: Value =
        serde_json::from_str(&text).with_context(|| manifest.display().to_string())?;
    if json.get("private").and_then(Value::as_bool) == Some(true) {
        return Ok(None);
    }
    let (Some(name), Some(version)) = (
        json.get("name").and_then(Value::as_str),
        json.get("version").and_then(Value::as_str),
    ) else {
        return Ok(None);
    };
    Ok(Some(Package {
        name: name.to_owned(),
        version: Version::parse(version).with_context(|| format!("version of {name}"))?,
        dir: repo_path(root, dir)?,
        extra_dirs: extra_dirs(root, dir, json.get("bureaucrate-extra-dirs"))?,
        deps: RUNTIME_DEPS
            .iter()
            .filter_map(|k| json.get(*k).and_then(Value::as_object))
            .flat_map(|o| o.keys().cloned())
            .collect(),
        catalog_deps: catalog_deps(&json),
        kind: Kind::Pnpm,
        publish: true,
        missing_metadata: vec![],
    }))
}

pub fn name_in(text: &str) -> Option<String> {
    let json: Value = serde_json::from_str(text).ok()?;
    json.get("name")?.as_str().map(str::to_owned)
}

pub fn version_in(text: &str) -> Result<Option<Version>> {
    let json: Value = serde_json::from_str(text)?;
    json.get("version")
        .and_then(Value::as_str)
        .map(Version::parse)
        .transpose()
        .map_err(Into::into)
}

fn string_end(b: &[u8], start: usize) -> Result<usize> {
    let mut i = start + 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'"' => return Ok(i),
            _ => i += 1,
        }
    }
    bail!("unterminated string in {MANIFEST}")
}

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

pub fn set_version(json: &str, version: &Version) -> Result<String> {
    let b = json.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' => {
                let end = string_end(b, i)?;
                if depth == 1 && &json[i + 1..end] == "version" {
                    let colon = skip_ws(b, end + 1);
                    if b.get(colon) != Some(&b':') {
                        i = end + 1;
                        continue;
                    }
                    let value = skip_ws(b, colon + 1);
                    if b.get(value) != Some(&b'"') {
                        bail!("\"version\" in {MANIFEST} is not a string");
                    }
                    let value_end = string_end(b, value)?;
                    return Ok(format!(
                        "{}{version}{}",
                        &json[..value + 1],
                        &json[value_end..]
                    ));
                }
                i = end + 1;
            }
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth = depth
                    .checked_sub(1)
                    .ok_or_else(|| anyhow!("unbalanced {MANIFEST}"))?;
                i += 1;
            }
            _ => i += 1,
        }
    }
    bail!("no top-level \"version\" in {MANIFEST}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_top_level_version_only() {
        let text = "{\n\t\"name\": \"@x/a\",\n\t\"dependencies\": {\n\t\t\"version\": \"1.0.0\"\n\t},\n\t\"version\": \"0.2.0\",\n\t\"type\": \"module\"\n}\n";
        let out = set_version(text, &Version::parse("0.2.1").unwrap()).unwrap();
        assert_eq!(
            out,
            "{\n\t\"name\": \"@x/a\",\n\t\"dependencies\": {\n\t\t\"version\": \"1.0.0\"\n\t},\n\t\"version\": \"0.2.1\",\n\t\"type\": \"module\"\n}\n"
        );
    }

    fn key(catalog: &str, name: &str) -> CatalogKey {
        CatalogKey {
            catalog: catalog.to_owned(),
            name: name.to_owned(),
        }
    }

    #[test]
    fn reads_catalogs() {
        let text = "packages: [packages/*]\ncatalog:\n  mobx: ^7.1.9\ncatalogs:\n  legacy:\n    mobx: '6'\n  empty:\n";
        assert_eq!(
            catalogs_in(text).unwrap(),
            Catalogs::from([
                (key("default", "mobx"), "^7.1.9".to_owned()),
                (key("legacy", "mobx"), "6".to_owned()),
            ])
        );
        assert_eq!(
            catalogs_in("catalogs:\n  default:\n    mobx: ^7.1.9\n").unwrap(),
            catalogs_in("catalog:\n  mobx: ^7.1.9\n").unwrap()
        );
        for text in ["", "packages: []\n", "catalog:\ncatalogs:\n"] {
            assert!(catalogs_in(text).unwrap().is_empty(), "{text:?}");
        }
    }

    #[test]
    fn catalog_deps_skip_dev() {
        let manifest = serde_json::json!({
            "dependencies": { "a": "catalog:", "b": "^1.0.0" },
            "optionalDependencies": { "c": "catalog:legacy" },
            "peerDependencies": { "a": "catalog:default", "d": "catalog:" },
            "devDependencies": { "e": "catalog:" },
        });
        assert_eq!(
            catalog_deps(&manifest),
            vec![key("default", "a"), key("default", "d"), key("legacy", "c")]
        );
    }

    #[test]
    fn version_as_value_is_not_key() {
        let text = "{\"description\": \"version\", \"version\" : \"1.0.0\"}";
        let out = set_version(text, &Version::parse("1.0.1").unwrap()).unwrap();
        assert_eq!(
            out,
            "{\"description\": \"version\", \"version\" : \"1.0.1\"}"
        );
    }
}
