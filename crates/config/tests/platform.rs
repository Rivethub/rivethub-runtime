use std::path::{Path, PathBuf};

use config::{
    Environment, Paths, fs as config_fs, host_name, normalize, process_alive, shared_dir,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn normalize_handles_unix_and_relative_paths() {
    assert_eq!(normalize(Path::new("/a/b/../c")), PathBuf::from("/a/c"));
    assert_eq!(normalize(Path::new("/../../a")), PathBuf::from("/a"));
    assert_eq!(normalize(Path::new("/")), PathBuf::from("/"));
    assert_eq!(normalize(Path::new("a/b/../c")), PathBuf::from("a/c"));
    assert_eq!(normalize(Path::new("../a")), PathBuf::from("../a"));
    assert_eq!(normalize(Path::new("a/..")), PathBuf::from("."));
    assert_eq!(normalize(Path::new(".")), PathBuf::from("."));
}

#[cfg(windows)]
#[test]
fn normalize_preserves_windows_prefixes() {
    assert_eq!(
        normalize(Path::new(r"C:\a\b\..\c")),
        PathBuf::from(r"C:\a\c")
    );
    assert_eq!(normalize(Path::new(r"C:\..\..\a")), PathBuf::from(r"C:\a"));
    assert_eq!(normalize(Path::new(r"C:\")), PathBuf::from(r"C:\"));
    assert_eq!(normalize(Path::new(r"C:a\..\b")), PathBuf::from(r"C:b"));
    assert_eq!(normalize(Path::new(r"C:..\a")), PathBuf::from(r"C:..\a"));
    assert_eq!(
        normalize(Path::new(r"\\server\share\..\..\b")),
        PathBuf::from(r"\\server\share\b")
    );
}

#[test]
fn host_name_and_process_alive_report_current_host_and_process() -> TestResult {
    let host = host_name()?;
    assert_ne!(host.trim(), "");
    assert!(!process_alive(0));
    assert!(process_alive(std::process::id()));
    Ok(())
}

#[test]
fn fs_helpers_operate_on_real_directories_and_files() -> TestResult {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("rivethub-config-fs-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let outcome = (|| -> TestResult {
        config_fs::set_private_dir(&dir)?;
        let file = dir.join("secret.txt");
        std::fs::write(&file, "ok")?;
        config_fs::set_private_file(&file)?;
        config_fs::sync_dir(&dir)?;
        let canonical = config_fs::canonical_path(&file)?;
        assert!(canonical.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(std::fs::metadata(&dir)?.permissions().mode() & 0o777, 0o700);
            assert_eq!(
                std::fs::metadata(&file)?.permissions().mode() & 0o777,
                0o600
            );
        }
        Ok(())
    })();
    std::fs::remove_dir_all(&dir)?;
    outcome
}

#[cfg(windows)]
#[test]
fn windows_environment_is_case_insensitive_and_supports_windows_fallbacks() -> TestResult {
    let env = Environment::from_vars([("Path", r"C:\Windows")]);
    assert_eq!(env.text("PATH"), Some(r"C:\Windows"));
    let updated = env.with_override("PATH", r"C:\Tools");
    assert_eq!(updated.text("Path"), Some(r"C:\Tools"));
    assert_eq!(updated.iter().count(), 1);

    let profile_env = Environment::from_vars([("USERPROFILE", r"C:\Users\alice")]);
    assert_eq!(profile_env.home().as_deref(), Some(r"C:\Users\alice"));
    let paths = Paths::new(&profile_env)?;
    assert_eq!(paths.home(), Path::new(r"C:\Users\alice"));
    assert_eq!(
        shared_dir(&profile_env),
        PathBuf::from(r"C:\Users\alice\.rivethub\shared")
    );

    let drive_env = Environment::from_vars([("HOMEDRIVE", "C:"), ("HOMEPATH", r"\Users\bob")]);
    assert_eq!(drive_env.home().as_deref(), Some(r"C:\Users\bob"));
    assert_eq!(Paths::new(&drive_env)?.home(), Path::new(r"C:\Users\bob"));

    let host_env = Environment::from_vars([("COMPUTERNAME", "WIN-BOX")]);
    assert_eq!(host_env.node_name("fallback")?, "WIN-BOX");
    Ok(())
}

#[cfg(windows)]
#[test]
fn set_private_dir_strips_explicit_grants_on_non_empty_dir_and_preserves_child_acls() -> TestResult
{
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "rivethub-config-acl-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir)?;
    let outcome = (|| -> TestResult {
        let child = dir.join("child.txt");
        std::fs::write(&child, "keep")?;
        let grant_dir = std::process::Command::new("icacls")
            .arg(&dir)
            .args(["/grant", "*S-1-1-0:(OI)(CI)(R)", "/q"])
            .output()?;
        assert!(grant_dir.status.success());
        let grant_child = std::process::Command::new("icacls")
            .arg(&child)
            .args(["/inheritance:r", "/grant", "*S-1-1-0:(R)", "/q"])
            .output()?;
        assert!(grant_child.status.success());

        config_fs::set_private_dir(&dir)?;

        let new_child = dir.join("fresh.txt");
        std::fs::write(&new_child, "private")?;
        assert!(!config_fs::is_shared_file(&new_child)?);
        assert!(config_fs::is_shared_file(&child)?);
        Ok(())
    })();
    std::fs::remove_dir_all(&dir)?;
    outcome
}

#[cfg(not(windows))]
#[test]
fn unix_shared_dir_uses_default_and_paths_require_home() -> TestResult {
    let env = Environment::from_vars([("HOME", "/home/alice")]);
    assert_eq!(env.home().as_deref(), Some("/home/alice"));
    assert_eq!(Paths::new(&env)?.home(), Path::new("/home/alice"));
    assert_eq!(shared_dir(&env), PathBuf::from("/rivet-shared"));
    Ok(())
}
