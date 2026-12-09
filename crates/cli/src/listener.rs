use crate::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LocalOwner {
    #[cfg(unix)]
    uid: u32,
    #[cfg(not(unix))]
    foreign: bool,
}

impl LocalOwner {
    pub(crate) fn current() -> Self {
        #[cfg(unix)]
        {
            Self {
                uid: nix::unistd::getuid().as_raw(),
            }
        }
        #[cfg(not(unix))]
        {
            Self { foreign: false }
        }
    }

    #[cfg(test)]
    pub(crate) fn other() -> Self {
        #[cfg(unix)]
        {
            Self {
                uid: nix::unistd::getuid().as_raw().wrapping_add(1),
            }
        }
        #[cfg(not(unix))]
        {
            Self { foreign: true }
        }
    }

    #[cfg(test)]
    pub(crate) fn is_current(self) -> bool {
        #[cfg(unix)]
        {
            self.uid == nix::unistd::getuid().as_raw()
        }
        #[cfg(not(unix))]
        {
            !self.foreign
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Ours,
    Foreign,
    Absent,
}

#[cfg(any(target_os = "linux", test))]
const LISTEN: &str = "0A";

#[cfg(any(target_os = "linux", test))]
pub(crate) fn judge(tables: &[&str], port: u16, uid: u32) -> Verdict {
    let suffix = format!(":{port:04X}");
    let mut ours = false;
    for table in tables {
        for row in table.lines().skip(1) {
            let columns: Vec<&str> = row.split_whitespace().collect();
            let (Some(local), Some(state), Some(owner)) =
                (columns.get(1), columns.get(3), columns.get(7))
            else {
                continue;
            };
            if *state != LISTEN || !local.ends_with(&suffix) {
                continue;
            }
            if owner.parse::<u32>() == Ok(uid) {
                ours = true;
            } else {
                return Verdict::Foreign;
            }
        }
    }
    if ours { Verdict::Ours } else { Verdict::Absent }
}

#[cfg(target_os = "linux")]
async fn verdict(port: u16, owner: LocalOwner) -> Result<Verdict, Error> {
    let v4 = tokio::fs::read_to_string("/proc/net/tcp").await?;
    let v6 = match tokio::fs::read_to_string("/proc/net/tcp6").await {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    Ok(judge(&[&v4, &v6], port, owner.uid))
}

#[cfg(any(all(unix, not(target_os = "linux")), test))]
pub(crate) fn judge_lsof(output: &str, uid: u32) -> Verdict {
    let mut owner: Option<u32> = None;
    let mut ours = false;
    for line in output.lines() {
        let Some(tag) = line.chars().next() else {
            continue;
        };
        let value = &line[tag.len_utf8()..];
        match tag {
            'p' => owner = None,
            'u' => match value.parse::<u32>() {
                Ok(parsed) => owner = Some(parsed),
                Err(_) => return Verdict::Absent,
            },
            'n' => match owner {
                Some(parsed) if parsed == uid => ours = true,
                Some(_) => return Verdict::Foreign,
                None => return Verdict::Absent,
            },
            'a' | 'c' | 'd' | 'f' | 'g' | 'G' | 'i' | 'k' | 'l' | 'L' | 'o' | 'P' | 'R' | 's'
            | 'S' | 't' | 'T' | 'z' | 'Z' => {}
            _ => return Verdict::Absent,
        }
    }
    if ours { Verdict::Ours } else { Verdict::Absent }
}

#[cfg(all(unix, not(target_os = "linux")))]
async fn verdict(port: u16, owner: LocalOwner) -> Result<Verdict, Error> {
    let output = tokio::process::Command::new("lsof")
        .args(["-nP", "-F", "pun"])
        .arg(format!("-iTCP:{port}"))
        .args(["-sTCP:LISTEN"])
        .output()
        .await?;
    Ok(judge_lsof(
        &String::from_utf8_lossy(&output.stdout),
        owner.uid,
    ))
}

#[cfg(windows)]
async fn verdict(port: u16, owner: LocalOwner) -> Result<Verdict, Error> {
    tokio::task::spawn_blocking(move || windows_verdict(port, owner)).await?
}

#[cfg(windows)]
fn windows_verdict(port: u16, owner: LocalOwner) -> Result<Verdict, Error> {
    use netstat2::{AddressFamilyFlags, ProtocolFlags, ProtocolSocketInfo, TcpState};
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

    let sockets = netstat2::get_sockets_info(
        AddressFamilyFlags::IPV4 | AddressFamilyFlags::IPV6,
        ProtocolFlags::TCP,
    )
    .map_err(|error| Error::Io(std::io::Error::other(error.to_string())))?;

    let mut listening_pids = Vec::new();
    let mut found = false;
    for socket in sockets {
        if let ProtocolSocketInfo::Tcp(tcp) = socket.protocol_socket_info
            && tcp.state == TcpState::Listen
            && tcp.local_port == port
        {
            found = true;
            if socket.associated_pids.is_empty() {
                return Ok(Verdict::Foreign);
            }
            listening_pids.extend(socket.associated_pids);
        }
    }
    if !found {
        return Ok(Verdict::Absent);
    }

    let current_pid = Pid::from_u32(std::process::id());
    let mut refresh = vec![current_pid];
    for pid in &listening_pids {
        let target = Pid::from_u32(*pid);
        if !refresh.contains(&target) {
            refresh.push(target);
        }
    }
    let mut system =
        System::new().map_err(|error| Error::Io(std::io::Error::other(error.to_string())))?;
    system.refresh_processes_specifics(
        ProcessesToUpdate::Some(&refresh),
        false,
        ProcessRefreshKind::nothing().with_user(UpdateKind::Always),
    );
    let Some(me) = system
        .process(current_pid)
        .and_then(sysinfo::Process::user_id)
    else {
        return Ok(Verdict::Absent);
    };
    for pid in listening_pids {
        let target = Pid::from_u32(pid);
        let Some(proc_user) = system.process(target).and_then(sysinfo::Process::user_id) else {
            return Ok(Verdict::Foreign);
        };
        if owner.foreign || proc_user != me {
            return Ok(Verdict::Foreign);
        }
    }
    Ok(Verdict::Ours)
}

#[cfg(not(any(unix, windows)))]
#[expect(clippy::unused_async)]
async fn verdict(_port: u16, _owner: LocalOwner) -> Result<Verdict, Error> {
    Ok(Verdict::Absent)
}

pub(crate) async fn require_ours(port: u16, owner: LocalOwner) -> Result<(), Error> {
    match verdict(port, owner).await? {
        Verdict::Ours => Ok(()),
        Verdict::Foreign => Err(Error::ListenerNotOurs { port }),
        Verdict::Absent => Err(Error::GatewayNotRunning { port }),
    }
}

#[cfg(test)]
mod tests {
    use super::{Verdict, judge, judge_lsof};

    const HEADER: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";

    fn table(rows: &[(&str, &str, u32)]) -> String {
        let body: Vec<String> = rows
            .iter()
            .map(|(local, state, uid)| {
                format!(
                    "   0: {local} 00000000:0000 {state} 00000000:00000000 00:00000000 00000000  {uid}        0 1 1 0\n"
                )
            })
            .collect();
        format!("{HEADER}{}", body.concat())
    }

    #[test]
    fn a_listener_of_another_user_is_foreign() {
        let tcp = table(&[("0100007F:F572", "0A", 1001)]);
        assert_eq!(judge(&[&tcp], 62834, 1000), Verdict::Foreign);
    }

    #[test]
    fn our_listener_is_ours_and_a_shared_port_is_foreign() {
        let ours = table(&[("0100007F:F572", "0A", 1000)]);
        assert_eq!(judge(&[&ours], 62834, 1000), Verdict::Ours);
        let both = table(&[("0100007F:F572", "0A", 1000), ("00000000:F572", "0A", 0)]);
        assert_eq!(judge(&[&both], 62834, 1000), Verdict::Foreign);
    }

    #[test]
    fn other_ports_and_established_sockets_do_not_count() {
        let tcp = table(&[("0100007F:F572", "01", 1001), ("0100007F:0050", "0A", 1001)]);
        assert_eq!(judge(&[&tcp], 62834, 1000), Verdict::Absent);
    }

    const OWN: &str = "p4121\nu501\nn127.0.0.1:62834\n";
    const FOREIGN: &str = "p88\nu0\nn*:62834\n";

    #[test]
    fn lsof_own_listener_alone_is_ours() {
        assert_eq!(judge_lsof(OWN, 501), Verdict::Ours);
        let both_stacks = "p4121\nu501\nn127.0.0.1:62834\nn[::1]:62834\n";
        assert_eq!(judge_lsof(both_stacks, 501), Verdict::Ours);
    }

    #[test]
    fn lsof_a_foreign_listener_refuses_even_beside_ours() {
        assert_eq!(judge_lsof(FOREIGN, 501), Verdict::Foreign);
        assert_eq!(
            judge_lsof(&format!("{OWN}{FOREIGN}"), 501),
            Verdict::Foreign
        );
        assert_eq!(
            judge_lsof(&format!("{FOREIGN}{OWN}"), 501),
            Verdict::Foreign
        );
    }

    #[test]
    fn lsof_empty_and_garbage_output_refuse() {
        assert_eq!(judge_lsof("", 501), Verdict::Absent);
        assert_eq!(
            judge_lsof("lsof: command not found\n", 501),
            Verdict::Absent
        );
        assert_eq!(judge_lsof("p1\nuroot\nn*:1\n", 501), Verdict::Absent);
        assert_eq!(judge_lsof("n*:62834\n", 501), Verdict::Absent);
        assert_eq!(
            judge_lsof(&format!("{OWN}!garbage\n"), 501),
            Verdict::Absent
        );
        assert_eq!(
            judge_lsof("p1\nu501\nf12\nPTCP\nn*:1\n", 501),
            Verdict::Ours
        );
    }
}
