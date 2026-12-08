use std::io;

pub fn host_name() -> io::Result<String> {
    let raw = hostname::get()?;
    let text = raw.into_string().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "system hostname is not valid UTF-8",
        )
    })?;
    if text.trim().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "system hostname is empty",
        ));
    }
    Ok(text)
}

#[cfg(unix)]
pub fn process_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX.cast_unsigned() {
        return false;
    }
    let raw = pid.cast_signed();
    matches!(
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw), None),
        Ok(()) | Err(nix::errno::Errno::EPERM)
    )
}

#[cfg(windows)]
pub fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let target = sysinfo::Pid::from_u32(pid);
    #[cfg_attr(dylint_lib = "rr_lints", expect(fallback))]
    let Ok(mut system) = sysinfo::System::new() else {
        return false;
    };
    system.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&[target]),
        false,
        sysinfo::ProcessRefreshKind::nothing(),
    );
    system.process(target).is_some()
}

#[cfg(not(any(unix, windows)))]
pub fn process_alive(_pid: u32) -> bool {
    false
}
