use std::{collections::HashSet, io};
use windows_sys::Win32::{
    Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
    NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
    },
    Networking::WinSock::AF_INET,
    System::{
        Diagnostics::ToolHelp::*,
        ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
        Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ},
    },
};

pub(crate) fn listener(port: u16) -> Option<u32> {
    let mut bytes = 0;
    // The table is a DWORD count followed by DWORD-aligned IPv4 rows.
    unsafe {
        GetExtendedTcpTable(
            std::ptr::null_mut(),
            &mut bytes,
            0,
            AF_INET.into(),
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        );
        let mut table = vec![0u32; (bytes as usize).div_ceil(4)];
        if table.is_empty()
            || GetExtendedTcpTable(
                table.as_mut_ptr().cast(),
                &mut bytes,
                0,
                AF_INET.into(),
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            ) != 0
        {
            return None;
        }
        let rows = std::slice::from_raw_parts(
            table[1..].as_ptr().cast::<MIB_TCPROW_OWNER_PID>(),
            table[0] as usize,
        );
        rows.iter()
            .find(|r| {
                u16::from_be(r.dwLocalPort as u16) == port
                    && r.dwLocalAddr.to_ne_bytes() == [127, 0, 0, 1]
            })
            .map(|r| r.dwOwningPid)
    }
}
fn working_set(pid: u32) -> Option<usize> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut counters: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        let ok = GetProcessMemoryInfo(
            process,
            &mut counters,
            size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        );
        CloseHandle(process);
        (ok != 0).then_some(counters.WorkingSetSize)
    }
}
pub(super) fn snapshot(hub: &crate::hub::Hub) -> io::Result<(usize, usize, String)> {
    let exe = std::env::current_exe()?;
    let name = exe.file_name().unwrap_or_default().to_string_lossy();
    let owner = hub
        .verified()
        .then(|| listener(hub.current_port()))
        .flatten();
    let mut launchers = HashSet::new();
    let mut tree = HashSet::new();
    let mut parents = Vec::new();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut ok = Process32FirstW(snapshot, &mut entry);
        while ok != 0 {
            let end = entry
                .szExeFile
                .iter()
                .position(|c| *c == 0)
                .unwrap_or(entry.szExeFile.len());
            let image = String::from_utf16_lossy(&entry.szExeFile[..end]);
            let pid = entry.th32ProcessID;
            if image.eq_ignore_ascii_case(&name) {
                launchers.insert(pid);
            } else if Some(pid) == owner && image.eq_ignore_ascii_case("node.exe") {
                tree.insert(pid);
            } else {
                parents.push((pid, entry.th32ParentProcessID));
            }
            ok = Process32NextW(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
    }
    let count = launchers.len();
    let ram = working_set(std::process::id()).unwrap_or_default();
    if !super::active() {
        return Ok((ram, count, String::new()));
    }
    let hubs = tree.clone();
    loop {
        let before = tree.len();
        for &(pid, parent) in &parents {
            if tree.contains(&parent) {
                tree.insert(pid);
            }
        }
        if before == tree.len() {
            break;
        }
    }
    tree.retain(|pid| !hubs.contains(pid));
    let mut total = 0;
    let mut missing = false;
    let mut group = |ids: &HashSet<u32>| {
        let mut sum = 0;
        for &pid in ids {
            if let Some(ws) = working_set(pid) {
                sum += ws
            } else {
                missing = true
            }
        }
        total += sum;
        format!("{:>6}{:>10.1} MiB", ids.len(), sum as f64 / 1048576.)
    };
    let a = group(&launchers);
    let b = group(&hubs);
    let c = group(&tree);
    let summary = format!(
        " {a}\n {b}\n {c}\n {:>6}{:>10.1} MiB{}",
        count + hubs.len() + tree.len(),
        total as f64 / 1048576.,
        if missing { "*" } else { "" }
    );
    Ok((ram, count, summary))
}

#[test]
fn finds_loopback_owner() {
    let socket = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    assert_eq!(
        listener(socket.local_addr().unwrap().port()),
        Some(std::process::id())
    );
    assert!(working_set(std::process::id()).unwrap() > 0);
}
