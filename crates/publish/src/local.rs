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

/// Gives `temp` its final mode — the replaced report's permissions, or for a
/// new report the mode a plain create in that directory gives (umask /
/// default ACL), read from an empty probe file — then atomically replaces
/// `dest` with it and fsyncs the directory so the rename survives a crash.
/// Linux, replacing a report: its POSIX access ACL is settled first, while
/// the temp file is still 0600 (`settle_access_acl`, R13-1); a new report
/// keeps what it inherited. Windows: the temp file inherits the directory's
/// ACL and a replaced report's explicit ACL is not carried over (only the
/// read-only flag is), a documented limitation (plan/04 §4.1). Every
/// failure is returned; the temp file is left to the caller.
async fn commit_temp(temp: &Path, dest: &Path, dir: &Path) -> Result<(), PublishError> {
    let final_permissions = match existing_permissions(dest).await? {
        Some(permissions) => {
            // R13-1 (J1): before the chmod below, so a refusal or a failure
            // never leaves a widened temp file; either keeps P as it is.
            #[cfg(target_os = "linux")]
            settle_access_acl(dest, temp).await?;
            Some(permissions)
        }
        None => default_create_permissions(dir).await?,
    };
    if let Some(permissions) = final_permissions {
        fs::set_permissions(temp, permissions).await?;
    }
    fs::rename(temp, dest).await?;
    sync_dir(dir).await
}

/// The POSIX access ACL xattr (Linux).
#[cfg(target_os = "linux")]
const ACCESS_ACL: &[u8] = b"system.posix_acl_access\0";

/// R13-1 (J1), Linux: settles the access ACL of `temp`, which is to replace
/// the report P at `dest`, while `temp` is still 0600 (every call here that
/// can fail runs before the chmod to P's mode):
/// - P (following a link, as `existing_permissions` does; its contents are
///   never opened) has an access ACL: it is copied onto `temp` only when P,
///   by `lstat`, is a regular file whose owner and group are `temp`'s (the
///   writer's). Otherwise the replacement is refused, naming what differs
///   (`it is a symbolic link`, `owner <uid> ≠ <writer uid>`,
///   `group <gid> ≠ <writer gid>`), and P keeps its ACL and is left as it
///   is: the copied `user::` and `group::` entries would grant the writer
///   and the writer's group, and a link target's ACL would land on a new
///   file at P, perhaps in a more open directory.
/// - P has none (`ENODATA`): any access ACL `temp` inherited from a default
///   ACL of the directory is removed, so P's mode alone decides (a default
///   ACL added after P widens nothing). `ENODATA` can also mean the ACL is
///   not visible to this caller (getxattr(2)); it is then taken as none.
/// - No ACL support (`ENOTSUP`): nothing to settle; the chmod still runs.
///
/// Any other failure is an error naming P (or the temp file) and the errno:
/// the caller does not rename.
#[cfg(target_os = "linux")]
async fn settle_access_acl(dest: &Path, temp: &Path) -> Result<(), PublishError> {
    let (dest, temp) = (dest.to_path_buf(), temp.to_path_buf());
    tokio::task::spawn_blocking(move || settle_access_acl_blocking(&dest, &temp))
        .await
        .map_err(|error| PublishError::LocalIoError(std::io::Error::other(error)))?
}

#[cfg(target_os = "linux")]
fn settle_access_acl_blocking(dest: &Path, temp: &Path) -> Result<(), PublishError> {
    use std::ffi::CString;
    use std::io::Error;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let failed = |action: &str, error: Error| {
        PublishError::LocalIoError(Error::new(
            error.kind(),
            format!("{action} the access ACL of {}: {error}", dest.display()),
        ))
    };
    let c_path = |path: &Path| {
        CString::new(path.as_os_str().as_bytes())
            .map_err(|_| PublishError::InvalidPath(path.display().to_string()))
    };
    let (source, target) = (c_path(dest)?, c_path(temp)?);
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
    match read {
        AccessAcl::Unsupported => Ok(()),
        AccessAcl::Absent => {
            // SAFETY: `target` and `ACCESS_ACL` are NUL-terminated.
            let removed = unsafe { libc::removexattr(target.as_ptr(), ACCESS_ACL.as_ptr().cast()) };
            if removed == 0 {
                return Ok(());
            }
            let error = Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::ENODATA | libc::ENOTSUP) => Ok(()),
                _ => Err(PublishError::LocalIoError(Error::new(
                    error.kind(),
                    format!(
                        "cannot remove the access ACL the temp file {} inherited (it replaces \
                         {}, which has none): {error}",
                        temp.display(),
                        dest.display()
                    ),
                ))),
            }
        }
        AccessAcl::Present(acl) => {
            let owner_of = |path: &Path, metadata: std::io::Result<std::fs::Metadata>| {
                metadata.map_err(|error| {
                    PublishError::LocalIoError(Error::new(
                        error.kind(),
                        format!("cannot read the owner of {}: {error}", path.display()),
                    ))
                })
            };
            let entry = owner_of(dest, std::fs::symlink_metadata(dest))?;
            let report = owner_of(dest, std::fs::metadata(dest))?;
            // The temp file is the regular file `write_temp` created.
            let writer = owner_of(temp, std::fs::symlink_metadata(temp))?;
            let mut differs = Vec::new();
            if entry.file_type().is_symlink() {
                differs.push("it is a symbolic link".to_string());
            } else if !entry.file_type().is_file() {
                differs.push("it is not a regular file".to_string());
            }
            if report.uid() != writer.uid() {
                differs.push(format!("owner {} ≠ {}", report.uid(), writer.uid()));
            }
            if report.gid() != writer.gid() {
                differs.push(format!("group {} ≠ {}", report.gid(), writer.gid()));
            }
            if !differs.is_empty() {
                return Err(PublishError::LocalIoError(Error::other(format!(
                    "cannot keep the access ACL of {dest}: {}; {dest} keeps its ACL and is left \
                     as it is",
                    differs.join(", "),
                    dest = dest.display()
                ))));
            }
            // SAFETY: `target` and `ACCESS_ACL` are NUL-terminated; `acl`
            // has `acl.len()` readable bytes.
            let written = unsafe {
                libc::setxattr(
                    target.as_ptr(),
                    ACCESS_ACL.as_ptr().cast(),
                    acl.as_ptr().cast(),
                    acl.len(),
                    0,
                )
            };
            if written != 0 {
                return Err(failed("cannot copy", Error::last_os_error()));
            }
            Ok(())
        }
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

        /// A failure to read P's ACL (here P is gone) or to write it onto
        /// the temp file (here the temp file is a dangling link, so its
        /// owner reads but `setxattr`, following it, fails) is an error
        /// naming P, never "nothing to copy": the caller does not rename.
        #[test]
        fn an_acl_that_cannot_be_read_or_copied_is_an_error() {
            let dir = tempfile::tempdir().unwrap();
            let dest = dir.path().join("report.md");
            std::fs::write(&dest, "old").unwrap();
            if !set_crafted_acl(&dest) {
                return;
            }
            let temp = dir.path().join(".rss-ai-news.gone.tmp");
            std::os::unix::fs::symlink("nowhere", &temp).unwrap();

            let copy = settle_access_acl_blocking(&dest, &temp)
                .unwrap_err()
                .to_string();
            assert!(copy.contains("cannot copy the access ACL of"), "{copy}");
            assert!(copy.contains(&dest.display().to_string()), "{copy}");
            assert!(copy.contains("os error"), "{copy}");

            let missing = dir.path().join("missing.md");
            let read = settle_access_acl_blocking(&missing, &dest)
                .unwrap_err()
                .to_string();
            assert!(read.contains("cannot read the access ACL of"), "{read}");
            assert!(read.contains("os error"), "{read}");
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
