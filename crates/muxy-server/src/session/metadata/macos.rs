use libproc::net_info::VInfoStat;
use libproc::proc_pid::{self, PIDInfo, PidInfoFlavor};
use libproc::processes::{self, ProcFilter};
use muxy_protocol::ServerPath;

pub(super) fn foreground_member(group: u32) -> Option<(i32, String)> {
    let named = |pid| {
        let pid = i32::try_from(pid).ok()?;
        proc_pid::name(pid).ok().map(|name| (pid, name))
    };
    if let Some(leader) = named(group) {
        return Some(leader);
    }
    let mut members = processes::pids_by_type(ProcFilter::ByProgramGroup { pgrpid: group }).ok()?;
    members.sort_unstable();
    members.into_iter().find_map(named)
}

pub(super) fn process_directory(pid: i32) -> Option<ServerPath> {
    let info = proc_pid::pidinfo::<VnodePathInfo>(pid, 0).ok()?;
    let path = &info.current.path;
    let length = path.iter().position(|byte| *byte == 0)?;
    (path.first() == Some(&b'/')).then(|| ServerPath(path[..length].to_vec()))
}

#[repr(C)]
struct VnodeInfo {
    stat: VInfoStat,
    kind: i32,
    padding: i32,
    filesystem: [i32; 2],
}

#[repr(C)]
struct VnodePath {
    info: VnodeInfo,
    path: [u8; 1024],
}

#[repr(C)]
struct VnodePathInfo {
    current: VnodePath,
    root: VnodePath,
}

impl PIDInfo for VnodePathInfo {
    fn flavor() -> PidInfoFlavor {
        PidInfoFlavor::VNodePathInfo
    }
}

pub(super) fn agent_provider(group: u32) -> Option<muxy_protocol::AgentProvider> {
    let mut pids = processes::pids_by_type(ProcFilter::ByProgramGroup { pgrpid: group }).ok()?;
    pids.sort_unstable();
    pids.into_iter().take(128).find_map(|pid| {
        let pid = i32::try_from(pid).ok()?;
        let name = proc_pid::name(pid).ok()?;
        crate::detection::identify(&name, &process_arguments(pid))
    })
}

fn process_arguments(pid: i32) -> Vec<String> {
    let mut bytes = vec![0u8; 64 * 1024];
    process_memory(pid, &mut bytes)
        .and_then(split_memory)
        .map_or_default(|(args, _)| {
            args.into_iter()
                .take(64)
                .map(|arg| String::from_utf8_lossy(arg).into_owned())
                .collect()
        })
}

/// A process: its name, when it started, its arguments and its environment.
pub(crate) struct Process {
    pub(crate) name: String,
    pub(crate) started: std::time::SystemTime,
    pub(crate) args: Vec<String>,
    /// `NAME=value` entries split by NUL; empty when macOS hides it, as it
    /// does for its own programs (`/bin/zsh`, `/usr/bin/python3`).
    pub(crate) environment: Vec<u8>,
}

/// What the system lists of a process.
pub(crate) struct Listing {
    /// To the microsecond.
    pub(crate) started: String,
    pub(crate) parent: u32,
    pub(crate) group: u32,
}

/// `None` when the process ended, also while nobody has reaped it, or can't
/// be read.
pub(crate) fn process_listing(pid: u32) -> Option<Listing> {
    use libproc::bsd_info::BSDInfo;
    const ZOMBIE: u32 = 5; // SZOMB
    let info = proc_pid::pidinfo::<BSDInfo>(i32::try_from(pid).ok()?, 0).ok()?;
    (info.pbi_status != ZOMBIE && info.pbi_start_tvsec > 0).then(|| Listing {
        started: format!("{}.{:06}", info.pbi_start_tvsec, info.pbi_start_tvusec),
        parent: info.pbi_ppid,
        group: info.pbi_pgid,
    })
}

/// The PIDs of this user's processes.
pub(crate) fn process_ids() -> Vec<u32> {
    let uid = rustix::process::getuid().as_raw();
    processes::pids_by_type(ProcFilter::ByUID { uid }).unwrap_or_default()
}

/// This user's processes, those that can be read.
pub(crate) fn processes() -> impl Iterator<Item = Process> {
    use libproc::bsd_info::BSDInfo;
    // As much as a process can be started with (`kern.argmax`).
    let mut bytes = vec![0u8; 1024 * 1024];
    process_ids().into_iter().filter_map(move |pid| {
        let pid = i32::try_from(pid).ok()?;
        let info = proc_pid::pidinfo::<BSDInfo>(pid, 0).ok()?;
        let (args, environment) = split_memory(process_memory(pid, &mut bytes)?)?;
        Some(Process {
            name: proc_pid::name(pid).ok()?,
            started: std::time::UNIX_EPOCH
                + std::time::Duration::from_secs(info.pbi_start_tvsec)
                + std::time::Duration::from_micros(info.pbi_start_tvusec),
            args: args
                .into_iter()
                .map(|arg| String::from_utf8_lossy(arg).into_owned())
                .collect(),
            environment: environment.to_vec(),
        })
    })
}

/// The arguments and the environment in what `KERN_PROCARGS2` gives: the
/// number of arguments, the executable's path, NULs, the arguments, the
/// environment.
fn split_memory(bytes: &[u8]) -> Option<(Vec<&[u8]>, &[u8])> {
    let (count, rest) = bytes.split_first_chunk::<4>()?;
    let count = usize::try_from(i32::from_ne_bytes(*count)).ok()?;
    let rest = &rest[rest.iter().position(|byte| *byte == 0)?..];
    let mut rest = &rest[rest.iter().position(|byte| *byte != 0)?..];
    let mut args = Vec::new();
    while args.len() < count {
        let Some(end) = rest.iter().position(|byte| *byte == 0) else {
            // Cut off: there is no environment to tell apart.
            args.push(rest);
            return Some((args, &[]));
        };
        args.push(&rest[..end]);
        rest = &rest[end + 1..];
    }
    Some((args, rest))
}

/// What the process was started with, read into `bytes`.
#[allow(
    unsafe_code,
    reason = "Darwin exposes process arguments only through sysctl"
)]
fn process_memory(pid: i32, bytes: &mut [u8]) -> Option<&[u8]> {
    unsafe extern "C" {
        fn sysctl(
            name: *mut std::ffi::c_int,
            namelen: u32,
            oldp: *mut std::ffi::c_void,
            oldlenp: *mut usize,
            newp: *mut std::ffi::c_void,
            newlen: usize,
        ) -> std::ffi::c_int;
    }
    let mut mib = [1, 49, pid]; // CTL_KERN, KERN_PROCARGS2
    let mut length = bytes.len();
    // SAFETY: all pointers reference initialized, writable buffers of the supplied lengths.
    let result = unsafe {
        sysctl(
            mib.as_mut_ptr(),
            3,
            bytes.as_mut_ptr().cast(),
            &raw mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    (result == 0).then(|| bytes.get(..length)).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vnode_layout_matches_the_darwin_abi() {
        assert_eq!(size_of::<VnodePathInfo>(), 2352);
        assert_eq!(std::mem::offset_of!(VnodePath, path), 152);
    }
    #[test]
    fn a_process_is_split_into_its_arguments_and_environment() {
        let mut bytes = 3i32.to_ne_bytes().to_vec();
        bytes.extend(b"/x/claude\0\0\0\0claude\0\0--resume\0HOME=/a\0B=c d\0\0ptr=1\0");
        let (args, environment) = split_memory(&bytes).unwrap_or_default();
        assert_eq!(args, [&b"claude"[..], b"", b"--resume"]);
        assert_eq!(environment, b"HOME=/a\0B=c d\0\0ptr=1\0");
        assert!(split_memory(&bytes[..3]).is_none());
        assert_eq!(
            split_memory(&bytes[..22]).map(|(_, rest)| rest),
            Some(&[][..])
        );
    }
}
