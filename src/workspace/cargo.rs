use std::{collections::BTreeMap, fs, path::Path};

use anyhow::{Context as _, Result, bail};
use cargo_metadata::DependencyKind;
use jj_lib::repo_path::{RepoPath, RepoPathBuf};
use semver::Version;
use toml_edit::{DocumentMut, Item, TableLike, Value};

use super::{Edits, Kind, Package, extra_dirs, file_in, repo_path};

pub const MANIFEST: &str = "Cargo.toml";
pub const LOCK: &str = "Cargo.lock";
const CRATES_IO: &str = "crates-io";
const DEP_KINDS: &[&str] = &["dependencies", "dev-dependencies", "build-dependencies"];

pub struct Found {
    pub packages: Vec<Package>,
    pub manifests: Vec<RepoPathBuf>,
    pub inheritors: Vec<String>,
}

fn inherits_version(doc: &DocumentMut) -> bool {
    doc.get("package")
        .and_then(|p| p.get("version"))
        .and_then(Item::as_table_like)
        .and_then(|t| t.get("workspace"))
        .and_then(Item::as_bool)
        .unwrap_or(false)
}

fn missing_metadata(
    description: Option<&str>,
    license: Option<&str>,
    license_file: bool,
    registries: Option<&[String]>,
) -> Vec<&'static str> {
    if registries.is_some_and(|r| !r.iter().any(|r| r == CRATES_IO)) {
        return vec![];
    }
    let blank = |s: Option<&str>| s.is_none_or(|s| s.trim().is_empty());
    let mut out = vec![];
    if blank(description) {
        out.push("description");
    }
    if blank(license) && !license_file {
        out.push("license");
    }
    out
}

pub fn discover(root: &Path) -> Result<Found> {
    let meta = cargo_metadata::MetadataCommand::new()
        .manifest_path(root.join(MANIFEST))
        .no_deps()
        .exec()
        .context("cargo metadata")?;
    let mut manifests = vec![file_in(RepoPath::root(), MANIFEST)];
    let mut packages = vec![];
    let mut inheritors = vec![];
    for pkg in meta.workspace_packages() {
        let manifest_path = pkg.manifest_path.as_std_path();
        manifests.push(repo_path(root, manifest_path)?);
        let text = fs::read_to_string(manifest_path)
            .with_context(|| manifest_path.display().to_string())?;
        let doc: DocumentMut = text.parse()?;
        let inherits_version = inherits_version(&doc);
        if inherits_version {
            inheritors.push(pkg.name.to_string());
        }
        let dir = manifest_path.parent().expect("manifest has a parent");
        packages.push(Package {
            name: pkg.name.to_string(),
            version: pkg.version.clone(),
            dir: repo_path(root, dir)?,
            extra_dirs: extra_dirs(root, dir, pkg.metadata.get("bureaucrate-extra-dirs"))?,
            deps: pkg
                .dependencies
                .iter()
                .filter(|d| {
                    d.path.is_some()
                        && matches!(d.kind, DependencyKind::Normal | DependencyKind::Build)
                })
                .map(|d| d.name.clone())
                .collect(),
            catalog_deps: vec![],
            kind: Kind::Cargo { inherits_version },
            publish: !pkg.publish.as_ref().is_some_and(Vec::is_empty),
            missing_metadata: missing_metadata(
                pkg.description.as_deref(),
                pkg.license.as_deref(),
                pkg.license_file.is_some(),
                pkg.publish.as_deref(),
            ),
        });
    }
    manifests.sort();
    manifests.dedup();
    Ok(Found {
        packages,
        manifests,
        inheritors,
    })
}

pub fn name_in(text: &str) -> Option<String> {
    let doc: DocumentMut = text.parse().ok()?;
    doc.get("package")?.get("name")?.as_str().map(str::to_owned)
}

pub fn version_in(text: &str, root: Option<&str>) -> Result<Option<Version>> {
    let doc: DocumentMut = text.parse()?;
    let Some(item) = doc.get("package").and_then(|p| p.get("version")) else {
        return Ok(None);
    };
    if let Some(v) = item.as_str() {
        return Ok(Some(Version::parse(v)?));
    }
    let Some(root) = root else {
        return Ok(None);
    };
    let root: DocumentMut = root.parse()?;
    root.get("workspace")
        .and_then(|w| w.get("package"))
        .and_then(|p| p.get("version"))
        .and_then(Item::as_str)
        .map(Version::parse)
        .transpose()
        .map_err(Into::into)
}

fn set_str(item: &mut Item, new: &str) {
    match item {
        Item::Value(value) => {
            let decor = value.decor().clone();
            *value = Value::from(new);
            *value.decor_mut() = decor;
        }
        other => *other = toml_edit::value(new),
    }
}

fn update_req(old: &str, new: &Version) -> Option<String> {
    let op_len = old.find(|c: char| c.is_ascii_digit()).unwrap_or(old.len());
    let op = old[..op_len].trim();
    matches!(op, "" | "^" | "=" | "~" | ">=").then(|| format!("{op}{new}"))
}

fn update_dep_table(table: &mut dyn TableLike, versions: &BTreeMap<String, Version>) {
    for (key, item) in table.iter_mut() {
        let Some(dep) = item.as_table_like_mut() else {
            continue;
        };
        if !dep.contains_key("path") {
            continue;
        }
        let name = dep
            .get("package")
            .and_then(Item::as_str)
            .unwrap_or(key.get())
            .to_owned();
        let Some(new) = versions.get(&name) else {
            continue;
        };
        if let Some(version) = dep.get_mut("version")
            && let Some(old) = version.as_str()
        {
            match update_req(old, new) {
                Some(req) => set_str(version, &req),
                None => tracing::warn!("left version requirement {old:?} of {name} untouched"),
            }
        }
    }
}

fn update_deps(doc: &mut DocumentMut, versions: &BTreeMap<String, Version>) {
    if let Some(ws) = doc.get_mut("workspace").and_then(Item::as_table_like_mut)
        && let Some(deps) = ws.get_mut("dependencies").and_then(Item::as_table_like_mut)
    {
        update_dep_table(deps, versions);
    }
    for kind in DEP_KINDS {
        if let Some(deps) = doc.get_mut(kind).and_then(Item::as_table_like_mut) {
            update_dep_table(deps, versions);
        }
    }
    if let Some(targets) = doc.get_mut("target").and_then(Item::as_table_like_mut) {
        for (_, target) in targets.iter_mut() {
            let Some(target) = target.as_table_like_mut() else {
                continue;
            };
            for kind in DEP_KINDS {
                if let Some(deps) = target.get_mut(kind).and_then(Item::as_table_like_mut) {
                    update_dep_table(deps, versions);
                }
            }
        }
    }
}

pub fn set_versions(
    edits: &mut Edits,
    manifests: &[RepoPathBuf],
    inheritors: &[String],
    packages: &[&Package],
    versions: &BTreeMap<String, Version>,
) -> Result<()> {
    let inherited: Vec<(&str, &Version)> = packages
        .iter()
        .filter(|p| {
            p.kind
                == Kind::Cargo {
                    inherits_version: true,
                }
        })
        .map(|p| (p.name.as_str(), &versions[&p.name]))
        .collect();
    let workspace_version = match inherited.first() {
        None => None,
        Some((_, first)) => {
            if let Some((name, other)) = inherited.iter().find(|(_, v)| v != first) {
                bail!(
                    "{name} inherits the workspace version but would get {other} while others get {first}; use global mode"
                );
            }
            Some(*first)
        }
    };
    let root_manifest = file_in(RepoPath::root(), MANIFEST);
    for manifest in manifests {
        let text = edits.get(manifest)?;
        let mut doc: DocumentMut = text
            .parse()
            .with_context(|| manifest.as_internal_file_string().to_owned())?;
        if *manifest == root_manifest
            && let Some(version) = workspace_version
        {
            let item = doc
                .get_mut("workspace")
                .and_then(|w| w.get_mut("package"))
                .and_then(|p| p.get_mut("version"));
            match item {
                Some(item) => set_str(item, &version.to_string()),
                None => bail!("workspace.package.version not found in {MANIFEST}"),
            }
        }
        if let Some(p) = packages.iter().find(|p| {
            p.manifest() == *manifest
                && p.kind
                    == Kind::Cargo {
                        inherits_version: false,
                    }
        }) {
            match doc.get_mut("package").and_then(|p| p.get_mut("version")) {
                Some(item) => set_str(item, &versions[&p.name].to_string()),
                None => bail!(
                    "package.version not found in {}",
                    manifest.as_internal_file_string()
                ),
            }
        }
        update_deps(&mut doc, versions);
        let new = doc.to_string();
        if new != *text {
            *text = new;
        }
    }

    let mut versions = versions.clone();
    if let Some(version) = workspace_version {
        for name in inheritors {
            versions
                .entry(name.clone())
                .or_insert_with(|| version.clone());
        }
    }
    let lock = file_in(RepoPath::root(), LOCK);
    let text = edits.get(&lock)?;
    if !text.is_empty() {
        let mut doc: DocumentMut = text.parse().context(LOCK)?;
        if let Some(entries) = doc
            .get_mut("package")
            .and_then(Item::as_array_of_tables_mut)
        {
            for entry in entries.iter_mut() {
                if entry.contains_key("source") {
                    continue;
                }
                let Some(name) = entry.get("name").and_then(Item::as_str) else {
                    continue;
                };
                if let Some(new) = versions.get(name).map(ToString::to_string)
                    && let Some(item) = entry.get_mut("version")
                {
                    set_str(item, &new);
                }
            }
        }
        let new = doc.to_string();
        if new != *text {
            *text = new;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    #[test]
    fn reqs() {
        assert_eq!(
            update_req("0.5.0-pre99", &v("0.5.0-pre100")).as_deref(),
            Some("0.5.0-pre100")
        );
        assert_eq!(update_req("=1.2.3", &v("1.2.4")).as_deref(), Some("=1.2.4"));
        assert_eq!(update_req("^0.3", &v("0.3.1")).as_deref(), Some("^0.3.1"));
        assert_eq!(update_req("<2", &v("1.0.0")), None);
    }

    #[test]
    fn crates_io_metadata() {
        assert_eq!(
            missing_metadata(None, None, false, None),
            vec!["description", "license"]
        );
        assert_eq!(
            missing_metadata(Some(" "), None, true, Some(&["crates-io".to_owned()])),
            vec!["description"]
        );
        assert!(missing_metadata(Some("x"), Some("MIT"), false, None).is_empty());
        assert!(missing_metadata(None, None, false, Some(&["internal".to_owned()])).is_empty());
    }

    #[test]
    fn deps_keep_formatting() {
        let mut doc: DocumentMut = "[workspace.dependencies]\n\
            a = { path = \"./a\", version = \"0.5.0-pre99\" }\n\
            b = { version = \"1.0\" }\n\
            c = { path = \"./c\", package = \"a\", version = \"=0.5.0-pre99\" }\n\
            \n[target.'cfg(unix)'.dependencies]\n\
            a = { path = \"../a\", version = \"0.5.0-pre99\" }\n"
            .parse()
            .unwrap();
        let versions = BTreeMap::from([
            ("a".to_owned(), v("0.5.0-pre100")),
            ("b".to_owned(), v("2.0.0")),
        ]);
        update_deps(&mut doc, &versions);
        assert_eq!(
            doc.to_string(),
            "[workspace.dependencies]\n\
            a = { path = \"./a\", version = \"0.5.0-pre100\" }\n\
            b = { version = \"1.0\" }\n\
            c = { path = \"./c\", package = \"a\", version = \"=0.5.0-pre100\" }\n\
            \n[target.'cfg(unix)'.dependencies]\n\
            a = { path = \"../a\", version = \"0.5.0-pre100\" }\n"
        );
    }

    #[test]
    fn versions() {
        let root = "[workspace.package]\nversion = \"0.5.0-pre99\"\n";
        assert_eq!(
            version_in(
                "[package]\nname = \"x\"\nversion.workspace = true\n",
                Some(root)
            )
            .unwrap(),
            Some(v("0.5.0-pre99"))
        );
        assert_eq!(
            version_in("[package]\nname = \"x\"\nversion = \"1.2.3\"\n", None).unwrap(),
            Some(v("1.2.3"))
        );
    }
}
