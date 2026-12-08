use std::io;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;

#[cfg(unix)]
pub fn sync_dir(path: &Path) -> io::Result<()> {
    let canonical = std::fs::canonicalize(path)?;
    std::fs::File::open(canonical)?.sync_all()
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
pub fn is_shared_file(path: &Path) -> io::Result<bool> {
    let mode = std::fs::metadata(path)?.permissions().mode() & 0o777;
    Ok(mode & 0o077 != 0)
}

#[cfg(windows)]
pub fn is_shared_file(path: &Path) -> io::Result<bool> {
    windows_acl::is_shared(path)
}

#[cfg(not(any(unix, windows)))]
pub fn is_shared_file(_path: &Path) -> io::Result<bool> {
    Ok(false)
}

pub fn canonical_path(path: &Path) -> io::Result<PathBuf> {
    dunce::canonicalize(path)
}

#[cfg(any(windows, test))]
mod sddl {
    pub(super) fn disallowed_allow_trustees(sddl: &str, owner_sid: &str) -> Option<Vec<String>> {
        let dacl = extract_dacl(sddl)?;
        let mut saw_ace = false;
        let mut disallowed = Vec::new();
        let mut rest = dacl;
        while let Some(open) = rest.find('(') {
            let after_open = &rest[open + 1..];
            let close = after_open.find(')')?;
            let ace = &after_open[..close];
            rest = &after_open[close + 1..];
            saw_ace = true;
            let mut parts = ace.split(';');
            let (Some(ace_type), Some(_), Some(_), Some(_), Some(_), Some(trustee), None) = (
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
            ) else {
                return None;
            };
            if matches!(ace_type, "D" | "OD" | "XD") {
                continue;
            }
            if !is_privileged_or_owner(trustee, owner_sid) {
                let target =
                    sddl_trustee_to_icacls_sid(trustee).unwrap_or_else(|| trustee.to_owned());
                if !disallowed.contains(&target) {
                    disallowed.push(target);
                }
            }
        }
        if !saw_ace {
            return None;
        }
        Some(disallowed)
    }

    pub(super) fn allows_other_users(sddl: &str, owner_sid: &str) -> bool {
        match disallowed_allow_trustees(sddl, owner_sid) {
            Some(extra) => !extra.is_empty(),
            None => true,
        }
    }

    fn extract_dacl(sddl: &str) -> Option<&str> {
        let start = if let Some(rest) = sddl.strip_prefix("D:") {
            rest
        } else {
            let index = sddl.find("D:")?;
            &sddl[index + 2..]
        };
        let end = start.find("S:").unwrap_or(start.len());
        Some(&start[..end])
    }

    fn is_privileged_or_owner(trustee: &str, owner_sid: &str) -> bool {
        trustee.eq_ignore_ascii_case(owner_sid)
            || matches!(
                trustee,
                "SY" | "S-1-5-18" | "BA" | "S-1-5-32-544" | "CO" | "OW"
            )
    }

    fn sddl_trustee_to_icacls_sid(trustee: &str) -> Option<String> {
        let mapped = match trustee {
            "WD" => "S-1-1-0",
            "BU" => "S-1-5-32-545",
            "AU" => "S-1-5-11",
            "IU" => "S-1-5-4",
            "AN" => "S-1-5-7",
            "BG" => "S-1-5-32-546",
            "NU" => "S-1-5-2",
            "PU" => "S-1-5-32-547",
            "RC" => "S-1-5-12",
            "AC" => "S-1-15-2-1",
            _ if trustee.starts_with("S-") => trustee,
            _ => return None,
        };
        Some(format!("*{mapped}"))
    }
}

#[cfg(windows)]
mod windows_acl {
    use std::io;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::sddl;

    static OWNER_SID: OnceLock<String> = OnceLock::new();
    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    pub(super) fn restrict(path: &Path, is_dir: bool) -> io::Result<()> {
        let sid = current_user_sid()?;
        let grant = if is_dir {
            format!("*{sid}:(OI)(CI)(F)")
        } else {
            format!("*{sid}:(F)")
        };
        run_icacls(path, &["/inheritance:r", "/grant:r", &grant, "/q"])?;
        let text = read_sddl(path)?;
        let extra = sddl::disallowed_allow_trustees(&text, sid).ok_or_else(|| {
            io::Error::other("could not parse Windows ACL after restricting path")
        })?;
        if !extra.is_empty() {
            let mut command = Command::new(icacls_exe());
            command.arg(path);
            for trustee in &extra {
                command.args(["/remove:g", trustee]);
            }
            command.arg("/q");
            let output = command.output()?;
            if !output.status.success() {
                return Err(io::Error::other(format!(
                    "icacls /remove:g failed for {}: {}",
                    path.display(),
                    String::from_utf8_lossy(&output.stderr).trim()
                )));
            }
        }
        Ok(())
    }

    pub(super) fn is_shared(path: &Path) -> io::Result<bool> {
        let sid = current_user_sid()?;
        let text = read_sddl(path)?;
        Ok(sddl::allows_other_users(&text, sid))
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

    fn current_user_sid() -> io::Result<&'static str> {
        if let Some(sid) = OWNER_SID.get() {
            return Ok(sid.as_str());
        }
        let pid = sysinfo::Pid::from_u32(std::process::id());
        let mut system =
            sysinfo::System::new().map_err(|error| io::Error::other(error.to_string()))?;
        system.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::Some(&[pid]),
            false,
            sysinfo::ProcessRefreshKind::nothing().with_user(sysinfo::UpdateKind::Always),
        );
        let sid = system
            .process(pid)
            .and_then(sysinfo::Process::user_id)
            .map(ToString::to_string)
            .filter(|value| value.starts_with("S-"))
            .ok_or_else(|| io::Error::other("cannot determine current Windows user SID"))?;
        Ok(OWNER_SID.get_or_init(|| sid).as_str())
    }

    fn run_icacls(path: &Path, args: &[&str]) -> io::Result<()> {
        let output = Command::new(icacls_exe()).arg(path).args(args).output()?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "icacls failed for {}: {}",
                path.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(())
    }

    struct TempCleanup(PathBuf);

    impl Drop for TempCleanup {
        fn drop(&mut self) {
            drop(std::fs::remove_file(&self.0));
        }
    }

    fn read_sddl(path: &Path) -> io::Result<String> {
        let env = crate::Environment::from_process();
        let temp_root = env
            .get("TEMP")
            .or_else(|| env.get("TMP"))
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| path.parent().map(Path::to_path_buf))
            .ok_or_else(|| io::Error::other("cannot locate temporary directory for ACL check"))?;
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let save_path = temp_root.join(format!("rh-acl-{}-{seq}.tmp", std::process::id()));
        let _cleanup = TempCleanup(save_path.clone());
        let output = Command::new(icacls_exe())
            .arg(path)
            .arg("/save")
            .arg(&save_path)
            .arg("/q")
            .output()?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "icacls /save failed for {}: {}",
                path.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let raw = std::fs::read(&save_path)?;
        let decoded = decode_wide_text(&raw)?;
        decoded
            .lines()
            .nth(1)
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing SDDL line"))
    }

    fn decode_wide_text(raw: &[u8]) -> io::Result<String> {
        use std::os::windows::ffi::OsStringExt as _;

        let (chunks, remainder) = raw.as_chunks::<2>();
        if !remainder.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "odd byte count in wide SDDL output",
            ));
        }
        let mut wide = chunks.iter().copied().map(u16::from_le_bytes).peekable();
        if wide.peek() == Some(&0xFEFF) {
            wide.next();
        }
        let os = std::ffi::OsString::from_wide(&wide.collect::<Vec<_>>());
        os.into_string().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "wide SDDL output was not valid Unicode",
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::sddl;

    #[test]
    fn sddl_accepts_owner_system_and_admins_only() {
        let owner = "S-1-5-21-100-200-300-1001";
        assert!(!sddl::allows_other_users(
            "D:P(A;;FA;;;S-1-5-21-100-200-300-1001)",
            owner
        ));
        assert!(!sddl::allows_other_users(
            "D:AI(A;ID;FA;;;SY)(A;ID;FA;;;BA)(A;ID;FA;;;S-1-5-21-100-200-300-1001)",
            owner
        ));
        assert!(!sddl::allows_other_users(
            "D:P(D;;FR;;;WD)(A;;FA;;;S-1-5-21-100-200-300-1001)",
            owner
        ));
    }

    #[test]
    fn sddl_rejects_everyone_users_authenticated_other_sids_and_empty_dacl() {
        let owner = "S-1-5-21-100-200-300-1001";
        for shared in [
            "D:AI(A;ID;FA;;;S-1-5-21-100-200-300-1001)(A;ID;0x1200a9;;;BU)",
            "D:(A;;FA;;;S-1-5-21-100-200-300-1001)(A;;FR;;;WD)",
            "D:(A;;FA;;;S-1-5-21-100-200-300-1001)(A;;FR;;;AU)",
            "D:(A;;FA;;;S-1-5-21-100-200-300-1001)(A;;FR;;;S-1-5-21-100-200-300-1002)",
            "D:",
            "",
        ] {
            assert!(sddl::allows_other_users(shared, owner), "{shared}");
        }
        assert_eq!(
            sddl::disallowed_allow_trustees(
                "D:(A;;FA;;;S-1-5-21-100-200-300-1001)(A;;FR;;;WD)(A;;FR;;;BU)",
                owner
            ),
            Some(vec!["*S-1-1-0".to_owned(), "*S-1-5-32-545".to_owned()])
        );
    }
}
