use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, anyhow, bail};
use jj_lib::repo_path::{RepoPath, RepoPathBuf, RepoPathComponent};
use semver::Version;

mod cargo;
mod pnpm;

pub use pnpm::{CatalogKey, Catalogs, catalogs_in};

pub const CHANGELOG: &str = "CHANGELOG.md";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Cargo { inherits_version: bool },
    Pnpm,
}

#[derive(Debug, Clone)]
pub struct Package {
    pub name: String,
    pub version: Version,
    pub dir: RepoPathBuf,
    pub extra_dirs: Vec<RepoPathBuf>,
    pub deps: Vec<String>,
    pub catalog_deps: Vec<CatalogKey>,
    pub kind: Kind,
    pub publish: bool,
    pub missing_metadata: Vec<&'static str>,
}

impl Package {
    pub fn manifest(&self) -> RepoPathBuf {
        file_in(
            &self.dir,
            match self.kind {
                Kind::Cargo { .. } => cargo::MANIFEST,
                Kind::Pnpm => pnpm::MANIFEST,
            },
        )
    }

    pub fn changelog(&self) -> RepoPathBuf {
        file_in(&self.dir, CHANGELOG)
    }

    pub fn touches(&self, path: &RepoPath) -> bool {
        path.starts_with(&self.dir) || self.extra_dirs.iter().any(|d| path.starts_with(d))
    }

    #[cfg(test)]
    pub fn stub(name: &str, dir: &str, deps: &[&str], kind: Kind, publish: bool) -> Self {
        Self {
            name: name.to_owned(),
            version: Version::new(0, 1, 0),
            dir: RepoPathBuf::from_relative_path(dir).unwrap(),
            extra_dirs: vec![],
            deps: deps.iter().map(|d| (*d).to_owned()).collect(),
            catalog_deps: vec![],
            kind,
            publish,
            missing_metadata: vec![],
        }
    }
}

pub fn file_in(dir: &RepoPath, name: &str) -> RepoPathBuf {
    dir.join(RepoPathComponent::new(name).expect("static file name is a valid component"))
}

pub fn repo_path(root: &Path, path: &Path) -> Result<RepoPathBuf> {
    let rel = path
        .strip_prefix(root)
        .with_context(|| format!("{} is outside of {}", path.display(), root.display()))?;
    if rel.as_os_str().is_empty() {
        return Ok(RepoPathBuf::root());
    }
    Ok(RepoPathBuf::from_relative_path(rel)?)
}

fn extra_dirs(
    root: &Path,
    dir: &Path,
    value: Option<&serde_json::Value>,
) -> Result<Vec<RepoPathBuf>> {
    let Some(value) = value else {
        return Ok(vec![]);
    };
    let list = value.as_array().ok_or_else(|| {
        anyhow!(
            "bureaucrate-extra-dirs of {} should be a list",
            dir.display()
        )
    })?;
    list.iter()
        .map(|v| {
            let rel = v
                .as_str()
                .ok_or_else(|| anyhow!("bureaucrate-extra-dirs entries should be strings"))?;
            let path = dir.join(rel);
            let path = dunce::canonicalize(&path).with_context(|| path.display().to_string())?;
            repo_path(root, &path)
        })
        .collect()
}

pub fn catalog_source() -> RepoPathBuf {
    file_in(RepoPath::root(), pnpm::WORKSPACE)
}

pub fn is_manifest(path: &RepoPath) -> bool {
    path.components().next_back().is_some_and(|c| {
        c.as_internal_str() == cargo::MANIFEST || c.as_internal_str() == pnpm::MANIFEST
    })
}

pub fn is_generated(path: &RepoPath) -> bool {
    path.components()
        .next_back()
        .is_some_and(|c| c.as_internal_str() == CHANGELOG || c.as_internal_str() == cargo::LOCK)
}

pub struct Workspace {
    pub packages: Vec<Package>,
    cargo_manifests: Vec<RepoPathBuf>,
    cargo_inheritors: Vec<String>,
}

impl Workspace {
    pub fn discover(root: &Path) -> Result<Self> {
        let mut packages = vec![];
        let mut cargo_manifests = vec![];
        let mut cargo_inheritors = vec![];
        if root.join(cargo::MANIFEST).is_file() {
            let found = cargo::discover(root)?;
            packages.extend(found.packages);
            cargo_manifests = found.manifests;
            cargo_inheritors = found.inheritors;
        }
        if root.join(pnpm::WORKSPACE).is_file()
            || (root.join(pnpm::MANIFEST).is_file() && !root.join(cargo::MANIFEST).is_file())
        {
            packages.extend(pnpm::discover(root)?);
        }
        let crates: Vec<(RepoPathBuf, String)> = packages
            .iter()
            .filter(|p| matches!(p.kind, Kind::Cargo { .. }))
            .map(|p| (p.dir.clone(), p.name.clone()))
            .collect();
        for (dir, _) in &crates {
            if packages
                .iter()
                .any(|p| p.kind == Kind::Pnpm && p.dir == *dir)
            {
                continue;
            }
            packages.extend(pnpm::read(root, &dir.to_fs_path(root)?)?);
        }
        for p in &mut packages {
            if p.kind == Kind::Pnpm
                && let Some((_, name)) = crates.iter().find(|(dir, _)| *dir == p.dir)
            {
                p.deps.push(name.clone());
            }
        }
        let mut seen = HashMap::new();
        for p in &packages {
            if let Some(prev) = seen.insert(p.name.clone(), p.dir.clone()) {
                bail!(
                    "package {} found twice: {} and {}",
                    p.name,
                    prev.as_internal_file_string(),
                    p.dir.as_internal_file_string()
                );
            }
        }
        let names: Vec<String> = packages.iter().map(|p| p.name.clone()).collect();
        for p in &mut packages {
            p.deps.retain(|d| names.contains(d) && d != &p.name);
            p.deps.sort();
            p.deps.dedup();
        }
        let mut reach: HashSet<String> = packages
            .iter()
            .filter(|p| p.publish)
            .map(|p| p.name.clone())
            .collect();
        let mut stack: Vec<String> = reach.iter().cloned().collect();
        while let Some(name) = stack.pop() {
            let p = packages
                .iter()
                .find(|p| p.name == name)
                .expect("deps only name workspace packages");
            for d in &p.deps {
                if reach.insert(d.clone()) {
                    stack.push(d.clone());
                }
            }
        }
        packages.retain(|p| reach.contains(&p.name));
        packages.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Self {
            packages,
            cargo_manifests,
            cargo_inheritors,
        })
    }

    pub fn package(&self, name: &str) -> Option<&Package> {
        self.packages.iter().find(|p| p.name == name)
    }

    pub fn published(&self) -> impl Iterator<Item = &Package> {
        self.packages.iter().filter(|p| p.publish)
    }

    pub fn release_deps(&self, pkg: &Package) -> Vec<String> {
        let mut out = vec![];
        let mut seen = HashSet::new();
        let mut stack: Vec<&str> = pkg.deps.iter().map(String::as_str).collect();
        while let Some(name) = stack.pop() {
            if !seen.insert(name) {
                continue;
            }
            let Some(dep) = self.package(name) else {
                continue;
            };
            if dep.publish {
                out.push(name.to_owned());
            } else {
                stack.extend(dep.deps.iter().map(String::as_str));
            }
        }
        out.sort();
        out
    }

    pub fn version_sources(&self) -> Vec<RepoPathBuf> {
        let mut paths: Vec<RepoPathBuf> = self.packages.iter().map(Package::manifest).collect();
        paths.push(file_in(RepoPath::root(), cargo::MANIFEST));
        paths.sort();
        paths.dedup();
        paths
    }

    pub fn versions_at(
        &self,
        files: &HashMap<RepoPathBuf, String>,
    ) -> Result<HashMap<String, Version>> {
        let mut out = HashMap::new();
        for p in &self.packages {
            let Some(text) = files.get(&p.manifest()) else {
                continue;
            };
            let version = match p.kind {
                Kind::Cargo { .. } => {
                    let root = files.get(&file_in(RepoPath::root(), cargo::MANIFEST));
                    cargo::version_in(text, root.map(String::as_str))?
                }
                Kind::Pnpm => pnpm::version_in(text)?,
            };
            if let Some(version) = version {
                out.insert(p.name.clone(), version);
            }
        }
        Ok(out)
    }

    pub fn versions_by_name(
        &self,
        files: &HashMap<RepoPathBuf, String>,
    ) -> Result<HashMap<String, Version>> {
        let root = files
            .get(&file_in(RepoPath::root(), cargo::MANIFEST))
            .map(String::as_str);
        let mut out = HashMap::new();
        for (path, text) in files {
            let is_cargo = path
                .components()
                .next_back()
                .is_some_and(|c| c.as_internal_str() == cargo::MANIFEST);
            let name = if is_cargo {
                cargo::name_in(text)
            } else {
                pnpm::name_in(text)
            };
            let Some(pkg) = name.and_then(|name| {
                self.packages
                    .iter()
                    .find(|p| p.name == name && matches!(p.kind, Kind::Cargo { .. }) == is_cargo)
            }) else {
                continue;
            };
            let version = if is_cargo {
                cargo::version_in(text, root)?
            } else {
                pnpm::version_in(text)?
            };
            if let Some(version) = version {
                out.insert(pkg.name.clone(), version);
            }
        }
        Ok(out)
    }

    pub fn set_versions(
        &self,
        edits: &mut Edits,
        versions: &BTreeMap<String, Version>,
    ) -> Result<()> {
        let cargo: Vec<&Package> = self
            .packages
            .iter()
            .filter(|p| matches!(p.kind, Kind::Cargo { .. }) && versions.contains_key(&p.name))
            .collect();
        if !cargo.is_empty() {
            cargo::set_versions(
                edits,
                &self.cargo_manifests,
                &self.cargo_inheritors,
                &cargo,
                versions,
            )?;
        }
        for p in &self.packages {
            if p.kind == Kind::Pnpm
                && let Some(version) = versions.get(&p.name)
            {
                let file = edits.get(&p.manifest())?;
                *file = pnpm::set_version(file, version)?;
            }
        }
        Ok(())
    }
}

pub struct Edits {
    root: PathBuf,
    files: BTreeMap<RepoPathBuf, (String, String)>,
}

impl Edits {
    pub fn new(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            files: BTreeMap::new(),
        }
    }

    pub fn get(&mut self, path: &RepoPath) -> Result<&mut String> {
        if !self.files.contains_key(path) {
            let fs_path = path.to_fs_path(&self.root)?;
            let text = match std::fs::read_to_string(&fs_path) {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(e) => return Err(e).with_context(|| fs_path.display().to_string()),
            };
            self.files.insert(path.to_owned(), (text.clone(), text));
        }
        Ok(&mut self.files.get_mut(path).expect("inserted above").1)
    }

    pub fn changed(&self) -> impl Iterator<Item = (&RepoPathBuf, &str, &str)> {
        self.files
            .iter()
            .filter(|(_, (old, new))| old != new)
            .map(|(path, (old, new))| (path, old.as_str(), new.as_str()))
    }

    pub fn write(&self) -> Result<Vec<RepoPathBuf>> {
        let mut written = vec![];
        for (path, _, new) in self.changed() {
            let fs_path = path.to_fs_path(&self.root)?;
            std::fs::write(&fs_path, new).with_context(|| fs_path.display().to_string())?;
            written.push(path.clone());
        }
        Ok(written)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CARGO: Kind = Kind::Cargo {
        inherits_version: false,
    };

    #[test]
    fn release_deps_skip_unpublished() {
        let ws = Workspace {
            packages: vec![
                Package::stub("core", "crates/core", &[], CARGO, true),
                Package::stub("util", "crates/util", &["core"], CARGO, false),
                Package::stub("web", "crates/web", &["util", "core"], CARGO, false),
                Package::stub("@x/web", "crates/web", &["web"], Kind::Pnpm, true),
            ],
            cargo_manifests: vec![],
            cargo_inheritors: vec![],
        };
        assert_eq!(
            ws.release_deps(ws.package("@x/web").unwrap()),
            vec!["core".to_owned()]
        );
    }

    #[test]
    fn versions_by_name_follow_moved_manifests() {
        let ws = Workspace {
            packages: vec![
                Package::stub("jwk", "crates/jwk", &[], CARGO, true),
                Package::stub("@x/jwk", "packages/jwk", &[], Kind::Pnpm, true),
                Package::stub("other", "crates/other", &[], CARGO, true),
            ],
            cargo_manifests: vec![],
            cargo_inheritors: vec![],
        };
        let file = |path: &str, text: &str| {
            (
                RepoPathBuf::from_relative_path(path).unwrap(),
                text.to_owned(),
            )
        };
        let files = HashMap::from([
            file(
                "Cargo.toml",
                "[package]\nname = \"jwk\"\nversion.workspace = true\n\n[workspace.package]\nversion = \"0.5.0\"\n",
            ),
            file(
                "js/package.json",
                "{\"name\": \"@x/jwk\", \"version\": \"1.2.0\"}",
            ),
            file(
                "npm/package.json",
                "{\"name\": \"jwk\", \"version\": \"7.0.0\"}",
            ),
            file("fixtures/Cargo.toml", "not [toml"),
            file(
                "vendor/Cargo.toml",
                "[package]\nname = \"vendored\"\nversion = \"9.0.0\"\n",
            ),
        ]);
        assert_eq!(
            ws.versions_by_name(&files).unwrap(),
            HashMap::from([
                ("jwk".to_owned(), Version::new(0, 5, 0)),
                ("@x/jwk".to_owned(), Version::new(1, 2, 0)),
            ])
        );
    }
}
