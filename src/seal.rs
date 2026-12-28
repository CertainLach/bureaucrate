use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Result, bail};
use jj_lib::{commit::Commit, merged_tree::MergedTree, repo_path::RepoPathBuf};
use semver::Version;

use crate::{
    bump::Bump,
    changelog::{self, Dependency},
    commit::Change,
    marker::{self, Marker},
    prompt,
    vcs::{Finish, Tag, Target, Vcs},
    workspace::{
        CHANGELOG, CatalogKey, Catalogs, Edits, Package, Workspace, catalog_source, catalogs_in,
        file_in, is_generated, is_manifest,
    },
};

#[derive(clap::Args)]
pub struct Opts {
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    version: Option<Version>,
    #[arg(short, long)]
    interactive: bool,
}

pub fn short(commit: &Commit) -> String {
    format!("{:.12}", commit.change_id())
}

fn title(commit: &Commit) -> &str {
    commit.description().lines().next().unwrap_or("")
}

pub fn tag_name(name: &str, version: &Version) -> String {
    format!("{name}@{version}")
}

pub fn annotation(name: &str, body: &str) -> Tag {
    let message = if body.trim().is_empty() {
        name.to_owned()
    } else {
        format!("{name}\n\n{body}")
    };
    Tag {
        name: name.to_owned(),
        message,
    }
}

pub async fn check_rewritable(vcs: &Vcs, target: &Target) -> Result<()> {
    if let Some(remote) = vcs.is_pushed(&target.commit).await? {
        bail!(
            "{} is already pushed ({remote}) and would be rewritten; describe @ (e.g. `jj describe -m 'chore: release'`) to seal a new change instead",
            short(&target.commit)
        );
    }
    Ok(())
}

pub async fn check_tags(vcs: &Vcs, target: &Target, tags: &[String]) -> Result<()> {
    for tag in tags {
        if let Some(tagged) = vcs.tag(tag).await?
            && tagged.change_id() != target.commit.change_id()
        {
            bail!(
                "tag {tag} already exists on another change ({})",
                short(&tagged)
            );
        }
    }
    Ok(())
}

pub async fn check_private(vcs: &Vcs, target: &Target, warn_only: bool) -> Result<()> {
    let private = vcs.private_commits(&target.commit).await?;
    if let Some(first) = private.first() {
        let message = format!(
            "{} private commit(s) would be published, e.g. {} {}; see git.private-commits",
            private.len(),
            short(first),
            title(first)
        );
        if !warn_only {
            bail!(message);
        }
        tracing::warn!("{message}");
    }
    Ok(())
}

pub fn check_metadata<'a>(packages: impl IntoIterator<Item = &'a Package>) -> Result<()> {
    let missing: Vec<String> = packages
        .into_iter()
        .filter(|p| !p.missing_metadata.is_empty())
        .map(|p| format!("{} ({})", p.name, p.missing_metadata.join(", ")))
        .collect();
    if !missing.is_empty() {
        bail!(
            "crates.io requires description and license (or license-file), missing in: {}",
            missing.join(", ")
        );
    }
    Ok(())
}

fn version_only(a: &str, b: &str) -> bool {
    let a: Vec<&str> = a.lines().collect();
    let b: Vec<&str> = b.lines().collect();
    a.len() == b.len()
        && a.iter()
            .zip(&b)
            .all(|(x, y)| x == y || (x.contains("version") && y.contains("version")))
}

async fn relevant_paths(vcs: &Vcs, commit: &Commit) -> Result<Vec<RepoPathBuf>> {
    let mut out = vec![];
    let mut parent = None;
    for path in vcs.changed_paths(commit).await? {
        if is_generated(&path) {
            continue;
        }
        if is_manifest(&path) {
            if parent.is_none() {
                parent = Some(vcs.parent_tree(commit).await?);
            }
            let before = vcs
                .read_file(parent.as_ref().expect("set above"), &path)
                .await?;
            let after = vcs.read_file(&commit.tree(), &path).await?;
            if let (Some(before), Some(after)) = (before, after)
                && version_only(&before, &after)
            {
                continue;
            }
        }
        out.push(path);
    }
    Ok(out)
}

async fn catalogs_at(vcs: &Vcs, tree: &MergedTree) -> Result<Catalogs> {
    match vcs.read_file(tree, &catalog_source()).await? {
        Some(text) => catalogs_in(&text),
        None => Ok(Catalogs::new()),
    }
}

async fn updated_entries(
    vcs: &Vcs,
    bounds: &[&Commit],
    current: &Catalogs,
) -> Result<BTreeSet<CatalogKey>> {
    let mut out = BTreeSet::new();
    for bound in bounds {
        let old = catalogs_at(vcs, &bound.tree()).await?;
        out.extend(
            current
                .iter()
                .filter(|(key, range)| old.get(key).is_some_and(|old| old != *range))
                .map(|(key, _)| key.clone()),
        );
    }
    Ok(out)
}

async fn changed_entries(vcs: &Vcs, commit: &Commit) -> Result<Catalogs> {
    let mut sides = vec![];
    for tree in [vcs.parent_tree(commit).await?, commit.tree()] {
        sides.push(catalogs_at(vcs, &tree).await.unwrap_or_else(|e| {
            tracing::warn!("ignoring catalogs around {}: {e:#}", short(commit));
            Catalogs::new()
        }));
    }
    let mut after = sides.pop().expect("two sides");
    let before = sides.pop().expect("two sides");
    after.retain(|key, range| before.get(key) != Some(range));
    Ok(after)
}

struct CatalogUpdate {
    key: CatalogKey,
    range: String,
    bump: Bump,
    commit: String,
}

fn catalog_lines<'a>(
    updates: impl IntoIterator<Item = &'a CatalogUpdate>,
    current: &Catalogs,
) -> Vec<Dependency> {
    let lines: BTreeSet<(&String, &String)> = updates
        .into_iter()
        .map(|u| (&u.key.name, &current[&u.key]))
        .collect();
    lines
        .into_iter()
        .map(|(name, range)| Dependency {
            name: name.clone(),
            version: range.clone(),
        })
        .collect()
}

fn propagate(
    packages: &[Package],
    bumps: &mut BTreeMap<String, (Bump, Vec<String>)>,
    overrides: &BTreeMap<String, Bump>,
) {
    for (name, bump) in overrides {
        bumps.insert(name.clone(), (*bump, vec!["set interactively".to_owned()]));
    }
    loop {
        let mut changed = false;
        for p in packages {
            if overrides.contains_key(&p.name) {
                continue;
            }
            let bumped: Vec<&String> = p
                .deps
                .iter()
                .filter(|d| bumps.get(*d).is_some_and(|(b, _)| b.propagates()))
                .collect();
            let current = bumps.get(&p.name).map_or(Bump::None, |(b, _)| *b);
            let sibling = packages
                .iter()
                .filter(|o| o.dir == p.dir && o.name != p.name)
                .filter_map(|o| bumps.get(&o.name).map(|(b, _)| (*b, &o.name)))
                .max_by_key(|(b, _)| *b)
                .filter(|(b, _)| *b > current);
            if bumped.is_empty() && sibling.is_none() {
                continue;
            }
            let entry = bumps.entry(p.name.clone()).or_default();
            if !bumped.is_empty() && entry.0 < Bump::Patch {
                entry.0 = Bump::Patch;
                changed = true;
            }
            for d in bumped {
                let reason = format!("dependency {d} bumped");
                if !entry.1.contains(&reason) {
                    entry.1.push(reason);
                }
            }
            if let Some((bump, name)) = sibling
                && bump > entry.0
            {
                entry.0 = bump;
                changed = true;
                let reason = format!("co-located with {name}");
                if !entry.1.contains(&reason) {
                    entry.1.push(reason);
                }
            }
        }
        if !changed {
            break;
        }
    }
}

struct Release {
    from: Option<Version>,
    to: Version,
    bump: Bump,
    reasons: Vec<String>,
    changes: Vec<usize>,
}

impl Release {
    fn summary(&self, name: &str) -> String {
        let from = self
            .from
            .as_ref()
            .map_or("new".to_owned(), ToString::to_string);
        format!("{name}: {from} -> {} ({})", self.to, self.bump)
    }
}

pub async fn run(vcs: &mut Vcs, opts: Opts) -> Result<()> {
    vcs.snapshot().await?;
    let target = vcs.target().await?;
    let previous = marker::parse(target.commit.description())?;
    let mut bases = vcs.seals(&target.commit, false).await?;
    let (base, others) = match bases.len() {
        0 if previous.is_some() => {
            println!(
                "Nothing to seal: {} is the initial seal",
                short(&target.commit)
            );
            return Ok(());
        }
        0 => bail!(
            "no sealed ancestor of {}, run `bureaucrate init` first",
            short(&target.commit)
        ),
        1 => (bases.pop().expect("one element"), vec![]),
        _ => {
            let Some(i) = vcs.first_parent_seal(&target.commit, &bases).await? else {
                bail!(
                    "several sealed ancestors, none on the first-parent line of {}: {}; make the sealed main line the first parent of the merge",
                    short(&target.commit),
                    bases
                        .iter()
                        .map(|s| short(&s.commit))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            };
            let base = bases.swap_remove(i);
            (base, bases)
        }
    };
    if opts.version.is_some() && !matches!(base.marker, Marker::Global(_)) {
        bail!("--version only applies to global versioning");
    }

    let ws = Workspace::discover(vcs.root())?;
    let base_tree = base.commit.tree();
    let mut files = HashMap::new();
    for path in ws.version_sources() {
        if let Some(text) = vcs.read_file(&base_tree, &path).await? {
            files.insert(path, text);
        }
    }
    let mut base_versions = ws.versions_at(&files)?;
    for other in &others {
        let tree = other.commit.tree();
        let mut files = HashMap::new();
        for path in vcs.file_paths(&tree).await? {
            if is_manifest(&path)
                && let Some(text) = vcs.read_file(&tree, &path).await?
            {
                files.insert(path, text);
            }
        }
        for (name, version) in ws.versions_by_name(&files)? {
            let current = base_versions.entry(name).or_insert_with(|| version.clone());
            if version > *current {
                *current = version;
            }
        }
    }

    let bounds: Vec<&Commit> = std::iter::once(&base)
        .chain(&others)
        .map(|s| &s.commit)
        .collect();
    let catalogs = catalogs_at(vcs, &target.commit.tree()).await?;
    let updated = updated_entries(vcs, &bounds, &catalogs).await?;
    let mut changes = vec![];
    let mut touched: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut catalog_updates: BTreeMap<String, Vec<CatalogUpdate>> = BTreeMap::new();
    for commit in vcs.range(&bounds, &target.commit).await? {
        let paths = relevant_paths(vcs, &commit).await?;
        let hits: Vec<&str> = ws
            .packages
            .iter()
            .filter(|p| paths.iter().any(|path| p.touches(path)))
            .map(|p| p.name.as_str())
            .collect();
        let mut entries = Catalogs::new();
        if !updated.is_empty() && paths.contains(&catalog_source()) {
            entries = changed_entries(vcs, &commit).await?;
            entries.retain(|key, _| updated.contains(key));
        }
        let catalog_hits: Vec<(&str, &CatalogKey, &String)> = ws
            .packages
            .iter()
            .flat_map(|p| p.catalog_deps.iter().map(|key| (p.name.as_str(), key)))
            .filter_map(|(name, key)| Some((name, key, entries.get(key)?)))
            .collect();
        if hits.is_empty() && catalog_hits.is_empty() {
            continue;
        }
        let description = if commit.id() == target.commit.id() {
            marker::strip(commit.description())
        } else {
            commit.description().to_owned()
        };
        let change = Change::parse(&description);
        for (name, key, range) in catalog_hits {
            catalog_updates
                .entry(name.to_owned())
                .or_default()
                .push(CatalogUpdate {
                    key: key.clone(),
                    range: range.clone(),
                    bump: change.bump().min(Bump::Patch),
                    commit: short(&commit),
                });
        }
        changes.push(change);
        for name in hits {
            touched
                .entry(name.to_owned())
                .or_default()
                .push(changes.len() - 1);
        }
    }

    let mut releases: BTreeMap<String, Release> = BTreeMap::new();
    let next = match &base.marker {
        Marker::Local(serial) => {
            let mut from_changes: BTreeMap<String, (Bump, Vec<String>)> = BTreeMap::new();
            for (name, idxs) in &touched {
                let bump = idxs
                    .iter()
                    .map(|i| changes[*i].bump())
                    .max()
                    .unwrap_or_default();
                let reason = format!("{} change(s), {bump} bump", idxs.len());
                from_changes.insert(name.clone(), (bump, vec![reason]));
            }
            for (name, updates) in &catalog_updates {
                let (bump, reasons) = from_changes.entry(name.clone()).or_default();
                for u in updates {
                    *bump = u.bump.max(*bump);
                    reasons.push(format!("{} -> {} ({})", u.key, u.range, u.commit));
                }
            }
            let mut overrides: BTreeMap<String, Bump> = BTreeMap::new();
            loop {
                let mut bumps = from_changes.clone();
                propagate(&ws.packages, &mut bumps, &overrides);
                releases.clear();
                for (name, (bump, reasons)) in bumps {
                    let pkg = ws
                        .package(&name)
                        .expect("bumps only name workspace packages");
                    if bump == Bump::None || !pkg.publish {
                        continue;
                    }
                    let from = base_versions.get(&name).cloned();
                    let mut to = match &from {
                        Some(from) => bump.apply(from),
                        None => pkg.version.clone(),
                    };
                    if previous.is_none() && pkg.version > to {
                        to = pkg.version.clone();
                    }
                    releases.insert(
                        name.clone(),
                        Release {
                            from,
                            to,
                            bump,
                            reasons,
                            changes: touched.get(&name).cloned().unwrap_or_default(),
                        },
                    );
                }
                if !opts.interactive {
                    break;
                }
                let published: Vec<&Package> = ws.published().collect();
                let mut options = vec!["Seal".to_owned()];
                options.extend(published.iter().map(|p| match releases.get(&p.name) {
                    Some(r) => format!("{} [{}]", r.summary(&p.name), r.reasons.join("; ")),
                    None => format!("{}: unchanged", p.name),
                }));
                let picked = prompt::pick("Pick a package to change its bump", options)?;
                let Some(pkg) = picked.checked_sub(1).map(|i| published[i]) else {
                    break;
                };
                let current = releases.get(&pkg.name).map_or(Bump::None, |r| r.bump);
                let bump = prompt::bump(
                    &format!("Bump for {}", pkg.name),
                    &Bump::ALL,
                    current,
                    base_versions.get(&pkg.name),
                )?;
                if bump != current {
                    overrides.insert(pkg.name.clone(), bump);
                }
            }
            Marker::Local(serial + 1)
        }
        Marker::Global(from) => {
            let mut bump = changes.iter().map(Change::bump).max().unwrap_or_default();
            if opts.interactive && opts.version.is_none() {
                bump = prompt::bump(&format!("Bump for {from}"), &Bump::BASIC, bump, Some(from))?;
            }
            if bump == Bump::None && opts.version.is_none() {
                println!(
                    "Nothing to seal since {} ({})",
                    short(&base.commit),
                    base.marker
                );
                return Ok(());
            }
            let to = opts.version.clone().unwrap_or_else(|| bump.apply(from));
            for p in ws.published() {
                releases.insert(
                    p.name.clone(),
                    Release {
                        from: Some(from.clone()),
                        to: to.clone(),
                        bump,
                        reasons: vec![],
                        changes: touched.get(&p.name).cloned().unwrap_or_default(),
                    },
                );
            }
            Marker::Global(to)
        }
    };
    if releases.is_empty() {
        println!(
            "Nothing to seal since {} ({})",
            short(&base.commit),
            base.marker
        );
        return Ok(());
    }

    let date = jiff::Timestamp::now().strftime("%Y-%m-%d").to_string();
    let versions: BTreeMap<String, Version> = releases
        .iter()
        .map(|(n, r)| (n.clone(), r.to.clone()))
        .collect();
    let mut edits = Edits::new(vcs.root());
    ws.set_versions(&mut edits, &versions)?;
    let mut entries = vec![];
    let mut notes: BTreeMap<String, String> = BTreeMap::new();
    match &next {
        Marker::Local(_) => {
            let mut groups: BTreeMap<RepoPathBuf, Vec<&Package>> = BTreeMap::new();
            for name in releases.keys() {
                let pkg = ws
                    .package(name)
                    .expect("releases only name workspace packages");
                groups.entry(pkg.changelog()).or_default().push(pkg);
            }
            for (path, pkgs) in groups {
                let to = &releases[&pkgs[0].name].to;
                if let Some(other) = pkgs.iter().find(|p| releases[&p.name].to != *to) {
                    bail!(
                        "{} and {} share {} but would release {to} and {}",
                        pkgs[0].name,
                        other.name,
                        path.as_internal_file_string(),
                        releases[&other.name].to
                    );
                }
                let mut idxs: Vec<usize> = pkgs
                    .iter()
                    .flat_map(|p| releases[&p.name].changes.iter().copied())
                    .collect();
                idxs.sort_unstable();
                idxs.dedup();
                let refs: Vec<&Change> = idxs.iter().map(|i| &changes[*i]).collect();
                let mut dep_names: Vec<String> = pkgs
                    .iter()
                    .flat_map(|p| ws.release_deps(p))
                    .filter(|d| !pkgs.iter().any(|p| p.name == *d))
                    .collect();
                dep_names.sort();
                dep_names.dedup();
                let mut deps: Vec<Dependency> = dep_names
                    .into_iter()
                    .filter_map(|name| {
                        releases.get(&name).map(|r| Dependency {
                            name,
                            version: r.to.to_string(),
                        })
                    })
                    .collect();
                deps.extend(catalog_lines(
                    pkgs.iter()
                        .filter_map(|p| catalog_updates.get(&p.name))
                        .flatten(),
                    &catalogs,
                ));
                let body = changelog::render(&refs, &deps, false);
                let entry = changelog::entry(to, &date, &body);
                for p in &pkgs {
                    notes.insert(tag_name(&p.name, &releases[&p.name].to), body.clone());
                }
                let file = edits.get(&path)?;
                if previous.is_some() {
                    let mut stale: Vec<&Version> = pkgs
                        .iter()
                        .filter(|p| releases[&p.name].from.as_ref() != Some(&p.version))
                        .map(|p| &p.version)
                        .collect();
                    stale.sort();
                    stale.dedup();
                    for version in stale {
                        *file = changelog::remove(file, version);
                    }
                }
                *file = changelog::insert(file, &entry);
                entries.push((path, entry));
            }
        }
        Marker::Global(to) => {
            let refs: Vec<&Change> = changes.iter().collect();
            let body = changelog::render(
                &refs,
                &catalog_lines(catalog_updates.values().flatten(), &catalogs),
                true,
            );
            let entry = changelog::entry(to, &date, &body);
            notes.insert(format!("v{to}"), body);
            let path = file_in(jj_lib::repo_path::RepoPath::root(), CHANGELOG);
            let file = edits.get(&path)?;
            if let Some(Marker::Global(old)) = &previous
                && Some(old) != base.marker_version()
            {
                *file = changelog::remove(file, old);
            }
            *file = changelog::insert(file, &entry);
            entries.push((path, entry));
        }
    }

    let tags: Vec<String> = match &next {
        Marker::Local(_) => releases.iter().map(|(n, r)| tag_name(n, &r.to)).collect(),
        Marker::Global(to) => vec![format!("v{to}")],
    };
    let drop_tags: Vec<String> = vcs
        .tags_on_change(&target.commit)
        .await?
        .into_iter()
        .filter(|t| !tags.contains(t))
        .filter(|t| match &next {
            Marker::Local(_) => ws
                .published()
                .any(|p| t.starts_with(&format!("{}@", p.name))),
            Marker::Global(_) => t.starts_with('v'),
        })
        .collect();
    check_metadata(releases.keys().filter_map(|n| ws.package(n)))?;
    check_tags(vcs, &target, &tags).await?;
    check_private(vcs, &target, opts.dry_run).await?;

    let mut tags_in_place = drop_tags.is_empty();
    for tag in &tags {
        let tagged = vcs.tag(tag).await?;
        tags_in_place &= tagged.is_some_and(|c| c.id() == target.commit.id());
    }
    if previous.as_ref() == Some(&next) && edits.changed().next().is_none() && tags_in_place {
        println!(
            "{} is already sealed as {next}, nothing changed",
            short(&target.commit)
        );
        return Ok(());
    }

    println!(
        "Target: {} {}",
        short(&target.commit),
        title(&target.commit)
    );
    println!("Base: {} ({})", short(&base.commit), base.marker);
    println!("Seal: {next}");
    for (name, r) in &releases {
        println!("  {}", r.summary(name));
        for reason in &r.reasons {
            println!("    {reason}");
        }
    }
    if opts.dry_run {
        for (path, entry) in &entries {
            println!("\n--- {}\n{entry}", path.as_internal_file_string());
        }
        println!("Tags: {}", tags.join(", "));
        return Ok(());
    }

    check_rewritable(vcs, &target).await?;
    edits.write()?;
    let sealed = vcs
        .finish(
            &target,
            Finish {
                description: marker::apply(target.commit.description(), &next),
                tags: tags
                    .iter()
                    .map(|t| annotation(t, notes.get(t).map_or("", String::as_str)))
                    .collect(),
                drop_tags,
                operation: format!("bureaucrate seal ({next})"),
            },
        )
        .await?;
    println!("Sealed {} as {next}", short(&sealed));
    println!("Tags: {}", tags.join(", "));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{init, workspace::Kind};
    use jj_lib::{config::StackedConfig, settings::UserSettings};

    const CARGO: Kind = Kind::Cargo {
        inherits_version: false,
    };

    fn packages() -> Vec<Package> {
        vec![
            Package::stub("core", "crates/core", &[], CARGO, true),
            Package::stub("web", "crates/web", &["core"], CARGO, false),
            Package::stub("@x/web", "crates/web", &["web"], Kind::Pnpm, true),
            Package::stub("cli", "crates/cli", &[], CARGO, true),
        ]
    }

    fn bump_of(bumps: &BTreeMap<String, (Bump, Vec<String>)>, name: &str) -> Bump {
        bumps.get(name).map_or(Bump::None, |(b, _)| *b)
    }

    #[test]
    fn through_unpublished_crate() {
        let mut bumps = BTreeMap::from([("core".to_owned(), (Bump::Minor, vec![]))]);
        propagate(&packages(), &mut bumps, &BTreeMap::new());
        assert_eq!(bump_of(&bumps, "web"), Bump::Patch);
        assert_eq!(bump_of(&bumps, "@x/web"), Bump::Patch);
        assert_eq!(bump_of(&bumps, "cli"), Bump::None);
        assert_eq!(bumps["@x/web"].1, vec!["dependency web bumped".to_owned()]);
    }

    #[test]
    fn colocated_share_bump() {
        let mut bumps = BTreeMap::from([("@x/web".to_owned(), (Bump::Major, vec![]))]);
        propagate(&packages(), &mut bumps, &BTreeMap::new());
        assert_eq!(bump_of(&bumps, "web"), Bump::Major);
        assert_eq!(bumps["web"].1, vec!["co-located with @x/web".to_owned()]);
        assert_eq!(bump_of(&bumps, "core"), Bump::None);
    }

    #[test]
    fn individual_patch_skips_dependents() {
        let mut bumps = BTreeMap::from([("core".to_owned(), (Bump::PatchIndividual, vec![]))]);
        propagate(&packages(), &mut bumps, &BTreeMap::new());
        assert_eq!(bump_of(&bumps, "web"), Bump::None);
        assert_eq!(bump_of(&bumps, "@x/web"), Bump::None);

        let mut bumps = BTreeMap::from([("@x/web".to_owned(), (Bump::PatchIndividual, vec![]))]);
        propagate(&packages(), &mut bumps, &BTreeMap::new());
        assert_eq!(bump_of(&bumps, "web"), Bump::PatchIndividual);

        let mut bumps = BTreeMap::from([
            ("core".to_owned(), (Bump::Patch, vec![])),
            ("web".to_owned(), (Bump::PatchIndividual, vec![])),
        ]);
        propagate(&packages(), &mut bumps, &BTreeMap::new());
        assert_eq!(bump_of(&bumps, "web"), Bump::Patch);
        assert_eq!(bump_of(&bumps, "@x/web"), Bump::Patch);
    }

    #[test]
    fn overrides_are_kept() {
        let mut bumps = BTreeMap::from([("core".to_owned(), (Bump::Minor, vec![]))]);
        let overrides = BTreeMap::from([
            ("web".to_owned(), Bump::None),
            ("cli".to_owned(), Bump::Major),
        ]);
        propagate(&packages(), &mut bumps, &overrides);
        assert_eq!(bump_of(&bumps, "core"), Bump::Minor);
        assert_eq!(bump_of(&bumps, "web"), Bump::None);
        assert_eq!(bump_of(&bumps, "@x/web"), Bump::None);
        assert_eq!(bump_of(&bumps, "cli"), Bump::Major);
        assert_eq!(bumps["cli"].1, vec!["set interactively".to_owned()]);
    }

    static NO_USER_CONFIG: std::sync::Once = std::sync::Once::new();

    struct Fixture {
        dir: std::path::PathBuf,
        vcs: Vcs,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    const CATALOGS: &str =
        "catalog:\n  mobx: 7.1.8\n  unused: ^1.0.0\ncatalogs:\n  legacy:\n    mobx: ^6.0.0\n";

    impl Fixture {
        async fn new(test: &str, global: bool) -> Self {
            let dir =
                std::env::temp_dir().join(format!("bureaucrate-{}-{test}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let dir = dunce::canonicalize(dir).unwrap();
            let settings =
                UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None)
                    .unwrap();
            jj_lib::workspace::Workspace::init_simple(&settings, &dir, "default".as_ref())
                .await
                .unwrap();
            NO_USER_CONFIG.call_once(|| unsafe { std::env::set_var("JJ_CONFIG", "") });
            let vcs = Vcs::load(&dir).await.unwrap();
            let mut f = Self { dir, vcs };
            f.catalogs(CATALOGS);
            for (name, deps) in [
                ("dep", r#""dependencies": { "mobx": "catalog:" }"#),
                (
                    "optional",
                    r#""optionalDependencies": { "mobx": "catalog:default" }"#,
                ),
                ("peer", r#""peerDependencies": { "mobx": "catalog:" }"#),
                ("dev", r#""devDependencies": { "mobx": "catalog:" }"#),
                ("named", r#""dependencies": { "mobx": "catalog:legacy" }"#),
                ("pinned", r#""dependencies": { "mobx": "7.1.8" }"#),
            ] {
                f.manifest(name, deps);
            }
            let opts = init::Opts {
                global,
                local: !global,
                version: None,
                interactive: false,
            };
            init::run(&mut f.vcs, opts).await.unwrap();
            f
        }

        fn write(&self, path: &str, text: &str) {
            let path = self.dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }

        fn catalogs(&self, text: &str) {
            self.write(
                "pnpm-workspace.yaml",
                &format!("packages:\n  - packages/*\n{text}"),
            );
        }

        fn manifest(&self, name: &str, deps: &str) {
            self.write(
                &format!("packages/{name}/package.json"),
                &format!("{{\n\"name\": \"{name}\",\n\"version\": \"1.0.0\",\n{deps}\n}}\n"),
            );
        }

        async fn commit(&mut self, description: &str) {
            self.vcs.snapshot().await.unwrap();
            let target = self.vcs.target().await.unwrap();
            assert!(target.is_wc);
            let finish = Finish {
                description: description.to_owned(),
                tags: vec![],
                drop_tags: vec![],
                operation: "commit".to_owned(),
            };
            self.vcs.finish(&target, finish).await.unwrap();
        }

        async fn seal(&mut self) {
            let opts = Opts {
                dry_run: false,
                version: None,
                interactive: false,
            };
            run(&mut self.vcs, opts).await.unwrap();
        }

        fn released(&self) -> Vec<(String, String)> {
            Workspace::discover(&self.dir)
                .unwrap()
                .packages
                .into_iter()
                .filter(|p| p.version != Version::new(1, 0, 0))
                .map(|p| (p.name, p.version.to_string()))
                .collect()
        }

        fn changelog(&self, path: &str) -> String {
            let text = std::fs::read_to_string(self.dir.join(path)).unwrap();
            let (_, entry) = text.split_once("## [v").unwrap();
            entry.split_once("\n\n").unwrap().1.to_owned()
        }
    }

    fn released(names: &[&str]) -> Vec<(String, String)> {
        names
            .iter()
            .map(|n| ((*n).to_owned(), "1.0.1".to_owned()))
            .collect()
    }

    #[test]
    fn default_catalog_releases_users() {
        pollster::block_on(async {
            let mut f = Fixture::new("default", false).await;
            f.catalogs(&CATALOGS.replace("7.1.8", "^7.1.9"));
            f.commit("feat!: use ranges\n").await;
            f.seal().await;
            assert_eq!(f.released(), released(&["dep", "optional", "peer"]));
            for name in ["dep", "optional", "peer"] {
                assert_eq!(
                    f.changelog(&format!("packages/{name}/CHANGELOG.md")),
                    "### Dependencies\n\n- Updated `mobx` to ^7.1.9\n"
                );
            }
        });
    }

    #[test]
    fn named_catalog_releases_users() {
        pollster::block_on(async {
            let mut f = Fixture::new("named", false).await;
            f.catalogs(&CATALOGS.replace("^6.0.0", "^6.1.0"));
            f.commit("chore: update mobx\n").await;
            f.seal().await;
            assert_eq!(f.released(), released(&["named"]));
            assert_eq!(
                f.changelog("packages/named/CHANGELOG.md"),
                "### Dependencies\n\n- Updated `mobx` to ^6.1.0\n"
            );
        });
    }

    #[test]
    fn unrelated_catalog_edits_release_nothing() {
        pollster::block_on(async {
            let mut f = Fixture::new("unrelated", false).await;
            f.catalogs(&format!(
                "{}  extra:\n    mobx: ^5.0.0\noverrides:\n  mobx: 7.1.8\n",
                CATALOGS.replace("^1.0.0", "^2.0.0")
            ));
            f.commit("fix: unused entries\n").await;
            f.catalogs("catalogs:\n  legacy:\n    mobx: ^6.0.0\n  default:\n    mobx: 7.1.8\n");
            f.commit("fix: remove an entry and move the default catalog\n")
                .await;
            f.seal().await;
            assert_eq!(f.released(), vec![]);
        });
    }

    #[test]
    fn catalog_changes_are_compared_to_the_last_seal() {
        pollster::block_on(async {
            let mut f = Fixture::new("reverted", false).await;
            f.catalogs(&CATALOGS.replace("7.1.8", "^7.1.9"));
            f.commit("fix: range\n").await;
            f.catalogs(CATALOGS);
            f.commit("fix: revert range\n").await;
            f.seal().await;
            assert_eq!(f.released(), vec![]);

            f.catalogs("catalog:\n");
            f.commit("fix: remove\n").await;
            f.catalogs(&CATALOGS.replace("7.1.8", "^7.2.0"));
            f.commit("fix: add back\n").await;
            f.seal().await;
            assert_eq!(f.released(), released(&["dep", "optional", "peer"]));
        });
    }

    #[test]
    fn added_entry_releases_edited_manifests_only() {
        pollster::block_on(async {
            let mut f = Fixture::new("added", false).await;
            f.catalogs(&format!("{CATALOGS}  next:\n    mobx: ^8.0.0\n"));
            f.manifest("pinned", r#""dependencies": { "mobx": "catalog:next" }"#);
            f.commit("fix: use the catalog\n").await;
            f.seal().await;
            assert_eq!(f.released(), released(&["pinned"]));
            assert_eq!(
                f.changelog("packages/pinned/CHANGELOG.md"),
                "### Bugfixes\n\n- Use the catalog\n"
            );
        });
    }

    #[test]
    fn global_seal_covers_catalogs() {
        pollster::block_on(async {
            let mut f = Fixture::new("global", true).await;
            f.catalogs(&CATALOGS.replace("7.1.8", "^7.1.9"));
            f.commit("fix: range\n").await;
            f.seal().await;
            assert_eq!(f.released().len(), 6);
            assert_eq!(
                f.changelog(CHANGELOG),
                "### Bugfixes\n\n- Range\n\n### Dependencies\n\n- Updated `mobx` to ^7.1.9\n"
            );
        });
    }

    #[test]
    fn metadata_required() {
        let mut packages = packages();
        packages[0].missing_metadata = vec!["description", "license"];
        packages[3].missing_metadata = vec!["license"];
        assert_eq!(
            check_metadata(&packages).unwrap_err().to_string(),
            "crates.io requires description and license (or license-file), missing in: core (description, license), cli (license)"
        );
        assert!(check_metadata(&packages[1..3]).is_ok());
    }
}
