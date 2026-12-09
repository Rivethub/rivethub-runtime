use std::collections::hash_map::RandomState;
use std::fs::{File, OpenOptions};
use std::hash::BuildHasher as _;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

static PRIVATE_STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(unix)]
pub fn sync_dir(path: &Path) -> io::Result<()> {
    let canonical = std::fs::canonicalize(path)?;
    File::open(canonical)?.sync_all()
}

#[cfg(not(unix))]
pub fn sync_dir(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
pub fn set_private_dir(path: &Path) -> io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

#[cfg(windows)]
pub fn set_private_dir(path: &Path) -> io::Result<()> {
    windows_acl::restrict(path, true)
}

#[cfg(not(any(unix, windows)))]
pub fn set_private_dir(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
pub fn set_private_file(path: &Path) -> io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(windows)]
pub fn set_private_file(path: &Path) -> io::Result<()> {
    windows_acl::restrict(path, false)
}

#[cfg(not(any(unix, windows)))]
pub fn set_private_file(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
pub fn is_shared_file_handle(file: &File) -> io::Result<bool> {
    let mode = file.metadata()?.permissions().mode() & 0o777;
    Ok(mode & 0o077 != 0)
}

#[cfg(windows)]
pub fn is_shared_file_handle(file: &File) -> io::Result<bool> {
    windows_acl::is_shared_handle(file)
}

#[cfg(not(any(unix, windows)))]
pub fn is_shared_file_handle(_file: &File) -> io::Result<bool> {
    Ok(false)
}

pub fn is_shared_file(path: &Path) -> io::Result<bool> {
    let file = File::open(path)?;
    is_shared_file_handle(&file)
}

#[cfg(unix)]
pub fn is_shared_dir(path: &Path) -> io::Result<bool> {
    let mode = std::fs::symlink_metadata(path)?.permissions().mode() & 0o777;
    Ok(mode & 0o077 != 0)
}

#[cfg(windows)]
pub fn is_shared_dir(path: &Path) -> io::Result<bool> {
    windows_acl::is_shared_dir(path)
}

#[cfg(not(any(unix, windows)))]
pub fn is_shared_dir(_path: &Path) -> io::Result<bool> {
    Ok(false)
}

pub fn write_private_file_staged(destination: &Path, bytes: &[u8]) -> io::Result<()> {
    let seq = PRIVATE_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nonce = RandomState::new().hash_one((std::process::id(), seq));
    let mut staged_os = destination.as_os_str().to_os_string();
    staged_os.push(format!(".{}.{seq}-{nonce:016x}.tmp", std::process::id()));
    let staged = PathBuf::from(staged_os);
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.share_mode(0);
    }
    let mut file = options.open(&staged)?;
    let outcome = (|| -> io::Result<()> {
        #[cfg(windows)]
        {
            set_private_file(&staged)?;
            if is_shared_file_handle(&file)? {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "staged file retained shared Windows ACL",
                ));
            }
        }
        file.write_all(bytes)?;
        file.sync_all()
    })();
    drop(file);
    if let Err(error) = outcome {
        drop(std::fs::remove_file(&staged));
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&staged, destination) {
        drop(std::fs::remove_file(&staged));
        return Err(error);
    }
    Ok(())
}

pub fn canonical_path(path: &Path) -> io::Result<PathBuf> {
    dunce::canonicalize(path)
}

#[cfg(windows)]
mod windows_acl {
    use std::collections::hash_map::RandomState;
    use std::ffi::OsString;
    use std::fs::{File, OpenOptions};
    use std::hash::BuildHasher as _;
    use std::io::{self, Write as _};
    use std::os::windows::ffi::OsStrExt as _;
    use std::os::windows::fs::OpenOptionsExt as _;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};

    use win_custody::{ObjectSecurityDescriptor, OwnedSid, SecurityDescriptor};

    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

    static OWNER_SID: OnceLock<String> = OnceLock::new();
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempCleanup(PathBuf);

    impl Drop for TempCleanup {
        fn drop(&mut self) {
            drop(std::fs::remove_file(&self.0));
        }
    }

    pub(super) fn restrict(path: &Path, is_dir: bool) -> io::Result<()> {
        let sid = current_user_sid()?;
        if is_dir && std::fs::read_dir(path)?.next().is_some() {
            return restrict_non_empty_dir(path, sid);
        }
        let sddl = if is_dir {
            format!("D:P(A;OICI;FA;;;{sid})")
        } else {
            format!("D:P(A;;FA;;;{sid})")
        };
        SecurityDescriptor::from_sddl(&sddl)?.apply_to_tree(path, true)
    }

    fn restrict_non_empty_dir(path: &Path, sid: &str) -> io::Result<()> {
        let canonical = super::canonical_path(path)?;
        if !is_shared_dir(&canonical)? {
            return Ok(());
        }
        let parent = canonical.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot restrict non-empty root directory without parent",
            )
        })?;
        let name = canonical.file_name().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot determine directory name for ACL restore",
            )
        })?;
        let env = crate::Environment::from_process();
        let temp_root = env
            .get("TEMP")
            .or_else(|| env.get("TMP"))
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| parent.to_path_buf());
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let nonce = RandomState::new().hash_one((std::process::id(), seq));
        let restore_path = temp_root.join(format!(
            "rh-acl-restore-{}-{seq}-{nonce:016x}.tmp",
            std::process::id()
        ));
        let mut restore_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .share_mode(0)
            .open(&restore_path)?;
        let _cleanup = TempCleanup(restore_path.clone());
        restrict(&restore_path, false)?;
        if is_shared_handle(&restore_file)? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "temporary ACL restore file retained shared Windows ACL",
            ));
        }
        let mut content = OsString::from(name);
        content.push(format!("\r\nD:P(A;OICI;FA;;;{sid})\r\n"));
        let mut bytes = Vec::with_capacity(content.len().saturating_mul(2));
        for code in content.encode_wide() {
            bytes.extend_from_slice(&code.to_le_bytes());
        }
        restore_file.write_all(&bytes)?;
        restore_file.sync_all()?;
        drop(restore_file);
        let output = Command::new(icacls_exe())
            .arg(parent)
            .arg("/restore")
            .arg(&restore_path)
            .arg("/q")
            .output()?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "icacls /restore failed for {}: {}",
                canonical.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        if is_shared_dir(&canonical)? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "directory retained shared Windows ACL or unexpected owner after restriction",
            ));
        }
        Ok(())
    }

    pub(super) fn is_shared_dir(path: &Path) -> io::Result<bool> {
        let dir_handle = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        is_shared_handle(&dir_handle)
    }

    fn icacls_exe() -> PathBuf {
        let env = crate::Environment::from_process();
        let root = env
            .get("SystemRoot")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        root.join("System32").join("icacls.exe")
    }

    pub(super) fn is_shared_handle(file: &File) -> io::Result<bool> {
        let sid = current_user_sid()?;
        let owner_sid = OwnedSid::from_string(sid)?;
        let system_sid = OwnedSid::from_string("S-1-5-18")?;
        let admins_sid = OwnedSid::from_string("S-1-5-32-544")?;
        let descriptor = ObjectSecurityDescriptor::query_kernel_object(file)?;
        let owner_allowed = match descriptor.owner() {
            Ok(owner) => {
                owner.matches(&owner_sid)
                    || owner.matches(&system_sid)
                    || owner.matches(&admins_sid)
            }
            Err(_) => return Ok(true),
        };
        if !owner_allowed {
            return Ok(true);
        }
        dacl_is_shared(&descriptor, sid)
    }

    fn dacl_is_shared(descriptor: &ObjectSecurityDescriptor, sid: &str) -> io::Result<bool> {
        let owner_sid = OwnedSid::from_string(sid)?;
        let system_sid = OwnedSid::from_string("S-1-5-18")?;
        let admins_sid = OwnedSid::from_string("S-1-5-32-544")?;
        let dacl = match descriptor.dacl() {
            Ok(dacl) => dacl,
            Err(_) => return Ok(true),
        };
        Ok(dacl.allowed_aces().any(|ace| {
            !ace.trustee_matches(&owner_sid)
                && !ace.trustee_matches(&system_sid)
                && !ace.trustee_matches(&admins_sid)
        }))
    }

    fn current_user_sid() -> io::Result<&'static str> {
        if let Some(sid) = OWNER_SID.get() {
            return Ok(sid.as_str());
        }
        let sid = win_custody::current_user_sid_string()?;
        Ok(OWNER_SID.get_or_init(|| sid).as_str())
    }
}
