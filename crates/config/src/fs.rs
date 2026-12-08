use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;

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

pub fn canonical_path(path: &Path) -> io::Result<PathBuf> {
    dunce::canonicalize(path)
}

#[cfg(windows)]
mod windows_acl {
    use std::fs::File;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::OnceLock;

    use win_custody::{ObjectSecurityDescriptor, OwnedSid, SecurityDescriptor};

    static OWNER_SID: OnceLock<String> = OnceLock::new();

    pub(super) fn restrict(path: &Path, is_dir: bool) -> io::Result<()> {
        let sid = current_user_sid()?;
        if is_dir && std::fs::read_dir(path)?.next().is_some() {
            let grant = format!("*{sid}:(OI)(CI)(F)");
            let output = Command::new(icacls_exe())
                .arg(path)
                .args(["/inheritance:r", "/grant:r", &grant, "/q"])
                .output()?;
            if !output.status.success() {
                return Err(io::Error::other(format!(
                    "icacls failed for {}: {}",
                    path.display(),
                    String::from_utf8_lossy(&output.stderr).trim()
                )));
            }
            return Ok(());
        }
        let sddl = if is_dir {
            format!("D:P(A;OICI;FA;;;{sid})")
        } else {
            format!("D:P(A;;FA;;;{sid})")
        };
        SecurityDescriptor::from_sddl(&sddl)?.apply_to_tree(path, true)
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
        let owner_sid = OwnedSid::from_string(current_user_sid()?)?;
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
