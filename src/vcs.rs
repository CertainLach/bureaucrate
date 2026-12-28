use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    str,
    sync::Arc,
};

use anyhow::{Context as _, Result, anyhow, bail};
use futures::{AsyncReadExt as _, StreamExt as _, TryStreamExt as _};
use gix::{objs::WriteTo as _, prelude::Write as _, refs::transaction::PreviousValue};
use jj_lib::{
    backend::{CommitId, TreeValue},
    commit::Commit,
    config::{
        ConfigGetResultExt as _, ConfigLayer, ConfigResolutionContext, ConfigSource, StackedConfig,
    },
    default_backend_factories::{default_backend_factories, default_working_copy_factories},
    fileset::{self, FilesetAliasesMap, FilesetDiagnostics, FilesetParseContext},
    git::{self, GitRefKind},
    gitignore::GitIgnoreFile,
    matchers::{EverythingMatcher, NothingMatcher},
    merged_tree::MergedTree,
    object_id::ObjectId as _,
    op_store::{RefTarget, RemoteRef},
    ref_name::{RefName, RemoteRefSymbol, WorkspaceNameBuf},
    repo::{ReadonlyRepo, Repo},
    repo_path::{RepoPath, RepoPathBuf},
    revset::{
        self, ResolvedRevsetExpression, RevsetAliasesMap, RevsetDiagnostics, RevsetExpression,
        RevsetExtensions, RevsetFilterPredicate, RevsetParseContext, RevsetStreamExt as _,
        RevsetWorkspaceContext, SymbolResolver, UserRevsetExpression,
    },
    settings::{HumanByteSize, SignBehavior, UserSettings},
    store_factories::read_commit_backend_type,
    str_util::{StringExpression, StringPattern},
    ui_path::RepoPathUiConverter,
    working_copy::SnapshotOptions,
    workspace::{
        DefaultWorkspaceLoaderFactory, WorkingCopyFreshness, Workspace, WorkspaceLoaderFactory as _,
    },
};

use crate::marker::{self, Marker};

pub struct Vcs {
    workspace: Workspace,
    repo: Arc<ReadonlyRepo>,
    settings: UserSettings,
    name: WorkspaceNameBuf,
}

pub struct Target {
    pub commit: Commit,
    pub is_wc: bool,
}

pub struct Seal {
    pub commit: Commit,
    pub marker: Marker,
}

impl Seal {
    pub fn marker_version(&self) -> Option<&semver::Version> {
        match &self.marker {
            Marker::Global(version) => Some(version),
            Marker::Local(_) => None,
        }
    }
}

pub struct Tag {
    pub name: String,
    pub message: String,
}

pub struct Finish {
    pub description: String,
    pub tags: Vec<Tag>,
    pub drop_tags: Vec<String>,
    pub operation: String,
}

impl Vcs {
    pub async fn load(path: &Path) -> Result<Self> {
        let start = dunce::canonicalize(path).with_context(|| format!("{}", path.display()))?;
        let root = start
            .ancestors()
            .find(|p| p.join(".jj").is_dir())
            .ok_or_else(|| anyhow!("no jj workspace at or above {}", start.display()))?;
        let loader = DefaultWorkspaceLoaderFactory.create(root)?;
        let settings = load_settings(loader.repo_path(), loader.workspace_root())?;
        let workspace = loader.load(
            &settings,
            &default_backend_factories(),
            &default_working_copy_factories(),
        )?;
        let name = workspace.workspace_name().to_owned();
        let repo = workspace.repo_loader().load_at_head(Some(&name)).await?;
        Ok(Self {
            workspace,
            repo,
            settings,
            name,
        })
    }

    pub fn root(&self) -> &Path {
        self.workspace.workspace_root()
    }

    async fn wc(&self) -> Result<Commit> {
        let id = self
            .repo
            .view()
            .get_wc_commit_id(&self.name)
            .ok_or_else(|| anyhow!("workspace has no working-copy commit"))?;
        Ok(self.repo.store().get_commit_async(id).await?)
    }

    pub async fn snapshot(&mut self) -> Result<MergedTree> {
        let auto_track = self
            .settings
            .get_string("snapshot.auto-track")
            .optional()?
            .unwrap_or_else(|| "all()".to_owned());
        let converter = RepoPathUiConverter::Fs {
            cwd: PathBuf::new(),
            base: PathBuf::new(),
        };
        let aliases = FilesetAliasesMap::new();
        let start_tracking = fileset::parse(
            &mut FilesetDiagnostics::new(),
            &auto_track,
            &FilesetParseContext {
                aliases_map: &aliases,
                path_converter: &converter,
            },
        )?
        .to_matcher();
        let max_new_file_size = self
            .settings
            .get_value_with(
                "snapshot.max-new-file-size",
                TryInto::<HumanByteSize>::try_into,
            )
            .optional()?
            .map_or(1 << 20, |size| size.0);
        let base_ignores = self.base_ignores()?;
        let options = SnapshotOptions {
            base_ignores,
            progress: None,
            start_tracking_matcher: start_tracking.as_ref(),
            force_tracking_matcher: &NothingMatcher,
            max_new_file_size: if max_new_file_size == 0 {
                u64::MAX
            } else {
                max_new_file_size
            },
        };

        let mut repo = self.repo.clone();
        let name = self.name.clone();
        let mut locked = self.workspace.start_working_copy_mutation().await?;
        let wc_id = repo
            .view()
            .get_wc_commit_id(&name)
            .cloned()
            .ok_or_else(|| anyhow!("workspace has no working-copy commit"))?;
        let mut wc = repo.store().get_commit_async(&wc_id).await?;
        match WorkingCopyFreshness::check_stale(locked.locked_wc(), &wc, &repo).await? {
            WorkingCopyFreshness::Fresh => {}
            WorkingCopyFreshness::Updated(op) => {
                repo = repo.reload_at(&op).await?;
                let id = repo
                    .view()
                    .get_wc_commit_id(&name)
                    .cloned()
                    .ok_or_else(|| anyhow!("workspace has no working-copy commit"))?;
                wc = repo.store().get_commit_async(&id).await?;
            }
            WorkingCopyFreshness::WorkingCopyStale => {
                bail!("working copy is stale, run `jj workspace update-stale`")
            }
            WorkingCopyFreshness::SiblingOperation => {
                bail!("working copy operation diverged from repo, run `jj op integrate`")
            }
        }
        let (tree, _) = locked.locked_wc().snapshot(&options).await?;
        if tree.tree_ids_and_labels() != wc.tree().tree_ids_and_labels() {
            let mut tx = repo.start_transaction();
            tx.set_workspace_name(&name);
            tx.set_is_snapshot(true);
            let new_wc = tx
                .repo_mut()
                .rewrite_commit(&wc)
                .await
                .set_tree(tree.clone())
                .write()
                .await?;
            tx.repo_mut()
                .set_wc_commit(name.clone(), new_wc.id().clone())?;
            tx.repo_mut().rebase_descendants().await?;
            repo = tx.commit("snapshot working copy").await?;
        }
        locked.finish(repo.op_id().clone()).await?;
        self.repo = repo;
        Ok(tree)
    }

    fn base_ignores(&self) -> Result<Arc<GitIgnoreFile>> {
        let home = etcetera::home_dir().ok();
        let xdg_ignore = || {
            std::env::var("XDG_CONFIG_HOME")
                .ok()
                .filter(|x| !x.is_empty())
                .map(PathBuf::from)
                .or_else(|| home.as_ref().map(|h| h.join(".config")))
                .map(|x| x.join("git").join("ignore"))
        };
        let mut ignores = GitIgnoreFile::empty();
        if let Ok(backend) = git::get_git_backend(self.repo.store()) {
            let git_repo = backend.git_repo();
            let config = git_repo.config_snapshot();
            let excludes = match config.string("core.excludesFile") {
                Some(value) => str::from_utf8(&value).ok().map(|value| {
                    self.root()
                        .join(jj_lib::file_util::expand_home_path(value, home.as_deref()))
                }),
                None => xdg_ignore(),
            };
            if let Some(path) = excludes {
                ignores = ignores.chain_with_file(RepoPath::root(), path)?;
            }
            ignores = ignores.chain_with_file(
                RepoPath::root(),
                backend.git_repo_path().join("info").join("exclude"),
            )?;
        }
        Ok(ignores)
    }

    pub async fn target(&self) -> Result<Target> {
        let wc = self.wc().await?;
        let empty = wc
            .parent_tree(self.repo.index())
            .await?
            .tree_ids_and_labels()
            == wc.tree().tree_ids_and_labels();
        if empty && wc.description().trim().is_empty() && wc.parent_ids().len() == 1 {
            let parent = self
                .repo
                .store()
                .get_commit_async(&wc.parent_ids()[0])
                .await?;
            if parent.id() == self.repo.store().root_commit_id() {
                bail!("nothing to mark: @ is empty and its parent is the root commit");
            }
            return Ok(Target {
                commit: parent,
                is_wc: false,
            });
        }
        Ok(Target {
            commit: wc,
            is_wc: true,
        })
    }

    fn remote_refs(&self) -> impl Iterator<Item = (RemoteRefSymbol<'_>, &RemoteRef)> {
        let view = self.repo.view();
        view.all_remote_bookmarks()
            .chain(view.all_remote_tags())
            .filter(|(symbol, _)| {
                symbol.remote.as_str() != git::REMOTE_NAME_FOR_LOCAL_GIT_REPO.as_str()
            })
    }

    pub async fn is_pushed(&self, commit: &Commit) -> Result<Option<String>> {
        for (symbol, remote_ref) in self.remote_refs() {
            for id in remote_ref.target.adds().flatten() {
                if self.repo.index().is_ancestor(commit.id(), id).await? {
                    return Ok(Some(symbol.to_string()));
                }
            }
        }
        Ok(None)
    }

    fn published_heads(&self) -> Vec<CommitId> {
        self.remote_refs()
            .flat_map(|(_, remote_ref)| remote_ref.target.adds().flatten().cloned())
            .collect()
    }

    async fn tagged_elsewhere(&self, target: &Commit) -> Result<Vec<CommitId>> {
        let mut heads = vec![];
        for (_, ref_target) in self.repo.view().local_tags() {
            let Some(id) = ref_target.as_normal() else {
                continue;
            };
            let tagged = self.repo.store().get_commit_async(id).await?;
            if tagged.change_id() != target.change_id() {
                heads.push(id.clone());
            }
        }
        Ok(heads)
    }

    fn sign_on_push_revset(&self) -> Result<String> {
        if let Some(text) = self
            .settings
            .get_string("revsets.git-sign-on-push")
            .optional()?
        {
            return Ok(text);
        }
        let legacy = self.settings.get_bool("git.sign-on-push")?;
        Ok(if legacy { "~signed() & mine()" } else { "none()" }.to_owned())
    }

    async fn sign_on_push(
        &self,
        repo: &dyn Repo,
        sealed: &Commit,
        tagged: Vec<CommitId>,
    ) -> Result<Vec<CommitId>> {
        let text = self.sign_on_push_revset()?;
        let key = "revsets.git-sign-on-push";
        let sealed_expr = RevsetExpression::commit(sealed.id().clone());
        let published =
            RevsetExpression::commits(self.published_heads()).union(&RevsetExpression::root());
        let tagged = RevsetExpression::commits(tagged);
        let skipped = self
            .user_revset(
                repo,
                key,
                &text,
                &published
                    .range(&tagged)
                    .intersection(&sealed_expr.ancestors()),
            )
            .await?;
        if !skipped.is_empty() {
            tracing::warn!(
                "{} commit(s) below existing local tags won't be signed",
                skipped.len()
            );
        }
        let commits = self
            .user_revset(
                repo,
                key,
                &text,
                &published.union(&tagged).range(&sealed_expr),
            )
            .await?;
        Ok(commits.into_iter().map(|c| c.id().clone()).collect())
    }

    pub async fn private_commits(&self, target: &Commit) -> Result<Vec<Commit>> {
        let text = self.settings.get_string("git.private-commits")?;
        let unpublished = RevsetExpression::commits(self.published_heads())
            .union(&RevsetExpression::root())
            .range(&RevsetExpression::commit(target.id().clone()));
        self.user_revset(
            self.repo.as_ref(),
            "git.private-commits",
            &text,
            &unpublished,
        )
        .await
    }

    async fn user_revset(
        &self,
        repo: &dyn Repo,
        key: &str,
        text: &str,
        within: &Arc<UserRevsetExpression>,
    ) -> Result<Vec<Commit>> {
        let mut aliases = RevsetAliasesMap::new();
        for layer in self.settings.config().layers() {
            let Ok(Some(table)) = layer.look_up_table("revset-aliases") else {
                continue;
            };
            for (decl, item) in table.iter() {
                let definition = match item.as_table_like() {
                    Some(t) => t.get("definition").and_then(|i| i.as_str()),
                    None => item.as_str(),
                };
                match definition.map(|d| aliases.insert(decl, d, None)) {
                    Some(Ok(())) => {}
                    Some(Err(e)) => tracing::warn!("ignoring revset-aliases.{decl}: {e}"),
                    None => tracing::warn!("ignoring revset-aliases.{decl}: not a string"),
                }
            }
        }
        let converter = RepoPathUiConverter::Fs {
            cwd: self.root().to_owned(),
            base: self.root().to_owned(),
        };
        let fileset_aliases = FilesetAliasesMap::new();
        let extensions = RevsetExtensions::new();
        let context = RevsetParseContext {
            aliases_map: &aliases,
            local_variables: HashMap::new(),
            user_email: self.settings.user_email(),
            current_time: jiff::ZonedDateTime::now(),
            default_ignored_remote: git::get_git_backend(self.repo.store())
                .is_ok()
                .then_some(git::REMOTE_NAME_FOR_LOCAL_GIT_REPO),
            fileset_aliases_map: &fileset_aliases,
            extensions: &extensions,
            workspace: Some(RevsetWorkspaceContext {
                path_converter: &converter,
                workspace_name: &self.name,
            }),
        };
        let parsed = revset::parse(&mut RevsetDiagnostics::new(), text, &context)
            .with_context(|| format!("{key} = {text:?}"))?;
        let resolved = parsed
            .intersection(within)
            .resolve_user_expression(
                repo,
                &SymbolResolver::new(repo, extensions.symbol_resolvers()),
            )
            .await?;
        Ok(resolved
            .evaluate()?
            .stream()
            .commits(repo.store())
            .try_collect()
            .await?)
    }

    pub async fn seals(&self, target: &Commit, include_target: bool) -> Result<Vec<Seal>> {
        let mut candidates = ResolvedRevsetExpression::commit(target.id().clone()).ancestors();
        if !include_target {
            candidates = candidates.minus(&ResolvedRevsetExpression::commit(target.id().clone()));
        }
        let pattern = StringPattern::regex(&format!("(?m)^{}:", marker::TRAILER))?;
        let filtered = candidates.filtered(RevsetFilterPredicate::Description(
            StringExpression::pattern(pattern),
        ));
        let revset = filtered.evaluate(self.repo.as_ref())?;
        let found: Vec<Commit> = revset
            .stream()
            .commits(self.repo.store())
            .try_collect()
            .await?;
        let mut verified = HashMap::new();
        for commit in found {
            if let Some(marker) = marker::parse(commit.description())? {
                verified.insert(commit.id().clone(), (commit, marker));
            }
        }
        if verified.is_empty() {
            return Ok(vec![]);
        }
        let heads = ResolvedRevsetExpression::commits(verified.keys().cloned().collect()).heads();
        let revset = heads.evaluate(self.repo.as_ref())?;
        let head_ids: Vec<CommitId> = revset.stream().try_collect().await?;
        Ok(head_ids
            .into_iter()
            .filter_map(|id| verified.remove(&id))
            .map(|(commit, marker)| Seal { commit, marker })
            .collect())
    }

    pub async fn first_parent_seal(
        &self,
        target: &Commit,
        seals: &[Seal],
    ) -> Result<Option<usize>> {
        let mut commit = target.clone();
        loop {
            if let Some(i) = seals.iter().position(|s| s.commit.id() == commit.id()) {
                return Ok(Some(i));
            }
            let Some(parent) = commit.parent_ids().first().cloned() else {
                return Ok(None);
            };
            commit = self.repo.store().get_commit_async(&parent).await?;
        }
    }

    pub async fn range(&self, bases: &[&Commit], target: &Commit) -> Result<Vec<Commit>> {
        let expr =
            ResolvedRevsetExpression::commits(bases.iter().map(|c| c.id().clone()).collect())
                .range(&ResolvedRevsetExpression::commit(target.id().clone()));
        let revset = expr.evaluate(self.repo.as_ref())?;
        let mut commits: Vec<Commit> = revset
            .stream()
            .commits(self.repo.store())
            .try_collect()
            .await?;
        commits.reverse();
        Ok(commits)
    }

    pub async fn changed_paths(&self, commit: &Commit) -> Result<Vec<RepoPathBuf>> {
        let from = commit.parent_tree(self.repo.index()).await?;
        let to = commit.tree();
        let mut stream = from.diff(&to, &EverythingMatcher);
        let mut paths = vec![];
        while let Some(entry) = stream.next().await {
            entry.values?;
            paths.push(entry.path);
        }
        Ok(paths)
    }

    pub async fn file_paths(&self, tree: &MergedTree) -> Result<Vec<RepoPathBuf>> {
        Ok(tree
            .entries()
            .map(|(path, value)| value.map(|_| path))
            .try_collect()
            .await?)
    }

    pub async fn parent_tree(&self, commit: &Commit) -> Result<MergedTree> {
        Ok(commit.parent_tree(self.repo.index()).await?)
    }

    pub async fn read_file(&self, tree: &MergedTree, path: &RepoPath) -> Result<Option<String>> {
        let value = tree.path_value(path).await?;
        let Some(Some(TreeValue::File { id, .. })) = value.as_resolved() else {
            return Ok(None);
        };
        let mut reader = self.repo.store().read_file(path, id).await?;
        let mut buf = vec![];
        reader.read_to_end(&mut buf).await?;
        Ok(Some(String::from_utf8(buf).with_context(|| {
            format!("{} is not utf-8", path.as_internal_file_string())
        })?))
    }

    pub async fn tag(&self, name: &str) -> Result<Option<Commit>> {
        let target = self.repo.view().get_local_tag(RefName::new(name));
        match target.as_normal() {
            Some(id) => Ok(Some(self.repo.store().get_commit_async(id).await?)),
            None if target.is_absent() => Ok(None),
            None => bail!("tag {name} is conflicted"),
        }
    }

    pub async fn tags_on_change(&self, commit: &Commit) -> Result<Vec<String>> {
        let mut out = vec![];
        for (name, target) in self.repo.view().local_tags() {
            let Some(id) = target.as_normal() else {
                continue;
            };
            let tagged = self.repo.store().get_commit_async(id).await?;
            if tagged.change_id() == commit.change_id() {
                out.push(name.as_str().to_owned());
            }
        }
        Ok(out)
    }

    pub async fn finish(&mut self, target: &Target, finish: Finish) -> Result<Commit> {
        let wc_tree = self.snapshot().await?;
        let behavior = self.settings.sign_settings().behavior;
        let tagged = self.tagged_elsewhere(&target.commit).await?;
        let name = self.name.clone();
        let mut tx = self.repo.start_transaction();
        tx.set_workspace_name(&name);
        let wc_id = tx
            .repo()
            .view()
            .get_wc_commit_id(&name)
            .cloned()
            .ok_or_else(|| anyhow!("workspace has no working-copy commit"))?;
        let wc = tx.repo().store().get_commit_async(&wc_id).await?;
        let (sealed, new_wc) = if target.is_wc {
            let sealed = tx
                .repo_mut()
                .rewrite_commit(&wc)
                .await
                .set_description(finish.description)
                .set_sign_behavior(behavior)
                .write()
                .await?;
            let new_wc = tx
                .repo_mut()
                .new_commit(vec![sealed.id().clone()], sealed.tree())
                .write()
                .await?;
            tx.repo_mut().edit(name.clone(), &new_wc).await?;
            tx.repo_mut().rebase_descendants().await?;
            (sealed, new_wc)
        } else {
            let sealed = tx
                .repo_mut()
                .rewrite_commit(&target.commit)
                .await
                .set_tree(wc_tree.clone())
                .set_description(finish.description)
                .set_sign_behavior(behavior)
                .write()
                .await?;
            tx.repo_mut().rebase_descendants().await?;
            let id = tx
                .repo()
                .view()
                .get_wc_commit_id(&name)
                .cloned()
                .ok_or_else(|| anyhow!("workspace has no working-copy commit"))?;
            let new_wc = tx.repo().store().get_commit_async(&id).await?;
            (sealed, new_wc)
        };
        let to_sign = self.sign_on_push(tx.repo(), &sealed, tagged).await?;
        let (sealed, new_wc) = if to_sign.is_empty() {
            (sealed, new_wc)
        } else {
            if !self.repo.store().signer().can_sign() {
                bail!(
                    "revsets.git-sign-on-push matches {} commit(s), but no signing.backend is configured",
                    to_sign.len()
                );
            }
            let mut rewritten = HashMap::new();
            tx.repo_mut()
                .transform_descendants(to_sign.clone(), async |rewriter| {
                    let old = rewriter.old_commit().id().clone();
                    let behavior = if to_sign.contains(&old) {
                        SignBehavior::Force
                    } else {
                        SignBehavior::Keep
                    };
                    let new = rewriter
                        .reparent()
                        .await
                        .set_sign_behavior(behavior)
                        .write()
                        .await?;
                    rewritten.insert(old, new);
                    Ok(())
                })
                .await?;
            tx.repo_mut().rebase_descendants().await?;
            let sealed = rewritten.remove(sealed.id()).unwrap_or(sealed);
            let new_wc = rewritten.remove(new_wc.id()).unwrap_or(new_wc);
            (sealed, new_wc)
        };
        let sign_tags = (sealed.is_signed()
            || matches!(behavior, SignBehavior::Own | SignBehavior::Force))
            && self.repo.store().signer().can_sign();
        let annotated = self.write_tags(&sealed, &finish.tags, sign_tags)?;
        for tag in &finish.drop_tags {
            tx.repo_mut()
                .set_local_tag_target(RefName::new(tag), RefTarget::absent());
        }
        for tag in &finish.tags {
            tx.repo_mut().set_local_tag_target(
                RefName::new(&tag.name),
                RefTarget::normal(sealed.id().clone()),
            );
        }
        let failed_tags = if self.is_colocated() {
            git::reset_head(
                tx.repo_mut(),
                &name,
                self.workspace.workspace_root(),
                (Some(&wc), &new_wc),
            )
            .await?;
            git::export_refs(tx.repo_mut())?.failed_tags
        } else if git::get_git_backend(self.repo.store()).is_ok() {
            let touched: Vec<&str> = finish
                .tags
                .iter()
                .map(|t| t.name.as_str())
                .chain(finish.drop_tags.iter().map(String::as_str))
                .collect();
            git::export_some_refs(tx.repo_mut(), |kind, symbol| {
                matches!(kind, GitRefKind::Tag) && touched.contains(&symbol.name.as_str())
            })?
            .failed_tags
        } else {
            vec![]
        };
        for (symbol, reason) in &failed_tags {
            tracing::warn!("failed to export tag {symbol} to git: {reason}");
        }
        for (tag, id) in annotated {
            if failed_tags.iter().any(|(s, _)| s.name.as_str() == tag) {
                continue;
            }
            self.annotate(&sealed, &tag, id, &finish.operation);
        }
        let repo = tx.commit(finish.operation).await?;
        self.workspace
            .check_out(repo.op_id().clone(), Some(&wc_tree), &new_wc)
            .await?;
        self.repo = repo;
        Ok(sealed)
    }

    fn write_tags(
        &self,
        commit: &Commit,
        tags: &[Tag],
        sign: bool,
    ) -> Result<Vec<(String, gix::ObjectId)>> {
        let Ok(git_repo) = git::get_git_repo(self.repo.store()) else {
            return Ok(vec![]);
        };
        let target = git_oid(commit);
        let signature = self.settings.signature();
        let tagger = gix::actor::Signature {
            name: signature.name.into(),
            email: signature.email.into(),
            time: gix::date::Time::new(
                signature.timestamp.timestamp.0.div_euclid(1000),
                signature.timestamp.tz_offset * 60,
            ),
        };
        let mut out = vec![];
        for tag in tags {
            let object = gix::objs::Tag {
                target,
                target_kind: gix::objs::Kind::Commit,
                name: tag.name.as_str().into(),
                tagger: Some(tagger.clone()),
                message: format!("{}\n", tag.message.trim_end()).into(),
                signature: None,
            };
            let mut buf = vec![];
            object.write_to(&mut buf)?;
            if sign {
                let signature = self.repo.store().signer().sign(&buf, None)?;
                buf.extend(signature);
            }
            let id = git_repo
                .write_buf(gix::objs::Kind::Tag, &buf)
                .map_err(|e| anyhow::Error::from_boxed(e.into()))?;
            out.push((tag.name.clone(), id));
        }
        Ok(out)
    }

    fn annotate(&self, commit: &Commit, tag: &str, id: gix::ObjectId, operation: &str) {
        let result = git::get_git_repo(self.repo.store())
            .map_err(anyhow::Error::from)
            .and_then(|git_repo| {
                git_repo.reference(
                    format!("refs/tags/{tag}"),
                    id,
                    PreviousValue::MustExistAndMatch(gix::refs::Target::Object(git_oid(commit))),
                    operation,
                )?;
                Ok(())
            });
        if let Err(e) = result {
            tracing::warn!("tag {tag} stays lightweight: {e:#}");
        }
    }

    fn is_colocated(&self) -> bool {
        git::get_git_backend(self.repo.store())
            .is_ok_and(|backend| backend.open_git_repo_at_workdir(self.root()).is_ok())
    }
}

fn git_oid(commit: &Commit) -> gix::ObjectId {
    gix::ObjectId::from_bytes_or_panic(commit.id().as_bytes())
}

fn config_dir() -> Option<PathBuf> {
    use etcetera::BaseStrategy as _;
    etcetera::choose_base_strategy()
        .ok()
        .map(|s| s.config_dir())
}

fn load_settings(repo_path: &Path, workspace_root: &Path) -> Result<UserSettings> {
    let home = etcetera::home_dir().ok();
    let hostname = whoami::hostname().unwrap_or_default();
    let username = whoami::username().unwrap_or_default();

    let mut config = StackedConfig::with_defaults();
    config.add_layer(ConfigLayer::parse(
        ConfigSource::Default,
        "[snapshot]\nauto-track = \"all()\"\nmax-new-file-size = \"1MiB\"\n[git]\nprivate-commits = \"none()\"\nsign-on-push = false\n",
    )?);
    let mut env_base = ConfigLayer::empty(ConfigSource::EnvBase);
    env_base.set_value("operation.hostname", hostname.clone())?;
    env_base.set_value("operation.username", username)?;
    config.add_layer(env_base);

    let jj_config_dir = config_dir().map(|d| d.join("jj"));
    let user_paths: Vec<PathBuf> = match std::env::var_os("JJ_CONFIG") {
        Some(paths) => std::env::split_paths(&paths).collect(),
        None => home
            .iter()
            .map(|h| h.join(".jjconfig.toml"))
            .chain(
                jj_config_dir
                    .iter()
                    .flat_map(|d| [d.join("config.toml"), d.join("conf.d")]),
            )
            .collect(),
    };
    for path in user_paths {
        if path.is_dir() {
            config.load_dir(ConfigSource::User, &path)?;
        } else if path.is_file() {
            config.load_file(ConfigSource::User, &path)?;
        }
    }

    let secure = |id_file: PathBuf, kind: &str, legacy: PathBuf| -> Option<PathBuf> {
        let id = std::fs::read_to_string(id_file).ok();
        match id {
            Some(id) => jj_config_dir
                .as_ref()
                .map(|d| d.join(kind).join(id.trim()).join("config.toml")),
            None => Some(legacy),
        }
    };
    if let Some(path) = secure(
        repo_path.join("config-id"),
        "repos",
        repo_path.join("config.toml"),
    ) && path.is_file()
    {
        config.load_file(ConfigSource::Repo, &path)?;
    }
    let jj_dir = workspace_root.join(".jj");
    if let Some(path) = secure(
        jj_dir.join("workspace-config-id"),
        "workspaces",
        jj_dir.join("workspace-config.toml"),
    ) && path.is_file()
    {
        config.load_file(ConfigSource::Workspace, &path)?;
    }

    let mut overrides = ConfigLayer::empty(ConfigSource::EnvOverrides);
    for (var, key) in [("JJ_USER", "user.name"), ("JJ_EMAIL", "user.email")] {
        if let Ok(value) = std::env::var(var) {
            overrides.set_value(key, value)?;
        }
    }
    config.add_layer(overrides);

    let environment: HashMap<String, String> = std::env::vars().collect();
    let commit_backend_name = read_commit_backend_type(repo_path).ok();
    let config = jj_lib::config::resolve(
        &config,
        &ConfigResolutionContext {
            home_dir: home.as_deref(),
            repo_path: Some(repo_path),
            workspace_path: Some(workspace_root),
            commit_backend_name: commit_backend_name.as_deref(),
            command: None,
            hostname: &hostname,
            environment: &environment,
        },
    )?;
    Ok(UserSettings::from_config_and_home_dir(config, home)?)
}
