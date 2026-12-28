use std::collections::BTreeMap;

use anyhow::{Result, bail};
use semver::Version;

use crate::{
    bump::Bump,
    marker::{self, Marker},
    prompt,
    seal::{
        annotation, check_metadata, check_private, check_rewritable, check_tags, short, tag_name,
    },
    vcs::{Finish, Vcs},
    workspace::{Edits, Package, Workspace},
};

#[derive(clap::Args)]
#[command(group(clap::ArgGroup::new("mode").required(true)))]
pub struct Opts {
    #[arg(long, group = "mode")]
    pub global: bool,
    #[arg(long, group = "mode")]
    pub local: bool,
    #[arg(long, requires = "global")]
    pub version: Option<Version>,
    #[arg(short, long)]
    pub interactive: bool,
}

pub async fn run(vcs: &mut Vcs, opts: Opts) -> Result<()> {
    vcs.snapshot().await?;
    let target = vcs.target().await?;
    if let Some(seal) = vcs.seals(&target.commit, true).await?.first() {
        bail!(
            "already initialized: {} is sealed ({})",
            short(&seal.commit),
            seal.marker
        );
    }
    let ws = Workspace::discover(vcs.root())?;
    let published: Vec<&Package> = ws.published().collect();
    let Some(first) = published.first() else {
        bail!("no publishable packages found in {}", vcs.root().display());
    };

    let mut edits = Edits::new(vcs.root());
    let (marker, tags) = if opts.global {
        let (version, set) = match opts.version {
            Some(version) => (version, true),
            None => {
                let mismatched: Vec<String> = published
                    .iter()
                    .filter(|p| p.version != first.version)
                    .map(|p| format!("{} {}", p.name, p.version))
                    .collect();
                if !mismatched.is_empty() {
                    bail!(
                        "packages don't share one version ({} {} vs {}); pass --version",
                        first.name,
                        first.version,
                        mismatched.join(", ")
                    );
                }
                let bump = if opts.interactive {
                    prompt::bump(
                        &format!("Bump {} before sealing", first.version),
                        &Bump::BASIC,
                        Bump::None,
                        Some(&first.version),
                    )?
                } else {
                    Bump::None
                };
                (bump.apply(&first.version), bump != Bump::None)
            }
        };
        if set {
            let versions: BTreeMap<String, Version> = published
                .iter()
                .map(|p| (p.name.clone(), version.clone()))
                .collect();
            ws.set_versions(&mut edits, &versions)?;
        }
        let tags = vec![format!("v{version}")];
        (Marker::Global(version), tags)
    } else {
        let mut versions: BTreeMap<String, Version> = BTreeMap::new();
        if opts.interactive {
            for p in &published {
                let bump = prompt::bump(
                    &format!("Bump {} {} before sealing", p.name, p.version),
                    &Bump::BASIC,
                    Bump::None,
                    Some(&p.version),
                )?;
                if bump != Bump::None {
                    versions.insert(p.name.clone(), bump.apply(&p.version));
                }
            }
        }
        if !versions.is_empty() {
            ws.set_versions(&mut edits, &versions)?;
        }
        let mut tags = vec![];
        for p in &published {
            let tag = tag_name(&p.name, versions.get(&p.name).unwrap_or(&p.version));
            match vcs.tag(&tag).await? {
                None => tags.push(tag),
                Some(tagged) if tagged.change_id() == target.commit.change_id() => tags.push(tag),
                Some(tagged) => {
                    tracing::warn!("tag {tag} already exists on {}, leaving it", short(&tagged));
                }
            }
        }
        (Marker::Local(0), tags)
    };
    check_metadata(published.iter().copied())?;
    check_tags(vcs, &target, &tags).await?;
    check_private(vcs, &target, false).await?;
    check_rewritable(vcs, &target).await?;

    edits.write()?;
    let sealed = vcs
        .finish(
            &target,
            Finish {
                description: marker::apply(target.commit.description(), &marker),
                tags: tags.iter().map(|t| annotation(t, "")).collect(),
                drop_tags: vec![],
                operation: format!("bureaucrate init ({marker})"),
            },
        )
        .await?;
    println!("Sealed {} as {marker}", short(&sealed));
    if !tags.is_empty() {
        println!("Tags: {}", tags.join(", "));
    }
    Ok(())
}
