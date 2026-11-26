use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use rss_ai_news_domain::dto::publish::RenderedReport;
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::error::PublishError;
use crate::github::git_blob_sha;
use crate::target::{PublishTarget, PublishedArtifact, StagedLocalWrite, StagedRename};

#[derive(Debug, Clone)]
pub struct LocalFsTarget {
    base_dir: PathBuf,
}

impl LocalFsTarget {
    pub fn new(base_dir: PathBuf) -> Self {
        Self { base_dir }
    }
}

#[async_trait]
impl PublishTarget for LocalFsTarget {
    /// The `local_path` [`Self::publish`] reports: the configured root joined
    /// with the relative path, spelled as configured (not canonical).
    fn local_path(&self, report: &RenderedReport) -> Option<String> {
        let relative = Path::new(&report.relative_path);
        let valid = !relative.is_absolute()
            && relative.file_name().is_some()
            && !relative
                .components()
                .any(|component| matches!(component, Component::ParentDir));
        valid.then(|| self.base_dir.join(relative).to_string_lossy().into_owned())
    }

    async fn publish(&self, report: &RenderedReport) -> Result<PublishedArtifact, PublishError> {
        let staged = self.stage(report).await?;
        if let Err(error) = commit_temp(&staged.temp, &staged.dest, &staged.dir).await {
            remove_temp(&staged.temp).await;
            return Err(error);
        }
        Ok(PublishedArtifact {
            local_path: Some(staged.local_path),
            commit_sha: None,
            remote_target: None,
        })
    }

    /// R8 D2 / R9 Q5 / Q9: the report in a 0600 temp file in its
    /// destination's directory, its content and directory entry durable
    /// (an error, not a warning, when they cannot be made so); the
    /// destination is untouched.
    async fn stage_local(
        &self,
        report: &RenderedReport,
    ) -> Result<Option<StagedLocalWrite>, PublishError> {
        let staged = self.stage(report).await?;
        Ok(Some(StagedLocalWrite {
            temp_path: staged.temp.to_string_lossy().into_owned(),
            local_path: staged.local_path,
        }))
    }

    /// R8 D2 / R9 Q5 / Q9: gives `temp_path` (a temp file this target
    /// staged) its final mode and renames it to the file name of
    /// `local_path` in the temp file's directory — the destination's
    /// canonical directory — then syncs that directory. Any failure is an
    /// error and keeps the temp file (or, after the rename, the pending
    /// mark) for the next attempt. A missing temp file is answered by what
    /// the destination holds: the committed report (its git blob id is in
    /// the temp file's name) → `AlreadyInPlace`; anything else → `Missing`.
    /// R11-1: on both branches the directory `local_path` resolves to now
    /// must be the one the report was staged in (both canonicalised).
    async fn commit_staged_local(
        &self,
        temp_path: &str,
        local_path: &str,
    ) -> Result<StagedRename, PublishError> {
        let temp = Path::new(temp_path);
        let (Some(dir), Some(file_name)) = (temp.parent(), Path::new(local_path).file_name())
        else {
            return Err(PublishError::InvalidPath(local_path.to_string()));
        };
        if !temp
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_temp_name)
        {
            return Err(PublishError::InvalidPath(format!(
                "{temp_path}: not a publish temp file"
            )));
        }
        same_directory_as_staged(dir, local_path).await?;
        let dest = dir.join(file_name);
        match fs::symlink_metadata(temp).await {
            Ok(_) => {}
            // R10-2: only "not found" means the temp file is gone; any other
            // failure to look is an error (the caller keeps the mark).
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let outcome = in_place_or_missing(temp, &dest).await?;
                if matches!(outcome, StagedRename::AlreadyInPlace) {
                    // An earlier rename whose directory sync failed: synced now.
                    sync_dir(dir).await?;
                }
                return Ok(outcome);
            }
            Err(error) => return Err(error.into()),
        }
        commit_temp(temp, &dest, dir).await?;
        Ok(StagedRename::Renamed)
    }

    async fn discard_staged_local(&self, temp_path: &str) {
        let temp = Path::new(temp_path);
        if temp
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_temp_name)
        {
            remove_temp(temp).await;
        }
    }
}

/// A report written to a temp file next to its destination.
struct Staged {
    temp: PathBuf,
    dest: PathBuf,
    dir: PathBuf,
    /// The destination, spelled as configured (not canonical).
    local_path: String,
}

impl LocalFsTarget {
    /// Validates the path, resolves the destination below the root and
    /// writes the report to a 0600 temp file in the destination's
    /// directory; the temp file, every directory created for it and their
    /// entries are synced, failures returned (R9 Q5).
    async fn stage(&self, report: &RenderedReport) -> Result<Staged, PublishError> {
        let relative = Path::new(&report.relative_path);
        if relative.is_absolute()
            || relative
                .components()
                .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(PublishError::InvalidPath(report.relative_path.clone()));
        }
        let file_name = relative
            .file_name()
            .ok_or_else(|| PublishError::InvalidPath(report.relative_path.clone()))?;

        // The output root itself is operator-configured and may be a symlink;
        // everything below it must stay inside its canonical location.
        create_dir_all_synced(&self.base_dir).await?;
        let root = fs::canonicalize(&self.base_dir).await?;
        let parent = relative.parent().unwrap_or(Path::new(""));
        let dir = resolve_dir_under_root(&root, parent, &report.relative_path).await?;
        let dest = dir.join(file_name);
        reject_escaping_symlink(&root, &dest, &report.relative_path).await?;

        // R1-P-S9 / R3F-S9 / R9 Q9: on Unix every temp file is created 0600
        // and stays so until its commit (a crash before the commit leaves no
        // copy other users can read); `commit_temp` gives it its final mode
        // right before the rename.
        let temp = write_temp(&dir, report.markdown_content.as_bytes()).await?;
        // R8 D2 / R9 Q5: the temp file's directory entry is made durable
        // before the record that names it is committed — after a crash
        // between the commit and the rename the committed report must still
        // be there for the next run to rename into place (its content was
        // fsynced by `write_temp`). A failure fails the stage: nothing is
        // committed.
        if let Err(error) = sync_dir(&dir).await {
            remove_temp(&temp).await;
            return Err(error);
        }
        // Reported path keeps the configured (non-canonical) spelling.
        let local_path = self.base_dir.join(relative).to_string_lossy().into_owned();
        Ok(Staged {
            temp,
            dest,
            dir,
            local_path,
        })
    }
}

fn escape(relative_path: &str) -> PublishError {
    PublishError::InvalidPath(format!(
        "{relative_path}: resolves outside the publish output root"
    ))
}

/// Walks `parent` one component at a time below the canonical `root`,
/// creating missing directories. An existing symlink is followed only if its
/// canonical target stays under `root`; `create_dir_all` is avoided because it
/// would follow an escaping link and create directories outside the root
/// before any check could run. Returns the canonical directory.
async fn resolve_dir_under_root(
    root: &Path,
    parent: &Path,
    relative_path: &str,
) -> Result<PathBuf, PublishError> {
    let mut current = root.to_path_buf();
    for component in parent.components() {
        let name = match component {
            Component::CurDir => continue,
            Component::Normal(name) => name,
            _ => return Err(PublishError::InvalidPath(relative_path.to_string())),
        };
        let candidate = current.join(name);
        let metadata = match fs::symlink_metadata(&candidate).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                match fs::create_dir(&candidate).await {
                    // R9 Q5: the new directory's entry must survive a crash
                    // too, or the committed report would vanish with it.
                    Ok(()) => sync_dir(&current).await?,
                    // Raced with another writer; re-inspect what is there now.
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error.into()),
                }
                fs::symlink_metadata(&candidate).await?
            }
            Err(error) => return Err(error.into()),
        };
        current = if metadata.file_type().is_symlink() {
            let resolved = fs::canonicalize(&candidate)
                .await
                .map_err(|_| escape(relative_path))?;
            if !resolved.starts_with(root) {
                return Err(escape(relative_path));
            }
            resolved
        } else {
            candidate
        };
        if !fs::metadata(&current).await?.is_dir() {
            return Err(PublishError::InvalidPath(format!(
                "{relative_path}: {} is not a directory",
                current.display()
            )));
        }
    }
    Ok(current)
}

/// The rename below replaces a destination symlink rather than writing through
/// it, but a link pointing outside the root still signals tampering with the
/// output tree, so it is refused (a dangling link likewise).
async fn reject_escaping_symlink(
    root: &Path,
    dest: &Path,
    relative_path: &str,
) -> Result<(), PublishError> {
    match fs::symlink_metadata(dest).await {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let resolved = fs::canonicalize(dest)
                .await
                .map_err(|_| escape(relative_path))?;
            if resolved.starts_with(root) {
                Ok(())
            } else {
                Err(escape(relative_path))
            }
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Names tried before giving up on finding a free temp name.
const TEMP_NAME_ATTEMPTS: usize = 8;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Whether `name` has the shape [`next_temp_name`] gives.
fn is_temp_name(name: &str) -> bool {
    name.starts_with(".rss-ai-news.") && name.ends_with(".tmp")
}

/// R9 Q5: the git blob id (40 lowercase hex digits) a temp file's name
/// carries for its content, if it carries one.
fn content_sha_of(name: &str) -> Option<&str> {
    let sha = name.strip_prefix(".rss-ai-news.")?.split('.').next()?;
    (sha.len() == 40
        && sha
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    .then_some(sha)
}

/// A short hidden temp name, independent of the report's own name (a name
/// near the volume's 255-byte limit plus a suffix would not fit, R1-P-S8):
/// pid, clock and a process-wide counter, all hex.
fn next_temp_name() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    format!(
        ".rss-ai-news.{:x}.{nanos:x}.{:x}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// R9 Q5: a temp name that also names the content's git blob id, so that a
/// missing temp file can be told from a report that is in place.
fn next_content_temp_name(content_sha: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    format!(
        ".rss-ai-news.{content_sha}.{:x}.{nanos:x}.{:x}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// R11-5: writes `contents` to `dest` atomically, by the publish write's
/// own steps: a new temp file in `dest`'s directory (`create_new`, 0600 on
/// Unix, fsynced), given the final mode (`dest`'s current one, or the
/// directory's default create mode), renamed over `dest`, then the
/// directory fsynced. `dest` itself is never opened; the caller has
/// checked that it is a regular file or absent. A missing directory is an
/// error, as `fs::write` would give; the temp file is removed on failure.
pub async fn replace_file_atomically(dest: &Path, contents: &[u8]) -> Result<(), PublishError> {
    let dir = match dest.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let temp = write_temp(dir, contents).await?;
    if let Err(error) = commit_temp(&temp, dest, dir).await {
        remove_temp(&temp).await;
        return Err(error);
    }
    Ok(())
}

/// R11-1, round 6 BLOCKER 1: the directory the report path `local_path`
/// resolves to now (a relative path against the working directory, as at
/// staging) must be the directory its report was staged in, `staged_dir`,
/// both canonicalised. A link on the way that was repointed since the
/// stage (or a process running from another working directory) would make
/// the rename, or the in-place check, act on a file P no longer leads to.
/// Any mismatch, or any failure to resolve either, is an error naming both
/// directories: nothing is renamed, the caller keeps the mark.
async fn same_directory_as_staged(staged_dir: &Path, local_path: &str) -> Result<(), PublishError> {
    let report_dir = match Path::new(local_path).parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let working_dir = || match std::env::current_dir() {
        Ok(cwd) => cwd.display().to_string(),
        Err(error) => format!("unknown ({error})"),
    };
    let staged = fs::canonicalize(staged_dir).await.map_err(|error| {
        PublishError::InvalidPath(format!(
            "the directory {} the report of {local_path} was staged in cannot be resolved \
             ({error}); the report path's directory is {} (working directory {}); nothing was \
             renamed",
            staged_dir.display(),
            report_dir.display(),
            working_dir()
        ))
    })?;
    let current = fs::canonicalize(report_dir).await.map_err(|error| {
        PublishError::InvalidPath(format!(
            "the directory {} of the report path {local_path} cannot be resolved ({error}; \
             working directory {}); its report was staged in {}; nothing was renamed",
            report_dir.display(),
            working_dir(),
            staged.display()
        ))
    })?;
    if current != staged {
        return Err(PublishError::InvalidPath(format!(
            "the report path {local_path} now resolves to the directory {}, not {} where its \
             report was staged (a link on the way was changed, or the working directory {} is \
             not the one it was staged from); nothing was renamed",
            current.display(),
            staged.display(),
            working_dir()
        )));
    }
    Ok(())
}

/// R9 Q5: the temp file is gone. `AlreadyInPlace` only when `dest` is a
/// regular file holding the content the temp file's name names; on Unix its
/// data is then synced (R10-2: it may have been written there without a
/// sync; R11-2: not on Windows, whose sync needs a writable handle) before
/// the caller syncs the directory and clears the mark. Otherwise `Missing` (the rename may not have happened:
/// a directory entry lost to a crash, an outside deletion; or something
/// other than a regular file is there).
async fn in_place_or_missing(temp: &Path, dest: &Path) -> Result<StagedRename, PublishError> {
    let Some(expected) = temp
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(content_sha_of)
    else {
        return Ok(StagedRename::Missing);
    };
    let Some(mut file) = open_regular_file(dest).await? else {
        return Ok(StagedRename::Missing);
    };
    let mut content = Vec::new();
    file.read_to_end(&mut content).await?;
    if git_blob_sha(&content) != expected {
        return Ok(StagedRename::Missing);
    }
    // R11-2: Unix only. Windows' FlushFileBuffers needs a handle opened
    // for writing, and this one is read-only: there P's data is not synced
    // (as before R10-2; an ADR 0012 residual).
    #[cfg(unix)]
    file.sync_all().await?;
    Ok(StagedRename::AlreadyInPlace)
}

/// R10-2: opens `path` for reading only if it is a regular file, without
/// ever waiting on a FIFO or a device: opened with `O_NONBLOCK` (never
/// created), then the opened descriptor's own metadata decides. `None` =
/// nothing there, or not a regular file.
async fn open_regular_file(path: &Path) -> Result<Option<fs::File>, PublishError> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let file = match options.open(path).await {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        // A socket cannot be opened at all: not a regular file either.
        Err(error) => match fs::metadata(path).await {
            Ok(metadata) if !metadata.is_file() => return Ok(None),
            _ => return Err(error.into()),
        },
    };
    if !file.metadata().await?.is_file() {
        return Ok(None);
    }
    Ok(Some(file))
}

/// Permissions of the file `dest` currently names (following a link, as the
/// old in-place write did), `None` when there is none.
async fn existing_permissions(dest: &Path) -> Result<Option<std::fs::Permissions>, PublishError> {
    match fs::metadata(dest).await {
        Ok(metadata) if metadata.is_file() => Ok(Some(metadata.permissions())),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Permissions a plain create in `dir` gives (0666 minus the umask, or what
/// a default ACL dictates), read from an empty probe file that is removed
/// again: std cannot read the umask, and calling `umask(2)` would race other
/// threads. The probe never holds report content. `None` off Unix.
#[cfg(unix)]
async fn default_create_permissions(
    dir: &Path,
) -> Result<Option<std::fs::Permissions>, PublishError> {
    for _ in 0..TEMP_NAME_ATTEMPTS {
        let probe = dir.join(next_temp_name());
        let file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
            .await
        {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        };
        let permissions = file.metadata().await.map(|metadata| metadata.permissions());
        drop(file);
        remove_temp(&probe).await;
        return Ok(Some(permissions?));
    }
    Err(no_free_temp_name(dir))
}

#[cfg(not(unix))]
async fn default_create_permissions(
    _dir: &Path,
) -> Result<Option<std::fs::Permissions>, PublishError> {
    Ok(None)
}

fn no_free_temp_name(dir: &Path) -> PublishError {
    PublishError::LocalIoError(std::io::Error::new(
        ErrorKind::AlreadyExists,
        format!(
            "no free publish temp file name in {} after {TEMP_NAME_ATTEMPTS} attempts",
            dir.display()
        ),
    ))
}

/// Writes `contents` to a fresh hidden temp file in `dir` (same filesystem as
/// the destination, so the later rename is atomic) and fsyncs it. The
/// destination is untouched until [`commit_temp`]. On Unix the file is
/// created with mode 0600 (R3F-S9); the caller applies the final mode.
async fn write_temp(dir: &Path, contents: &[u8]) -> Result<PathBuf, PublishError> {
    let sha = git_blob_sha(contents);
    write_temp_named(dir, contents, || next_content_temp_name(&sha)).await
}

/// [`write_temp`] with the name source injectable for tests. A name that
/// already exists belongs to someone else: it is never written to or removed,
/// another name is tried. Only a temp file this call created is removed when
/// writing it fails.
async fn write_temp_named(
    dir: &Path,
    contents: &[u8],
    mut next_name: impl FnMut() -> String,
) -> Result<PathBuf, PublishError> {
    for _ in 0..TEMP_NAME_ATTEMPTS {
        let temp = dir.join(next_name());
        let mut options = fs::OpenOptions::new();
        // `create_new` (O_EXCL) never follows or reuses an existing path.
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = match options.open(&temp).await {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        };
        // From here on the temp file is ours.
        let written = async {
            file.write_all(contents).await?;
            file.flush().await?;
            file.sync_all().await
        }
        .await;
        if let Err(error) = written {
            remove_temp(&temp).await;
            return Err(error.into());
        }
        return Ok(temp);
    }
    Err(no_free_temp_name(dir))
}

/// Gives `temp` its final permissions — the replaced report's, or for a new
/// report the mode a plain create in that directory gives (umask / default
/// ACL), read from an empty probe file — then atomically replaces `dest`
/// with it and fsyncs the directory so the rename survives a crash. Linux:
/// through one descriptor of `temp`, in one fixed order, with the replaced
/// report's POSIX access ACL (`prepare_temp`, R13-1 / R14-1). Other Unix:
/// a chmod by path. Windows: the temp file inherits the directory's ACL and
/// a replaced report's explicit ACL is not carried over (only the read-only
/// flag is), a documented limitation (plan/04 §4.1). Every failure is
/// returned; the temp file is left to the caller.
async fn commit_temp(temp: &Path, dest: &Path, dir: &Path) -> Result<(), PublishError> {
    let replaced = existing_permissions(dest).await?;
    #[cfg(target_os = "linux")]
    {
        let plan = match replaced {
            Some(_) => TempPermissions::Replace,
            None => TempPermissions::Create(default_create_permissions(dir).await?),
        };
        let (temp, dest) = (temp.to_path_buf(), dest.to_path_buf());
        tokio::task::spawn_blocking(move || prepare_temp_blocking(&temp, &dest, plan))
            .await
            .map_err(|error| PublishError::LocalIoError(std::io::Error::other(error)))??;
    }
    #[cfg(not(target_os = "linux"))]
    {
        let final_permissions = match replaced {
            Some(permissions) => Some(permissions),
            None => default_create_permissions(dir).await?,
        };
        if let Some(permissions) = final_permissions {
            fs::set_permissions(temp, permissions).await?;
        }
    }
    fs::rename(temp, dest).await?;
    sync_dir(dir).await
}

/// The POSIX access ACL xattr (Linux).
#[cfg(target_os = "linux")]
const ACCESS_ACL: &[u8] = b"system.posix_acl_access\0";

/// What `commit_temp` gives the temp file (Linux).
#[cfg(target_os = "linux")]
enum TempPermissions {
    /// A new report: the default create permissions.
    Create(Option<std::fs::Permissions>),
    /// A report P exists (`existing_permissions` returned `Some`).
    Replace,
}

/// R14-1 (round 9 review, K-a … K-e), Linux: gives the temp file T its
/// final permissions through one descriptor, in this order:
/// 1. T must be a regular file: checked by `lstat` before it is opened (a
///    device found there is not opened; one swapped in between the `lstat`
///    and the open still is), then opened with `O_NOFOLLOW | O_NONBLOCK`
///    (and `O_CLOEXEC`, std's default) and checked again on the descriptor
///    (`fstat`). Anything else is refused, naming T; T is left as it is
///    (K-b: an ACL call by path on a T that became a link changed the
///    link's target).
/// 2. `fchmod(0600)` before anything else, so a T kept from an earlier
///    attempt, which may already have its final mode and ACL, is private
///    during every later step and after any refusal (K-c).
/// 3. A new report: `fchmod` to the default create permissions.
/// 4. Replacing P: `lstat(P)`, P's access ACL (`getxattr`, following a
///    link; its contents are never opened), `stat(P)`:
///    - P has an access ACL: J1. It is copied only when P, by `lstat`, is a
///      regular file whose owner and group are T's (the descriptor's
///      `fstat`); otherwise refused, naming what differs, and P keeps its
///      ACL and is left as it is. The copy (`fsetxattr`, which also sets the
///      nine permission bits) is the last permission change on T: no chmod
///      follows it, so no mode read earlier can reopen the mask (K-d) and no
///      failing chmod can follow an open ACL (K-e). P's setuid, setgid and
///      sticky bits are not carried in this branch.
///    - P has none (`ENODATA`; it can also mean the ACL is not visible to
///      this caller, getxattr(2)): when P is a link, T keeps what it
///      inherited from a default ACL of the directory and gets the link
///      target's mode, as at 489cf90 (K-a: stripping it let the group bits
///      admit a reader the target's directories kept out); when P is a
///      regular file, T's inherited access ACL is removed (`fremovexattr`,
///      T is 0600 so there is no window), then T gets P's mode.
///    - No ACL support (`ENOTSUP`): T gets P's mode.
///
/// The descriptor is closed on return; the caller renames. Every failure is
/// an error naming T or P and the errno: the caller does not rename.
#[cfg(target_os = "linux")]
fn prepare_temp_blocking(
    temp: &Path,
    dest: &Path,
    plan: TempPermissions,
) -> Result<(), PublishError> {
    use std::io::Error;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let named = |message: String, error: &Error| {
        PublishError::LocalIoError(Error::new(error.kind(), message))
    };
    let not_regular = |kind: &str| {
        PublishError::LocalIoError(Error::other(format!(
            "the temp file {} is {kind}, not a regular file; it is left as it is and nothing \
             was renamed",
            temp.display()
        )))
    };
    match std::fs::symlink_metadata(temp) {
        Ok(entry) if !entry.is_file() => return Err(not_regular(file_kind(&entry.file_type()))),
        Ok(_) => {}
        Err(error) => {
            return Err(named(
                format!("cannot read the temp file {}: {error}", temp.display()),
                &error,
            ));
        }
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(temp)
        .map_err(|error| match error.raw_os_error() {
            Some(libc::ELOOP) => not_regular("a symbolic link"),
            _ => named(
                format!("cannot open the temp file {}: {error}", temp.display()),
                &error,
            ),
        })?;
    let own = file.metadata().map_err(|error| {
        named(
            format!(
                "cannot read the owner of the temp file {}: {error}",
                temp.display()
            ),
            &error,
        )
    })?;
    if !own.is_file() {
        return Err(not_regular(file_kind(&own.file_type())));
    }
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .map_err(|error| {
            named(
                format!(
                    "cannot make the temp file {} private (mode 600): {error}; its permissions \
                     are not confirmed and nothing was renamed",
                    temp.display()
                ),
                &error,
            )
        })?;
    let set_mode = |permissions: std::fs::Permissions| {
        let mode = permissions.mode() & 0o7777;
        file.set_permissions(permissions).map_err(|error| {
            named(
                format!(
                    "cannot set the mode {mode:o} on the temp file {}: {error}",
                    temp.display()
                ),
                &error,
            )
        })
    };
    if let TempPermissions::Create(permissions) = plan {
        return permissions.map_or(Ok(()), set_mode);
    }
    let failed = |action: &str, error: Error| {
        named(
            format!("{action} the access ACL of {}: {error}", dest.display()),
            &error,
        )
    };
    let owner_of = |metadata: std::io::Result<std::fs::Metadata>| {
        metadata.map_err(|error| {
            named(
                format!("cannot read the owner of {}: {error}", dest.display()),
                &error,
            )
        })
    };
    let entry = owner_of(std::fs::symlink_metadata(dest))?;
    let source = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(dest.as_os_str()))
        .map_err(|_| PublishError::InvalidPath(dest.display().to_string()))?;
    let read = read_access_acl(|buf| {
        let value = if buf.is_empty() {
            std::ptr::null_mut()
        } else {
            buf.as_mut_ptr().cast()
        };
        // SAFETY: `source` and `ACCESS_ACL` are NUL-terminated; `value` is
        // null with size 0 (asks for the size, writes nothing) or `buf`,
        // which has `buf.len()` writable bytes the kernel writes at most.
        let read = unsafe {
            libc::getxattr(
                source.as_ptr(),
                ACCESS_ACL.as_ptr().cast(),
                value,
                buf.len(),
            )
        };
        usize::try_from(read).map_err(|_| Error::last_os_error())
    })
    .map_err(|error| failed("cannot read", error))?;
    let report = owner_of(std::fs::metadata(dest))?;
    match read {
        AccessAcl::Present(acl) => {
            let mut differs = Vec::new();
            if entry.file_type().is_symlink() {
                differs.push("it is a symbolic link".to_string());
            } else if !entry.file_type().is_file() {
                differs.push("it is not a regular file".to_string());
            }
            if report.uid() != own.uid() {
                differs.push(format!("owner {} ≠ {}", report.uid(), own.uid()));
            }
            if report.gid() != own.gid() {
                differs.push(format!("group {} ≠ {}", report.gid(), own.gid()));
            }
            if !differs.is_empty() {
                return Err(PublishError::LocalIoError(Error::other(format!(
                    "cannot keep the access ACL of {dest}: {}; {dest} keeps its ACL and is left \
                     as it is",
                    differs.join(", "),
                    dest = dest.display()
                ))));
            }
            // The last permission change on T: no chmod follows (K-d, K-e).
            install_access_acl(&file, &acl, dest)
        }
        AccessAcl::Absent if entry.file_type().is_symlink() => set_mode(report.permissions()),
        AccessAcl::Absent => {
            // SAFETY: the descriptor is open for the duration of the call;
            // `ACCESS_ACL` is NUL-terminated.
            let removed =
                unsafe { libc::fremovexattr(file.as_raw_fd(), ACCESS_ACL.as_ptr().cast()) };
            if removed != 0 {
                let error = Error::last_os_error();
                if !matches!(error.raw_os_error(), Some(libc::ENODATA | libc::ENOTSUP)) {
                    return Err(named(
                        format!(
                            "cannot remove the access ACL the temp file {} inherited (it \
                             replaces {}, which has none): {error}",
                            temp.display(),
                            dest.display()
                        ),
                        &error,
                    ));
                }
            }
            set_mode(report.permissions())
        }
        AccessAcl::Unsupported => set_mode(report.permissions()),
    }
}

/// Installs access ACL `acl` (xattr bytes, read from P at `dest`) on the open
/// temp file (Linux); a failure names P and the errno.
#[cfg(target_os = "linux")]
fn install_access_acl(file: &std::fs::File, acl: &[u8], dest: &Path) -> Result<(), PublishError> {
    use std::os::fd::AsRawFd;
    // SAFETY: the descriptor is open for the duration of the call;
    // `ACCESS_ACL` is NUL-terminated; `acl` has `acl.len()` readable bytes.
    let written = unsafe {
        libc::fsetxattr(
            file.as_raw_fd(),
            ACCESS_ACL.as_ptr().cast(),
            acl.as_ptr().cast(),
            acl.len(),
            0,
        )
    };
    if written != 0 {
        let error = std::io::Error::last_os_error();
        return Err(PublishError::LocalIoError(std::io::Error::new(
            error.kind(),
            format!("cannot copy the access ACL of {}: {error}", dest.display()),
        )));
    }
    Ok(())
}

/// How a temp file that is not a regular file is named in a refusal.
#[cfg(target_os = "linux")]
fn file_kind(file_type: &std::fs::FileType) -> &'static str {
    use std::os::unix::fs::FileTypeExt;
    if file_type.is_symlink() {
        "a symbolic link"
    } else if file_type.is_dir() {
        "a directory"
    } else if file_type.is_fifo() {
        "a FIFO"
    } else if file_type.is_socket() {
        "a socket"
    } else if file_type.is_block_device() || file_type.is_char_device() {
        "a device"
    } else {
        "a special file"
    }
}

/// What reading an access ACL found (Linux).
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
enum AccessAcl {
    /// The xattr bytes.
    Present(Vec<u8>),
    /// `ENODATA`: none, or not visible to this caller (getxattr(2)).
    Absent,
    /// `ENOTSUP`: the file system keeps no ACLs.
    Unsupported,
}

/// Reads an access ACL through `get` (a getxattr: an empty buffer asks for
/// the size), retrying while the size changes between the probe and the
/// read (`ERANGE`); when the attempts run out, the last `ERANGE` is the
/// error. Any other error but `ENODATA` / `ENOTSUP` is returned as is.
#[cfg(target_os = "linux")]
fn read_access_acl(
    mut get: impl FnMut(&mut [u8]) -> std::io::Result<usize>,
) -> std::io::Result<AccessAcl> {
    const ATTEMPTS: usize = 4;
    let classify = |error: std::io::Error| match error.raw_os_error() {
        Some(libc::ENODATA) => Ok(AccessAcl::Absent),
        Some(libc::ENOTSUP) => Ok(AccessAcl::Unsupported),
        _ => Err(error),
    };
    let mut last = std::io::Error::from_raw_os_error(libc::ERANGE);
    for _ in 0..ATTEMPTS {
        let size = match get(&mut []) {
            Ok(size) => size,
            Err(error) => return classify(error),
        };
        let mut buf = vec![0u8; size];
        match get(&mut buf) {
            Ok(read) => {
                buf.truncate(read);
                return Ok(AccessAcl::Present(buf));
            }
            Err(error) if error.raw_os_error() == Some(libc::ERANGE) => last = error,
            Err(error) => return classify(error),
        }
    }
    Err(last)
}

/// R9 Q5: `fs::create_dir_all(dir)`, then each directory it created is
/// synced into its parent (outermost first), so the output root created on
/// a first run survives a crash after the commit too.
async fn create_dir_all_synced(dir: &Path) -> Result<(), PublishError> {
    let mut missing = Vec::new();
    let mut current = dir;
    loop {
        match fs::symlink_metadata(current).await {
            Ok(_) => break,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                missing.push(current.to_path_buf());
                match current.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => current = parent,
                    _ => break,
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    fs::create_dir_all(dir).await?;
    for created in missing.iter().rev() {
        let parent = created
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        sync_dir(parent).await?;
    }
    Ok(())
}

/// Fsyncs `dir` so an entry created or renamed in it survives a crash
/// (Unix). R9 Q5: a failure is returned, never only logged. A no-op off
/// Unix, where directories cannot be opened for syncing.
async fn sync_dir(dir: &Path) -> Result<(), PublishError> {
    #[cfg(unix)]
    {
        fs::File::open(dir).await?.sync_all().await?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

async fn remove_temp(temp: &Path) {
    if let Err(error) = fs::remove_file(temp).await
        && error.kind() != ErrorKind::NotFound
    {
        tracing::warn!(temp = %temp.display(), %error, "failed to remove publish temp file");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An interruption after the temp write but before the commit (crash,
    /// cancelled future) leaves the published report byte-for-byte intact.
    #[tokio::test]
    async fn interrupted_write_before_commit_leaves_old_report_intact() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("report.md");
        std::fs::write(&dest, "old report").unwrap();

        let temp = write_temp(dir.path(), b"new report").await.unwrap();

        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "old report");
        assert_eq!(std::fs::read_to_string(&temp).unwrap(), "new report");

        commit_temp(&temp, &dest, dir.path()).await.unwrap();

        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new report");
        assert!(!temp.exists());
    }

    /// R1-P-S8: a temp name that is already taken is someone else's file —
    /// left byte-for-byte alone, and another name is used.
    #[tokio::test]
    async fn taken_temp_name_is_neither_written_nor_removed() {
        let dir = tempfile::tempdir().unwrap();
        let taken = dir.path().join(".taken.tmp");
        std::fs::write(&taken, "not ours").unwrap();
        let mut names = vec![".fresh.tmp".to_string(), ".taken.tmp".to_string()];

        let temp = write_temp_named(dir.path(), b"report", || names.pop().unwrap())
            .await
            .unwrap();

        assert_eq!(temp, dir.path().join(".fresh.tmp"));
        assert_eq!(std::fs::read_to_string(&taken).unwrap(), "not ours");
        assert_eq!(std::fs::read_to_string(&temp).unwrap(), "report");
    }

    #[tokio::test]
    async fn every_temp_name_taken_is_an_error_that_removes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let taken = dir.path().join(".taken.tmp");
        std::fs::write(&taken, "not ours").unwrap();

        let error = write_temp_named(dir.path(), b"report", || ".taken.tmp".to_string())
            .await
            .unwrap_err();

        assert!(matches!(error, PublishError::LocalIoError(_)), "{error:?}");
        assert_eq!(std::fs::read_to_string(&taken).unwrap(), "not ours");
    }

    /// R3F-S9: the first create of a report (no file to replace yet) writes
    /// its content into a 0600 temp file too, whatever the umask; the one
    /// temp-file path serves replacements as well (R1-P-S9).
    #[cfg(unix)]
    #[tokio::test]
    async fn first_create_temp_file_is_created_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("new.md");
        let existing = existing_permissions(&dest).await.unwrap();
        assert!(existing.is_none());

        let temp = write_temp(dir.path(), b"report").await.unwrap();

        let mode = std::fs::metadata(&temp).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o600, "{mode:o}");
    }

    /// R8 D2: a staged write leaves the destination untouched; the rename
    /// puts it in place, a second rename finds the temp file gone, and a
    /// file that is not a publish temp file is never renamed or removed.
    #[tokio::test]
    async fn staged_write_is_renamed_into_place_only_on_commit() {
        let dir = tempfile::tempdir().unwrap();
        let target = LocalFsTarget::new(dir.path().to_path_buf());
        let report = RenderedReport {
            publish_record_id: 1,
            category_key: "ai".to_string(),
            report_date: "2026-11-25".to_string(),
            relative_path: "ai/report.md".to_string(),
            markdown_content: "new report".to_string(),
        };
        std::fs::create_dir_all(dir.path().join("ai")).unwrap();
        let dest = dir.path().join("ai/report.md");
        std::fs::write(&dest, "old report").unwrap();

        let staged = target.stage_local(&report).await.unwrap().unwrap();
        assert_eq!(staged.local_path, dest.to_string_lossy());
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "old report");
        assert_eq!(
            std::fs::read_to_string(&staged.temp_path).unwrap(),
            "new report"
        );
        assert_eq!(
            target
                .commit_staged_local(&staged.temp_path, &staged.local_path)
                .await
                .unwrap(),
            StagedRename::Renamed
        );
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new report");
        assert_eq!(
            target
                .commit_staged_local(&staged.temp_path, &staged.local_path)
                .await
                .unwrap(),
            StagedRename::AlreadyInPlace
        );

        let foreign = dir.path().join("ai/notes.md");
        std::fs::write(&foreign, "keep").unwrap();
        let foreign = foreign.to_string_lossy().into_owned();
        assert!(
            target
                .commit_staged_local(&foreign, &staged.local_path)
                .await
                .is_err()
        );
        target.discard_staged_local(&foreign).await;
        assert_eq!(std::fs::read_to_string(&foreign).unwrap(), "keep");
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new report");
    }

    fn report_at(relative: &str, content: &str) -> RenderedReport {
        RenderedReport {
            publish_record_id: 1,
            category_key: "ai".to_string(),
            report_date: "2026-11-25".to_string(),
            relative_path: relative.to_string(),
            markdown_content: content.to_string(),
        }
    }

    /// R11-1: the stage keeps the configured spelling of a plain directory
    /// (`AI`), while canonicalising resolves it to the spelling on disk
    /// (`ai`) on a case-insensitive volume. Both sides are canonicalised
    /// before they are compared, so that is the same directory: the rename
    /// goes through. (Skipped on a case-sensitive volume, where `AI` and
    /// `ai` are two directories.)
    #[tokio::test]
    async fn a_report_directory_spelled_in_another_case_is_the_same_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("ai")).unwrap();
        if !dir.path().join("AI").exists() {
            eprintln!("skipped: case-sensitive volume");
            return;
        }
        let target = LocalFsTarget::new(dir.path().to_path_buf());
        let staged = target
            .stage_local(&report_at("AI/report.md", "new"))
            .await
            .unwrap()
            .unwrap();

        let renamed = target
            .commit_staged_local(&staged.temp_path, &staged.local_path)
            .await;

        assert_eq!(renamed.unwrap(), StagedRename::Renamed);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("ai/report.md")).unwrap(),
            "new"
        );
    }

    /// R12-1 (I1): the replaced report's POSIX access ACL, on Linux.
    #[cfg(target_os = "linux")]
    mod access_acl {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        use std::io;

        use super::*;

        const NAME: &[u8] = b"system.posix_acl_access\0";

        fn c_path(path: &Path) -> CString {
            CString::new(path.as_os_str().as_bytes()).unwrap()
        }

        /// `path`'s access ACL as raw xattr bytes; `None` = it has none.
        fn acl_of(path: &Path) -> Option<Vec<u8>> {
            let path = c_path(path);
            let mut buf = vec![0u8; 4096];
            // SAFETY: both names are NUL-terminated; `buf` has `buf.len()`
            // writable bytes.
            let read = unsafe {
                libc::getxattr(
                    path.as_ptr(),
                    NAME.as_ptr().cast(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                )
            };
            if read < 0 {
                let error = io::Error::last_os_error();
                assert_eq!(error.raw_os_error(), Some(libc::ENODATA), "{error}");
                return None;
            }
            buf.truncate(usize::try_from(read).unwrap());
            Some(buf)
        }

        /// `u::rw-, u:<other>:r--, g::---, m::r--, o::---` (xattr version 2,
        /// little endian: tag u16, perm u16, id u32).
        fn crafted_acl(other: u32) -> Vec<u8> {
            let mut bytes = 2u32.to_le_bytes().to_vec();
            for (tag, perm, id) in [
                (0x01u16, 6u16, u32::MAX),
                (0x02, 4, other),
                (0x04, 0, u32::MAX),
                (0x10, 4, u32::MAX),
                (0x20, 0, u32::MAX),
            ] {
                bytes.extend_from_slice(&tag.to_le_bytes());
                bytes.extend_from_slice(&perm.to_le_bytes());
                bytes.extend_from_slice(&id.to_le_bytes());
            }
            bytes
        }

        /// Puts the crafted ACL on `path`; `false` (skip) on a file system
        /// without ACL support.
        fn set_crafted_acl(path: &Path) -> bool {
            // SAFETY: getuid has no preconditions.
            let other = unsafe { libc::getuid() }.wrapping_add(4242);
            let acl = crafted_acl(other);
            let target = c_path(path);
            // SAFETY: both names are NUL-terminated; `acl` has `acl.len()`
            // readable bytes.
            let set = unsafe {
                libc::setxattr(
                    target.as_ptr(),
                    NAME.as_ptr().cast(),
                    acl.as_ptr().cast(),
                    acl.len(),
                    0,
                )
            };
            if set != 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::EOPNOTSUPP) {
                    eprintln!("skipped: no ACL support at {}", path.display());
                    return false;
                }
                panic!("setxattr: {error}");
            }
            true
        }

        /// Sets xattr `name` of `path` to `bytes`.
        fn set_xattr(path: &Path, name: &[u8], bytes: &[u8]) -> io::Result<()> {
            let target = c_path(path);
            // SAFETY: `target` and `name` are NUL-terminated; `bytes` has
            // `bytes.len()` readable bytes.
            let set = unsafe {
                libc::setxattr(
                    target.as_ptr(),
                    name.as_ptr().cast(),
                    bytes.as_ptr().cast(),
                    bytes.len(),
                    0,
                )
            };
            match set {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        }

        /// Whether the file system under `dir` keeps ACLs (probed on a
        /// scratch file); `false` = skip, with a message.
        fn acls_supported(dir: &Path) -> bool {
            let probe = dir.join(".acl-probe");
            std::fs::write(&probe, "").unwrap();
            let supported = set_crafted_acl(&probe);
            std::fs::remove_file(&probe).unwrap();
            supported
        }

        /// A default ACL on directory `dir` with a named user entry
        /// (`u::rwx, u:<other>:r--, g::---, m::r--, o::---`): files created
        /// in it inherit an access ACL.
        fn set_default_acl(dir: &Path) {
            // SAFETY: getuid has no preconditions.
            let other = unsafe { libc::getuid() }.wrapping_add(4242);
            let mut acl = crafted_acl(other);
            // u::rw- -> u::rwx for a directory.
            acl[6] = 7;
            set_xattr(dir, b"system.posix_acl_default\0", &acl).unwrap();
        }

        /// Gives `path` owner `uid` / group `gid`; `false` (skip) when the
        /// caller may not (not root: `EPERM`).
        fn chown_or_skip(path: &Path, uid: Option<u32>, gid: Option<u32>) -> bool {
            match std::os::unix::fs::chown(path, uid, gid) {
                Ok(()) => true,
                Err(error) if error.raw_os_error() == Some(libc::EPERM) => {
                    eprintln!("skipped: cannot chown {} ({error})", path.display());
                    false
                }
                Err(error) => panic!("chown: {error}"),
            }
        }

        /// Whether `uid` / `gid` (no supplementary groups) can read `path`,
        /// checked by running `cat` as them; `None` (skip, with a message)
        /// when this process may not switch users (not root).
        fn readable_by(path: &Path, uid: u32, gid: u32) -> Option<bool> {
            use std::os::unix::process::CommandExt;
            // SAFETY: geteuid has no preconditions.
            if unsafe { libc::geteuid() } != 0 {
                eprintln!("skipped: cannot read {} as another user", path.display());
                return None;
            }
            let read = std::process::Command::new("cat")
                .arg(path)
                .uid(uid)
                .gid(gid)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap();
            Some(read.success())
        }

        fn mkfifo(path: &Path) {
            let target = c_path(path);
            // SAFETY: `target` is NUL-terminated.
            assert_eq!(unsafe { libc::mkfifo(target.as_ptr(), 0o600) }, 0);
        }

        /// `path`'s owner and group.
        fn ids_of(path: &Path) -> (u32, u32) {
            use std::os::unix::fs::MetadataExt;
            let metadata = std::fs::symlink_metadata(path).unwrap();
            (metadata.uid(), metadata.gid())
        }

        /// Whether access ACL `acl` (xattr bytes) gives a named user or group
        /// entry any right once masked.
        fn grants_a_named_entry(acl: &[u8]) -> bool {
            let entries: Vec<(u16, u16)> = acl[4..]
                .chunks_exact(8)
                .map(|entry| {
                    (
                        u16::from_le_bytes([entry[0], entry[1]]),
                        u16::from_le_bytes([entry[2], entry[3]]),
                    )
                })
                .collect();
            let mask = entries
                .iter()
                .find(|(tag, _)| *tag == 0x10)
                .map_or(7, |(_, perm)| *perm);
            entries
                .iter()
                .any(|(tag, perm)| matches!(tag, 0x02 | 0x08) && perm & mask != 0)
        }

        fn mode_of(path: &Path) -> u32 {
            std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
        }

        /// The publish path (stage, then the commit's rename) replaces a
        /// report carrying an access ACL: the ACL bytes and the mode are
        /// the same before and after, the content is the new one.
        #[tokio::test]
        async fn a_report_replaced_by_a_publish_keeps_its_access_acl() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("ai")).unwrap();
            let dest = dir.path().join("ai/report.md");
            std::fs::write(&dest, "old").unwrap();
            if !set_crafted_acl(&dest) {
                return;
            }
            let (acl, mode) = (acl_of(&dest), mode_of(&dest));
            assert!(acl.is_some());
            let target = LocalFsTarget::new(dir.path().to_path_buf());
            let staged = target
                .stage_local(&report_at("ai/report.md", "new"))
                .await
                .unwrap()
                .unwrap();

            target
                .commit_staged_local(&staged.temp_path, &staged.local_path)
                .await
                .unwrap();

            assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new");
            assert_eq!(acl_of(&dest), acl, "access ACL kept");
            assert_eq!(mode_of(&dest), mode);
        }

        /// `replace_file_atomically` (`rebuild-report --output`) likewise.
        #[tokio::test]
        async fn a_report_replaced_atomically_keeps_its_access_acl() {
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("report.md");
            std::fs::write(&dest, "old").unwrap();
            if !set_crafted_acl(&dest) {
                return;
            }
            let (acl, mode) = (acl_of(&dest), mode_of(&dest));

            replace_file_atomically(&dest, b"new").await.unwrap();

            assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new");
            assert_eq!(acl_of(&dest), acl, "access ACL kept");
            assert_eq!(mode_of(&dest), mode);
        }

        /// A failure to read P's ACL (here P is a dangling link: `lstat`
        /// works, `getxattr` follows it and fails) or to install it on the
        /// temp file (here bytes that are no ACL: `EINVAL`) is an error
        /// naming P and the errno, never "nothing to copy": the caller does
        /// not rename.
        #[test]
        fn an_acl_that_cannot_be_read_or_copied_is_an_error() {
            let dir = tempfile::tempdir().unwrap();
            if !acls_supported(dir.path()) {
                return;
            }
            let temp = dir.path().join(".rss-ai-news.0.0.0.tmp");
            std::fs::write(&temp, "new").unwrap();
            let dangling = dir.path().join("report.md");
            std::os::unix::fs::symlink("nowhere", &dangling).unwrap();

            let read = prepare_temp_blocking(&temp, &dangling, TempPermissions::Replace)
                .unwrap_err()
                .to_string();
            assert!(read.contains("cannot read the access ACL of"), "{read}");
            assert!(read.contains(&dangling.display().to_string()), "{read}");
            assert!(read.contains("os error"), "{read}");

            let file = std::fs::File::open(&temp).unwrap();
            let copy = install_access_acl(&file, b"no ACL", &dangling)
                .unwrap_err()
                .to_string();
            assert!(copy.contains("cannot copy the access ACL of"), "{copy}");
            assert!(copy.contains(&dangling.display().to_string()), "{copy}");
            assert!(copy.contains("os error"), "{copy}");
        }

        /// R13-1: an ACL whose size keeps changing between the probe and the
        /// read (`ERANGE` every time) is an error after the attempts, and the
        /// error is the last `ERANGE`, not a made-up one without an errno.
        #[test]
        fn a_size_that_keeps_changing_keeps_the_last_errno() {
            let mut reads = 0;
            let read = read_access_acl(|buf| {
                if buf.is_empty() {
                    return Ok(8);
                }
                reads += 1;
                Err(io::Error::from_raw_os_error(libc::ERANGE))
            });

            let error = read.unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::ERANGE), "{error}");
            assert_eq!(reads, 4);
        }

        /// R13-1 (J1), round 8 code review B2: P (with an access ACL) is in
        /// another group than the writer's. Copying `group::` would grant
        /// the new group; refused, naming both groups: P's bytes, ACL and
        /// owner are as they were, nothing is renamed.
        #[tokio::test]
        async fn a_report_whose_group_differs_is_not_replaced() {
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("report.md");
            std::fs::write(&dest, "old").unwrap();
            if !set_crafted_acl(&dest) {
                return;
            }
            let (uid, gid) = ids_of(&dest);
            if !chown_or_skip(&dest, None, Some(gid.wrapping_add(4242))) {
                return;
            }
            let acl = acl_of(&dest);

            let refused = replace_file_atomically(&dest, b"new").await.unwrap_err();

            let message = refused.to_string();
            assert!(
                message.contains(&format!("group {} \u{2260} {gid}", gid.wrapping_add(4242))),
                "{message}"
            );
            assert!(message.contains("left as it is"), "{message}");
            assert_eq!(std::fs::read_to_string(&dest).unwrap(), "old");
            assert_eq!(acl_of(&dest), acl);
            assert_eq!(ids_of(&dest), (uid, gid.wrapping_add(4242)));
            assert_eq!(
                std::fs::read_dir(dir.path()).unwrap().count(),
                1,
                "no temp left"
            );
        }

        /// R13-1 (J1), round 8 dry run B3: P (with an access ACL) has another
        /// owner than the writer. Refused, naming both owners.
        #[tokio::test]
        async fn a_report_whose_owner_differs_is_not_replaced() {
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("report.md");
            std::fs::write(&dest, "old").unwrap();
            if !set_crafted_acl(&dest) {
                return;
            }
            let (uid, _) = ids_of(&dest);
            if !chown_or_skip(&dest, Some(uid.wrapping_add(4242)), None) {
                return;
            }
            let acl = acl_of(&dest);

            let refused = replace_file_atomically(&dest, b"new").await.unwrap_err();

            let message = refused.to_string();
            assert!(
                message.contains(&format!("owner {} \u{2260} {uid}", uid.wrapping_add(4242))),
                "{message}"
            );
            assert_eq!(std::fs::read_to_string(&dest).unwrap(), "old");
            assert_eq!(acl_of(&dest), acl);
        }

        /// R13-1 (J1), round 8 code review B3: P is a symbolic link to Q, and
        /// Q has an access ACL. Copying Q's ACL onto a regular file at P
        /// (perhaps in a more traversable directory) is refused: P stays the
        /// link, Q its bytes and ACL.
        #[tokio::test]
        async fn a_link_to_a_report_with_an_acl_is_not_replaced() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("private")).unwrap();
            let q = dir.path().join("private/q.md");
            std::fs::write(&q, "q").unwrap();
            if !set_crafted_acl(&q) {
                return;
            }
            let acl = acl_of(&q);
            let p = dir.path().join("report.md");
            std::os::unix::fs::symlink("private/q.md", &p).unwrap();

            let refused = replace_file_atomically(&p, b"new").await.unwrap_err();

            let message = refused.to_string();
            assert!(message.contains("is a symbolic link"), "{message}");
            assert!(
                std::fs::symlink_metadata(&p)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(std::fs::read_to_string(&q).unwrap(), "q");
            assert_eq!(acl_of(&q), acl);
        }

        /// R13-1: P is a link to Q without an ACL: replaced as before (a
        /// regular file at P with Q's mode, no ACL).
        #[tokio::test]
        async fn a_link_to_a_report_without_an_acl_is_replaced_with_its_mode() {
            let dir = tempfile::tempdir().unwrap();
            if !acls_supported(dir.path()) {
                return;
            }
            let q = dir.path().join("q.md");
            std::fs::write(&q, "q").unwrap();
            std::fs::set_permissions(&q, std::fs::Permissions::from_mode(0o640)).unwrap();
            let p = dir.path().join("report.md");
            std::os::unix::fs::symlink("q.md", &p).unwrap();

            replace_file_atomically(&p, b"new").await.unwrap();

            assert!(std::fs::symlink_metadata(&p).unwrap().is_file());
            assert_eq!(std::fs::read_to_string(&p).unwrap(), "new");
            assert_eq!(mode_of(&p), 0o640);
            assert_eq!(acl_of(&p), None);
        }

        /// R13-1 (J1): P has no ACL, but its directory got a default ACL with
        /// a named entry since. The temp file inherits that ACL; it is
        /// removed before the mode is set, so the replaced P has no ACL and
        /// P's old mode.
        #[tokio::test]
        async fn a_report_without_an_acl_does_not_inherit_one() {
            let dir = tempfile::tempdir().unwrap();
            if !acls_supported(dir.path()) {
                return;
            }
            let dest = dir.path().join("report.md");
            std::fs::write(&dest, "old").unwrap();
            std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o640)).unwrap();
            set_default_acl(dir.path());
            assert_eq!(acl_of(&dest), None);

            replace_file_atomically(&dest, b"new").await.unwrap();

            assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new");
            assert_eq!(acl_of(&dest), None, "no inherited ACL");
            assert_eq!(mode_of(&dest), 0o640);
        }

        /// R13-1 (J1), round 8 dry run B4, through the staged path: the
        /// directory's default ACL (with a named entry) is inherited by the
        /// staged temp file; P (with an ACL) is in another group. The commit
        /// is refused and the temp file, kept for the next attempt, is still
        /// private: mode 0600, so its mask leaves the named entry no rights.
        #[tokio::test]
        async fn a_refused_commit_keeps_the_staged_temp_private() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("ai")).unwrap();
            let dest = dir.path().join("ai/report.md");
            std::fs::write(&dest, "old").unwrap();
            if !set_crafted_acl(&dest) {
                return;
            }
            let (_, gid) = ids_of(&dest);
            if !chown_or_skip(&dest, None, Some(gid.wrapping_add(4242))) {
                return;
            }
            set_default_acl(&dir.path().join("ai"));
            let target = LocalFsTarget::new(dir.path().to_path_buf());
            let staged = target
                .stage_local(&report_at("ai/report.md", "new"))
                .await
                .unwrap()
                .unwrap();

            let refused = target
                .commit_staged_local(&staged.temp_path, &staged.local_path)
                .await;

            assert!(refused.is_err(), "{refused:?}");
            assert_eq!(std::fs::read_to_string(&dest).unwrap(), "old");
            let temp = Path::new(&staged.temp_path);
            assert!(temp.exists(), "kept for the next attempt");
            assert_eq!(mode_of(temp), 0o600, "private");
            let acl = acl_of(temp).expect("inherited from the default ACL");
            assert!(!grants_a_named_entry(&acl), "the mask grants nothing");
        }

        /// R14-1, round 9 review BLOCKER 1 (K-a): P is a link to Q in a
        /// directory the reader cannot search; Q has no ACL; P's directory
        /// has a default ACL with `group::---` and a named entry. Replacing P
        /// with a regular file keeps the ACL the temp file inherited (as at
        /// 489cf90), so a reader in the file's group, who could not read Q
        /// through P, cannot read the new P either.
        #[tokio::test]
        async fn a_link_to_a_report_without_an_acl_keeps_the_inherited_acl() {
            let dir = tempfile::tempdir().unwrap();
            if !acls_supported(dir.path()) {
                return;
            }
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::create_dir(dir.path().join("private")).unwrap();
            std::fs::set_permissions(
                dir.path().join("private"),
                std::fs::Permissions::from_mode(0o700),
            )
            .unwrap();
            let q = dir.path().join("private/q.md");
            std::fs::write(&q, "q").unwrap();
            std::fs::set_permissions(&q, std::fs::Permissions::from_mode(0o640)).unwrap();
            let p = dir.path().join("report.md");
            std::os::unix::fs::symlink("private/q.md", &p).unwrap();
            // A plain 0640 file of the writer's group, made before the
            // default ACL: proves the reader can search the directory and
            // reads by the group bits.
            let control = dir.path().join("control.md");
            std::fs::write(&control, "c").unwrap();
            std::fs::set_permissions(&control, std::fs::Permissions::from_mode(0o640)).unwrap();
            set_default_acl(dir.path());
            let (uid, gid) = ids_of(&control);
            let reader = (uid.wrapping_add(4243), gid);
            let Some(control_readable) = readable_by(&control, reader.0, reader.1) else {
                return;
            };
            assert!(control_readable, "the reader reads by the group bits");
            assert_eq!(readable_by(&p, reader.0, reader.1), Some(false));

            replace_file_atomically(&p, b"new").await.unwrap();

            assert!(std::fs::symlink_metadata(&p).unwrap().is_file());
            assert_eq!(std::fs::read_to_string(&p).unwrap(), "new");
            assert_eq!(
                readable_by(&p, reader.0, reader.1),
                Some(false),
                "the file's group still cannot read P"
            );
            assert_eq!(mode_of(&p), 0o640, "Q's mode");
            let acl = acl_of(&p).expect("the inherited default ACL is kept");
            let group_obj = acl[4..]
                .chunks_exact(8)
                .find(|entry| u16::from_le_bytes([entry[0], entry[1]]) == 0x04)
                .map(|entry| u16::from_le_bytes([entry[2], entry[3]]));
            assert_eq!(group_obj, Some(0), "group::---");
            assert_eq!(std::fs::read_to_string(&q).unwrap(), "q");
        }

        /// R14-1, round 9 review BLOCKER 2 (K-b): the staged temp path T is
        /// replaced by a link to Q (Q has an ACL), then by a FIFO. The commit
        /// is refused, naming T: Q keeps its ACL, mode and bytes, P (no ACL)
        /// is as it was, and T is left as it is.
        #[tokio::test]
        async fn a_temp_that_is_not_a_regular_file_is_refused() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("ai")).unwrap();
            std::fs::create_dir(dir.path().join("other")).unwrap();
            let q = dir.path().join("other/q.md");
            std::fs::write(&q, "q").unwrap();
            if !set_crafted_acl(&q) {
                return;
            }
            let (q_acl, q_mode) = (acl_of(&q), mode_of(&q));
            let dest = dir.path().join("ai/report.md");
            std::fs::write(&dest, "old").unwrap();
            let target = LocalFsTarget::new(dir.path().to_path_buf());
            let staged = target
                .stage_local(&report_at("ai/report.md", "new"))
                .await
                .unwrap()
                .unwrap();
            let temp = Path::new(&staged.temp_path);
            std::fs::remove_file(temp).unwrap();
            std::os::unix::fs::symlink(&q, temp).unwrap();

            let refused = target
                .commit_staged_local(&staged.temp_path, &staged.local_path)
                .await
                .unwrap_err()
                .to_string();

            assert!(refused.contains(&staged.temp_path), "{refused}");
            assert!(refused.contains("is a symbolic link"), "{refused}");
            assert_eq!(acl_of(&q), q_acl, "Q keeps its ACL");
            assert_eq!(mode_of(&q), q_mode);
            assert_eq!(std::fs::read_to_string(&q).unwrap(), "q");
            assert!(std::fs::symlink_metadata(&dest).unwrap().is_file());
            assert_eq!(std::fs::read_to_string(&dest).unwrap(), "old");
            assert!(
                std::fs::symlink_metadata(temp)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );

            std::fs::remove_file(temp).unwrap();
            mkfifo(temp);
            let refused = target
                .commit_staged_local(&staged.temp_path, &staged.local_path)
                .await
                .unwrap_err()
                .to_string();

            assert!(refused.contains("is a FIFO"), "{refused}");
            assert!(std::fs::symlink_metadata(&dest).unwrap().is_file());
            assert_eq!(std::fs::read_to_string(&dest).unwrap(), "old");
        }

        /// R14-1, round 9 review BLOCKER 3 (K-c), two commits on the same
        /// temp file T. The directory has a default ACL with a named entry,
        /// which T inherits. First commit: a directory stands at P, so T gets
        /// the default create mode (`0640`, which opens the inherited mask to
        /// the named entry) and the rename fails; T is kept. Then P becomes a
        /// report tightened to 0600 with an ACL, in another group. The second
        /// commit is refused, and T is made private first: 0600, its mask
        /// grants the named entry nothing.
        #[tokio::test]
        async fn a_reused_temp_is_made_private_before_a_refusal() {
            let dir = tempfile::tempdir().unwrap();
            if !acls_supported(dir.path()) {
                return;
            }
            std::fs::create_dir(dir.path().join("ai")).unwrap();
            set_default_acl(&dir.path().join("ai"));
            let dest = dir.path().join("ai/report.md");
            std::fs::create_dir(&dest).unwrap();
            let target = LocalFsTarget::new(dir.path().to_path_buf());
            let staged = target
                .stage_local(&report_at("ai/report.md", "new"))
                .await
                .unwrap()
                .unwrap();
            let temp = Path::new(&staged.temp_path);

            let first = target
                .commit_staged_local(&staged.temp_path, &staged.local_path)
                .await;

            assert!(
                first.is_err(),
                "the rename onto a directory fails: {first:?}"
            );
            assert_eq!(mode_of(temp), 0o640, "the default create mode");
            assert!(grants_a_named_entry(&acl_of(temp).unwrap()));
            std::fs::remove_dir(&dest).unwrap();
            std::fs::write(&dest, "old").unwrap();
            assert!(set_crafted_acl(&dest));
            std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o600)).unwrap();
            let (_, gid) = ids_of(&dest);
            if !chown_or_skip(&dest, None, Some(gid.wrapping_add(4242))) {
                return;
            }

            let refused = target
                .commit_staged_local(&staged.temp_path, &staged.local_path)
                .await
                .unwrap_err()
                .to_string();

            assert!(
                refused.contains("cannot keep the access ACL of"),
                "{refused}"
            );
            assert_eq!(std::fs::read_to_string(&dest).unwrap(), "old");
            assert_eq!(mode_of(temp), 0o600, "made private before the refusal");
            let acl = acl_of(temp).unwrap();
            assert!(!grants_a_named_entry(&acl), "the mask grants nothing");
        }

        /// R14-1, round 9 review BLOCKERS 4 and 5 (K-d, K-e): after the ACL
        /// is installed, no chmod runs, so no mode read earlier can reopen the
        /// mask and no failing chmod can follow an installed ACL. Observable
        /// deterministically through P's setgid bit, which only a chmod would
        /// carry: the new P has exactly the mode the installed ACL gives
        /// (`0640`), and P's ACL bytes. (P's special bits are not carried in
        /// the ACL branch, a documented residual.)
        #[tokio::test]
        async fn an_installed_acl_is_the_last_permission_change() {
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("report.md");
            std::fs::write(&dest, "old").unwrap();
            if !set_crafted_acl(&dest) {
                return;
            }
            std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o2640)).unwrap();
            assert_eq!(mode_of(&dest), 0o2640);
            let acl = acl_of(&dest);

            replace_file_atomically(&dest, b"new").await.unwrap();

            assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new");
            assert_eq!(acl_of(&dest), acl, "P's access ACL");
            assert_eq!(
                mode_of(&dest),
                0o640,
                "only what the ACL sets: no chmod after it"
            );
        }

        /// A report without an access ACL gets none.
        #[tokio::test]
        async fn a_report_without_an_acl_gets_none() {
            let dir = tempfile::tempdir().unwrap();
            if !acls_supported(dir.path()) {
                return;
            }
            let dest = dir.path().join("report.md");
            std::fs::write(&dest, "old").unwrap();
            assert_eq!(acl_of(&dest), None);

            replace_file_atomically(&dest, b"new").await.unwrap();

            assert_eq!(acl_of(&dest), None);
        }
    }

    #[cfg(unix)]
    fn set_mode(path: &std::path::Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Makes directory `path` impossible to open (so to sync) while entries
    /// can still be created in it: write and search permission only. `false`
    /// (mode restored, the caller skips) where that does not hold, e.g. as
    /// root.
    #[cfg(unix)]
    fn make_unsyncable(path: &std::path::Path) -> bool {
        set_mode(path, 0o300);
        if std::fs::File::open(path).is_ok() {
            set_mode(path, 0o700);
            eprintln!("skipped: {} can still be opened (root?)", path.display());
            return false;
        }
        true
    }

    /// R9 Q5, review B5: the directory of the staged file cannot be synced
    /// (here it cannot be opened: write and search permission only). The
    /// stage fails, so nothing is committed, and no temp file is left.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_staged_file_whose_directory_cannot_be_synced_fails_the_stage() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("ai");
        std::fs::create_dir(&sub).unwrap();
        if !make_unsyncable(&sub) {
            return;
        }
        let target = LocalFsTarget::new(dir.path().to_path_buf());

        let staged = target.stage_local(&report_at("ai/report.md", "new")).await;

        set_mode(&sub, 0o700);
        assert!(staged.is_err(), "{staged:?}");
        assert_eq!(
            std::fs::read_dir(&sub).unwrap().count(),
            0,
            "no temp file left"
        );
    }

    /// R9 Q5: a directory created for the report is synced into its parent;
    /// a parent that cannot be synced fails the stage.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_directory_created_for_the_report_is_synced_into_its_parent() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("ai");
        std::fs::create_dir(&sub).unwrap();
        if !make_unsyncable(&sub) {
            return;
        }
        let target = LocalFsTarget::new(dir.path().to_path_buf());

        let staged = target
            .stage_local(&report_at("ai/2026/report.md", "new"))
            .await;

        set_mode(&sub, 0o700);
        assert!(staged.is_err(), "{staged:?}");
    }

    /// R9 Q5: an output root created for the report is synced into its
    /// parent too; a parent that cannot be synced fails the stage.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_output_root_created_for_the_report_is_synced_into_its_parent() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("data");
        std::fs::create_dir(&parent).unwrap();
        if !make_unsyncable(&parent) {
            return;
        }
        let target = LocalFsTarget::new(parent.join("output"));

        let staged = target.stage_local(&report_at("ai/report.md", "new")).await;

        set_mode(&parent, 0o700);
        assert!(staged.is_err(), "{staged:?}");
    }

    /// R9 Q5: the rename happened but its directory cannot be synced: the
    /// commit is reported failed (the caller keeps the pending rename).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_rename_whose_directory_cannot_be_synced_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let target = LocalFsTarget::new(dir.path().to_path_buf());
        let staged = target
            .stage_local(&report_at("ai/report.md", "new"))
            .await
            .unwrap()
            .unwrap();
        let sub = dir.path().join("ai");
        if !make_unsyncable(&sub) {
            return;
        }

        let renamed = target
            .commit_staged_local(&staged.temp_path, &staged.local_path)
            .await;
        // The next attempt finds the report in place: the directory is
        // synced before that is reported (the caller then clears the mark).
        let retried = target
            .commit_staged_local(&staged.temp_path, &staged.local_path)
            .await;

        set_mode(&sub, 0o700);
        assert!(renamed.is_err(), "{renamed:?}");
        assert!(retried.is_err(), "{retried:?}");
        assert_eq!(
            target
                .commit_staged_local(&staged.temp_path, &staged.local_path)
                .await
                .unwrap(),
            StagedRename::AlreadyInPlace
        );
    }

    /// R9 Q9: a staged report stays 0600 until its commit (a crash before
    /// the commit leaves no readable copy); the rename gives it the final
    /// mode — here that of the report it replaces.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_staged_file_stays_private_until_its_commit() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("ai")).unwrap();
        let dest = dir.path().join("ai/report.md");
        std::fs::write(&dest, "old").unwrap();
        set_mode(&dest, 0o644);
        let target = LocalFsTarget::new(dir.path().to_path_buf());

        let staged = target
            .stage_local(&report_at("ai/report.md", "new"))
            .await
            .unwrap()
            .unwrap();

        let mode =
            |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode(Path::new(&staged.temp_path)),
            0o600,
            "private before the commit"
        );
        target
            .commit_staged_local(&staged.temp_path, &staged.local_path)
            .await
            .unwrap();
        assert_eq!(mode(&dest), 0o644, "the replaced report's mode");
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), "new");
    }

    #[test]
    fn temp_names_are_short_and_unique() {
        let first = next_temp_name();
        let second = next_temp_name();
        assert_ne!(first, second);
        assert!(first.len() < 64, "{first}");
        assert!(first.starts_with('.') && first.ends_with(".tmp"));
    }
}
