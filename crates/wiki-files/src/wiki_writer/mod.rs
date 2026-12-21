pub mod archive;
mod history;
mod lock;
pub mod references;

use jiff::Timestamp;
use std::path::{Component, Path, PathBuf};

use kernel::wiki::builder::WikiWriteError;
use kernel::wiki::page::WikiSlug;
use kernel::wiki::page::archive::{archive_directory, legacy_archive_path};
use kernel::wiki::page::bound::{Archived, MergeBase, rebase};
use kernel::wiki::page::lead::stable_summary;
use kernel::wiki::page::{
    PagePatch, WikiPage, apply_patch, normalize_slug, parse_wiki_page, serialize_wiki_page,
};
#[cfg(feature = "git-fault")]
use parking_lot::Mutex;
#[cfg(feature = "git-fault")]
use std::sync::LazyLock;
#[cfg(feature = "git-fault")]
use std::sync::atomic::AtomicU64;
#[cfg(feature = "git-fault")]
use std::sync::atomic::Ordering;
use tokio::process::Command;

use lock::WriterLock;

#[derive(Debug, Clone)]
pub struct WikiRepository {
    root: PathBuf,
    sql_references: bool,
}

#[derive(Debug)]
pub struct AppliedPage {
    pub page: WikiPage,
    pub git_sha: String,
}

impl WikiRepository {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            sql_references: false,
        }
    }

    pub fn for_store(root: PathBuf) -> Self {
        Self {
            root,
            sql_references: true,
        }
    }

    pub async fn read_unlocked(&self, slug: &WikiSlug) -> Result<Option<WikiPage>, WikiWriteError> {
        let root = canonical_path(&self.root).await?;
        read_page(&root, slug, self.sql_references).await
    }

    pub async fn history_since(
        &self,
        slug: &WikiSlug,
        since: Timestamp,
    ) -> Result<Vec<kernel::wiki::page::WikiHistoryEntry>, WikiWriteError> {
        let root = canonical_path(&self.root).await?;
        history::since(&root, slug, since).await
    }

    #[doc = "Wiki writer lock order.

Take any route lease (store apply, then conversation apply) or entity identity
locks before the repository. Then take transactional summary fences (store
reference, then conversation references) and do the database writes. Hold the
repository through commit or rollback. Never wait for a repository while
holding a reference fence, or acquire a second repository lock while holding
the first.

Merge and summary publication never take the repository lock. They can queue
for an exclusive reference fence while a wiki writer holds the repository.
An earlier reference holder must be able to finish without needing that
repository. Entity-only writers therefore also acquire identity locks before
reference fences. Direct entity publication detaches its connection so a
repository holder can still acquire a pooled connection."]
    pub async fn lock(&self) -> Result<LockedRepository, WikiWriteError> {
        let root = prepare_root(&self.root).await?;
        let lock = WriterLock::acquire(&root).await?;
        Ok(LockedRepository {
            root,
            lock,
            sql_references: self.sql_references,
        })
    }

    pub async fn try_lock(&self) -> Result<Option<LockedRepository>, WikiWriteError> {
        let root = prepare_root(&self.root).await?;
        let Some(lock) = WriterLock::try_acquire(&root).await? else {
            return Ok(None);
        };
        Ok(Some(LockedRepository {
            root,
            lock,
            sql_references: self.sql_references,
        }))
    }
}

#[derive(Debug)]
pub struct LockedRepository {
    root: PathBuf,
    sql_references: bool,
    lock: WriterLock,
}

impl LockedRepository {
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub async fn apply(
        &mut self,
        patch: PagePatch,
        provenance: &str,
        merge: Option<&MergeBase>,
    ) -> Result<AppliedPage, WikiWriteError> {
        apply_locked(&self.root, patch, provenance, merge, self.sql_references).await
    }

    pub async fn read(&self, slug: &str) -> Result<Option<WikiPage>, WikiWriteError> {
        let slug = WikiSlug::try_from(normalize_slug(slug))?;
        ensure_repo(&self.root).await?;
        read_page(&self.root, &slug, self.sql_references).await
    }

    pub async fn fold(
        &mut self,
        page: &mut WikiPage,
        removed: &[String],
        message: &str,
        now: Timestamp,
    ) -> Result<String, WikiWriteError> {
        fold_archived(
            &self.root,
            page,
            (removed, Vec::new()),
            message,
            now,
            self.sql_references,
        )
        .await
    }

    pub async fn occupied(&self, slug: &WikiSlug) -> Result<bool, WikiWriteError> {
        ensure_repo(&self.root).await?;
        occupied(&self.root, canonical(slug)?).await
    }

    pub async fn create(
        &mut self,
        page: &mut WikiPage,
        message: &str,
        now: Timestamp,
    ) -> Result<Option<String>, WikiWriteError> {
        let slug = canonical(&page.meta.slug)?;
        sync(&self.root).await?;
        if occupied(&self.root, slug).await? {
            return Ok(None);
        }
        let mut paths = archive::bound(&self.root, None, page, now, Vec::new()).await?;
        paths.insert(0, store_page(&self.root, page).await?);
        commit(&self.root, &paths, message).await.map(Some)
    }

    pub async fn recompile(
        &mut self,
        page: &mut WikiPage,
        archived: Vec<Archived>,
        message: &str,
        now: Timestamp,
    ) -> Result<String, WikiWriteError> {
        fold_archived(
            &self.root,
            page,
            (&[], archived),
            message,
            now,
            self.sql_references,
        )
        .await
    }

    pub async fn remove(
        &mut self,
        removed: &[String],
        message: &str,
    ) -> Result<String, WikiWriteError> {
        remove_locked(&self.root, removed, message).await
    }

    pub async fn release(self) -> Result<(), WikiWriteError> {
        self.lock.release().await
    }
}

async fn canonical_path(path: &Path) -> std::io::Result<PathBuf> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || dunce::canonicalize(path))
        .await
        .map_err(std::io::Error::other)?
}

async fn prepare_root(root: &Path) -> Result<PathBuf, WikiWriteError> {
    if !root.is_absolute() || root.components().any(|part| part == Component::ParentDir) {
        return Err(WikiWriteError::Containment(root.to_path_buf()));
    }
    let mut ancestor = PathBuf::new();
    for component in root.components() {
        ancestor.push(component);
        if matches!(component, Component::Prefix(_)) {
            continue;
        }
        reject_symlink(&ancestor).await?;
    }
    tokio::fs::create_dir_all(root).await?;
    Ok(canonical_path(root).await?)
}

pub(super) async fn reject_symlink(path: &Path) -> Result<(), WikiWriteError> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(WikiWriteError::Containment(path.to_path_buf()))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

async fn ensure_repo(root: &Path) -> Result<(), WikiWriteError> {
    let topics = root.join("topics");
    reject_symlink(&topics).await?;
    tokio::fs::create_dir_all(&topics).await?;
    let topics = canonical_path(&topics).await?;
    if !topics.starts_with(root) {
        return Err(WikiWriteError::Containment(topics));
    }
    let git_path = root.join(".git");
    reject_symlink(&git_path).await?;
    if tokio::fs::try_exists(&git_path).await? {
        if !tokio::fs::metadata(&git_path).await?.is_dir() {
            return Err(WikiWriteError::Containment(git_path));
        }
    } else {
        git(root, &["init", "-b", "main", "."]).await?;
    }
    reject_symlink(&git_path.join("config")).await?;
    let top = git(root, &["rev-parse", "--show-toplevel"]).await?;
    let top = canonical_path(Path::new(top.trim())).await?;
    if top != root {
        return Err(WikiWriteError::Containment(top));
    }
    git(root, &["config", "--local", "user.name", "RivetOS Wiki"]).await?;
    git(
        root,
        &["config", "--local", "user.email", "wiki@rivetos.dev"],
    )
    .await?;
    Ok(())
}

async fn apply_locked(
    root: &Path,
    mut patch: PagePatch,
    provenance: &str,
    merge: Option<&MergeBase>,
    sql_references: bool,
) -> Result<AppliedPage, WikiWriteError> {
    let slug = WikiSlug::try_from(normalize_slug(&patch.slug))?;
    sync(root).await?;
    let previous = read_page(root, &slug, sql_references).await?;
    if let (Some(base), Some(current)) = (merge, previous.as_ref()) {
        patch.current_state = patch
            .current_state
            .map(|state| stable_summary(&current.current_state, &state));
        patch.article = patch
            .article
            .map(|article| rebase(&base.article, &article, &current.article));
    } else if let Some(current) = previous
        .as_ref()
        .filter(|page| !page.current_state.trim().is_empty())
        && let Some(delta) = patch.summary_delta.take()
    {
        patch.current_state = Some(stable_summary(&current.current_state, &delta));
        patch.allow_shrink = true;
    }
    let at = patch.verified_at;
    let prefix: String = provenance.chars().take(8).collect();
    let message = format!(
        "wiki({}): {} from summary {prefix}\n\nProvenance: summary {provenance}\nPipeline: wiki-v7",
        slug.as_ref(),
        patch.action
    );
    let mut page = apply_patch(previous.clone(), patch)?;
    let mut paths = archive::bound(root, previous.as_ref(), &mut page, at, Vec::new()).await?;
    paths.insert(0, store_page(root, &page).await?);
    let git_sha = commit(root, &paths, &message).await?;
    Ok(AppliedPage { page, git_sha })
}

async fn fold_archived(
    root: &Path,
    page: &mut WikiPage,
    (removed, extra): (&[String], Vec<Archived>),
    message: &str,
    now: Timestamp,
    sql_references: bool,
) -> Result<String, WikiWriteError> {
    sync(root).await?;
    let previous = read_page(root, &page.meta.slug, sql_references).await?;
    let archived = archive::bound(root, previous.as_ref(), page, now, extra).await?;
    let mut paths = vec![store_page(root, page).await?];
    paths.extend(archived);
    paths.extend(remove_files(root, removed).await?);
    commit(root, &paths, message).await
}

async fn remove_locked(
    root: &Path,
    removed: &[String],
    message: &str,
) -> Result<String, WikiWriteError> {
    sync(root).await?;
    let paths = remove_files(root, removed).await?;
    commit(root, &paths, message).await
}

async fn remove_files(root: &Path, removed: &[String]) -> Result<Vec<String>, WikiWriteError> {
    let mut paths = Vec::new();
    for slug in removed {
        let slug = WikiSlug::try_from(normalize_slug(slug))?;
        let relative = topic_path(&slug);
        reject_symlink(&root.join(&relative)).await?;
        git(
            root,
            &["rm", "-q", "--cached", "--ignore-unmatch", "--", &relative],
        )
        .await?;
        match tokio::fs::remove_file(root.join(&relative)).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        paths.push(relative);
    }
    Ok(paths)
}

async fn sync(root: &Path) -> Result<(), WikiWriteError> {
    ensure_repo(root).await?;
    if tracks_upstream(root).await? {
        #[expect(clippy::let_underscore_must_use)]
        let _: Result<String, WikiWriteError> = git(root, &["pull", "--rebase"])
            .await
            .inspect_err(|error| tracing::warn!(%error, "wiki pull failed; applying local patch"));
    }
    reject_symlink(&root.join("topics")).await
}

async fn tracks_upstream(root: &Path) -> Result<bool, WikiWriteError> {
    let branches = git(
        root,
        &[
            "for-each-ref",
            "--format=%(HEAD)%(upstream:remotename)",
            "refs/heads",
        ],
    )
    .await?;
    Ok(branches
        .lines()
        .filter_map(|line| line.strip_prefix('*'))
        .any(|remote| !remote.is_empty() && remote != "."))
}

pub(super) fn topic_path(slug: &WikiSlug) -> String {
    format!("topics/{}.md", slug.as_ref())
}

fn canonical(slug: &WikiSlug) -> Result<&WikiSlug, WikiWriteError> {
    if normalize_slug(slug.as_ref()) == slug.as_ref() {
        Ok(slug)
    } else {
        Err(WikiWriteError::SlugMismatch)
    }
}

async fn occupied(root: &Path, slug: &WikiSlug) -> Result<bool, WikiWriteError> {
    let paths = [
        topic_path(slug),
        legacy_archive_path(slug.as_ref()),
        archive_directory(slug.as_ref()),
    ];
    for path in paths {
        match tokio::fs::symlink_metadata(root.join(path)).await {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(false)
}

async fn read_page(
    root: &Path,
    slug: &WikiSlug,
    sql_references: bool,
) -> Result<Option<WikiPage>, WikiWriteError> {
    let destination = root.join(topic_path(slug));
    reject_symlink(&destination).await?;
    match canonical_path(&destination).await {
        Ok(canonical) => {
            if !canonical.starts_with(root) {
                return Err(WikiWriteError::Containment(canonical));
            }
            let markdown = tokio::fs::read_to_string(canonical).await?;
            let mut page = parse_wiki_page(&markdown)?;
            if sql_references {
                references::clear(&mut page);
            }
            if !names_file(&page.meta.slug, slug) {
                return Err(WikiWriteError::SlugMismatch);
            }
            page.meta.slug = slug.clone();
            Ok(Some(page))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn names_file(stored: &WikiSlug, file: &WikiSlug) -> bool {
    if stored == file {
        return true;
    }
    let stored = normalize_slug(stored.as_ref());
    !stored.is_empty() && stored == normalize_slug(file.as_ref())
}

async fn store_page(root: &Path, page: &WikiPage) -> Result<String, WikiWriteError> {
    let relative = topic_path(&page.meta.slug);
    let destination = root.join(&relative);
    reject_symlink(&destination).await?;
    let markdown = serialize_wiki_page(page)?;
    let temporary = root
        .join("topics")
        .join(format!(".{}.tmp", uuid::Uuid::new_v4()));
    let written = write_page(&temporary, &destination, markdown.as_bytes()).await;
    if let Err(error) = written {
        match tokio::fs::remove_file(&temporary).await {
            Ok(()) => {}
            Err(cleanup) if cleanup.kind() == std::io::ErrorKind::NotFound => {}
            Err(cleanup) => tracing::error!(%cleanup, "wiki temporary file cleanup failed"),
        }
        return Err(error);
    }
    git(root, &["add", "--", &relative]).await?;
    Ok(relative)
}

async fn commit(root: &Path, paths: &[String], message: &str) -> Result<String, WikiWriteError> {
    let mut changed: Vec<&str> = Vec::new();
    for path in paths {
        if !git(root, &["status", "--porcelain", "--", path])
            .await?
            .is_empty()
        {
            changed.push(path);
        }
    }
    if !changed.is_empty() {
        let mut args = vec!["commit", "--only", "-m", message, "--"];
        args.extend(changed);
        git(root, &args).await?;
    }
    Ok(git(root, &["rev-parse", "HEAD"]).await?.trim().to_owned())
}

async fn write_page(temporary: &Path, path: &Path, markdown: &[u8]) -> Result<(), WikiWriteError> {
    use tokio::io::AsyncWriteExt as _;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temporary)
        .await?;
    file.write_all(markdown).await?;
    file.sync_all().await?;
    drop(file);
    tokio::fs::rename(temporary, path).await?;
    Ok(())
}

pub(super) async fn git(root: &Path, args: &[&str]) -> Result<String, WikiWriteError> {
    #[cfg(feature = "git-fault")]
    if let Some(error) = git_fault(root, args) {
        return Err(error);
    }
    run_git(root, args).await
}

#[cfg(feature = "git-fault")]
struct GitFault {
    id: u64,
    root: PathBuf,
    command: &'static str,
}

#[cfg(feature = "git-fault")]
static GIT_FAULTS: LazyLock<Mutex<Vec<GitFault>>> = LazyLock::new(Mutex::default);

#[cfg(feature = "git-fault")]
static GIT_FAULT_IDS: AtomicU64 = AtomicU64::new(1);

#[cfg(feature = "git-fault")]
#[derive(Debug)]
pub struct GitFaultGuard {
    id: u64,
}

#[cfg(feature = "git-fault")]
impl Drop for GitFaultGuard {
    fn drop(&mut self) {
        GIT_FAULTS.lock().retain(|fault| fault.id != self.id);
    }
}

#[cfg(feature = "git-fault")]
pub fn fail_git(root: &Path, command: &'static str) -> GitFaultGuard {
    let id = GIT_FAULT_IDS.fetch_add(1, Ordering::Relaxed);
    GIT_FAULTS.lock().push(GitFault {
        id,
        root: root.to_path_buf(),
        command,
    });
    GitFaultGuard { id }
}

#[cfg(feature = "git-fault")]
fn git_fault(root: &Path, args: &[&str]) -> Option<WikiWriteError> {
    let command = args.first().copied()?;
    let roots: Vec<PathBuf> = GIT_FAULTS
        .lock()
        .iter()
        .filter(|fault| fault.command == command)
        .map(|fault| fault.root.clone())
        .collect();
    if !roots.iter().any(|fault| same_root(fault, root)) {
        return None;
    }
    Some(WikiWriteError::Git {
        operation: args.join(" "),
        message: "injected git failure".to_owned(),
    })
}

#[cfg(feature = "git-fault")]
fn same_root(fault: &Path, root: &Path) -> bool {
    fault == root || dunce::canonicalize(fault).is_ok_and(|canonical| canonical == root)
}

async fn run_git(root: &Path, args: &[&str]) -> Result<String, WikiWriteError> {
    let output = Command::new("git")
        .current_dir(root)
        .args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"])
        .arg("--literal-pathspecs")
        .args(args)
        .env_remove("GIT_AUTHOR_NAME")
        .env_remove("GIT_AUTHOR_EMAIL")
        .env_remove("GIT_COMMITTER_NAME")
        .env_remove("GIT_COMMITTER_EMAIL")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES")
        .kill_on_drop(true)
        .output()
        .await?;
    if !output.status.success() {
        return Err(WikiWriteError::Git {
            operation: args.join(" "),
            message: String::from_utf8(output.stderr)?,
        });
    }
    Ok(String::from_utf8(output.stdout)?)
}
