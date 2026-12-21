use std::collections::VecDeque;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::{Condvar, Mutex};
use std::thread;

const BRANCH_MID: &[u8] = "├── ".as_bytes();
const BRANCH_END: &[u8] = "└── ".as_bytes();
const INDENT_PIPE: &[u8] = "│   ".as_bytes();
const INDENT_SPACE: &[u8] = "    ".as_bytes();
const ACCESS_DENIED: &[u8] = b"[Access Denied]\n";
const MAX_DEPTH_MSG: &[u8] = b"[Max Depth Reached]\n";

const OUTPUT_BUF_SIZE: usize = 256 * 1024;
const GETDENTS_BUF_SIZE: usize = 32 * 1024;
const SINGLE_THREAD_BUDGET: usize = 12;
const MAX_WORKERS: usize = 32;
const MAX_DEPTH: usize = 256;

const CHILD_NONE: u32 = u32::MAX;
const CHILD_MAX_DEPTH: u32 = u32::MAX - 1;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum EntryKind {
    Other = 0,
    Dir = 1,
    Symlink = 2,
}

#[derive(Clone, Copy)]
struct NodeEntry {
    name_start: u32,
    name_end: u32,
    link_start: u32,
    link_end: u32,
    child_id: u32,
    kind: EntryKind,
}

struct DirData {
    names: Vec<u8>,
    links: Vec<u8>,
    entries: Vec<NodeEntry>,
}

enum DirNode {
    Pending,
    Denied,
    Loaded(DirData),
}

struct DirTask {
    dir_id: usize,
    path: PathBuf,
    depth: usize,
}

struct Config {
    root: PathBuf,
    hide_hidden: bool,
    copy: bool,
}

struct WorkerScratch {
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
    raw_buf: Vec<u8>,
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
    c_path: Vec<u8>,
}

impl WorkerScratch {
    fn new() -> Self {
        Self {
            #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
            raw_buf: vec![0u8; GETDENTS_BUF_SIZE],
            #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
            c_path: Vec::with_capacity(512),
        }
    }
}

#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
mod linux_dir {
    use super::*;

    #[cfg(target_arch = "x86_64")]
    const SYS_GETDENTS64: isize = 217;
    #[cfg(target_arch = "aarch64")]
    const SYS_GETDENTS64: isize = 61;

    #[cfg(target_arch = "x86_64")]
    const O_DIRECTORY: i32 = 0o200000;
    #[cfg(target_arch = "aarch64")]
    const O_DIRECTORY: i32 = 0o40000;

    const O_RDONLY: i32 = 0;
    const O_CLOEXEC: i32 = 0o2000000;

    const DT_UNKNOWN: u8 = 0;
    const DT_DIR: u8 = 4;
    const DT_LNK: u8 = 10;

    use std::ffi::c_char;

    unsafe extern "C" {
        fn open(path: *const c_char, flags: i32, ...) -> i32;
        fn close(fd: i32) -> i32;
        fn syscall(number: isize, ...) -> isize;
    }

    struct FdGuard(i32);

    impl Drop for FdGuard {
        #[inline]
        fn drop(&mut self) {
            unsafe {
                close(self.0);
            }
        }
    }

    pub fn scan_dir(
        dir_path: &mut PathBuf,
        hide_hidden: bool,
        scratch: &mut WorkerScratch,
    ) -> io::Result<DirData> {
        scratch.c_path.clear();
        scratch.c_path.extend_from_slice(dir_path.as_os_str().as_bytes());
        scratch.c_path.push(0);

        let raw_fd =
            unsafe { open(scratch.c_path.as_ptr().cast(), O_RDONLY | O_DIRECTORY | O_CLOEXEC) };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = FdGuard(raw_fd);

        let mut names = Vec::with_capacity(1024);
        let mut links = Vec::new();
        let mut entries = Vec::with_capacity(32);

        loop {
            let nread = unsafe {
                syscall(
                    SYS_GETDENTS64,
                    fd.0,
                    scratch.raw_buf.as_mut_ptr(),
                    scratch.raw_buf.len(),
                )
            };
            if nread < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if nread == 0 {
                break;
            }

            let limit = nread as usize;
            let buf = &scratch.raw_buf[..limit];
            let mut offset = 0usize;

            while offset + 19 <= limit {
                let reclen = u16::from_ne_bytes([buf[offset + 16], buf[offset + 17]]) as usize;
                if reclen < 20 || offset + reclen > limit {
                    break;
                }
                let d_type = buf[offset + 18];
                let name_pos = offset + 19;
                let rec_end = offset + reclen;
                offset = rec_end;

                let Some(nul_rel) = buf[name_pos..rec_end].iter().position(|&b| b == 0) else {
                    continue;
                };
                let name = &buf[name_pos..name_pos + nul_rel];
                if name.is_empty() || name == b"." || name == b".." {
                    continue;
                }
                if hide_hidden && name[0] == b'.' {
                    continue;
                }

                let kind = match d_type {
                    DT_DIR => EntryKind::Dir,
                    DT_LNK => EntryKind::Symlink,
                    DT_UNKNOWN => {
                        dir_path.push(OsStr::from_bytes(name));
                        let k = match fs::symlink_metadata(&*dir_path) {
                            Ok(m) if m.file_type().is_symlink() => EntryKind::Symlink,
                            Ok(m) if m.file_type().is_dir() => EntryKind::Dir,
                            _ => EntryKind::Other,
                        };
                        dir_path.pop();
                        k
                    }
                    _ => EntryKind::Other,
                };

                let Ok(name_start) = u32::try_from(names.len()) else {
                    return Err(io::Error::new(ErrorKind::Other, "directory too large"));
                };
                names.extend_from_slice(name);
                let Ok(name_end) = u32::try_from(names.len()) else {
                    return Err(io::Error::new(ErrorKind::Other, "directory too large"));
                };

                let (link_start, link_end) = if kind == EntryKind::Symlink {
                    dir_path.push(OsStr::from_bytes(name));
                    let range = match fs::read_link(&*dir_path) {
                        Ok(target) => {
                            let s = links.len() as u32;
                            links.extend_from_slice(target.as_os_str().as_bytes());
                            let e = links.len() as u32;
                            (s, e)
                        }
                        Err(_) => (0, 0),
                    };
                    dir_path.pop();
                    range
                } else {
                    (0, 0)
                };

                entries.push(NodeEntry {
                    name_start,
                    name_end,
                    link_start,
                    link_end,
                    child_id: CHILD_NONE,
                    kind,
                });
            }
        }

        entries.sort_unstable_by(|a, b| {
            names[a.name_start as usize..a.name_end as usize]
                .cmp(&names[b.name_start as usize..b.name_end as usize])
        });

        Ok(DirData {
            names,
            links,
            entries,
        })
    }
}

#[cfg(not(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))))]
fn scan_dir_std(
    dir_path: &mut PathBuf,
    hide_hidden: bool,
    _scratch: &mut WorkerScratch,
) -> io::Result<DirData> {
    let mut names = Vec::with_capacity(1024);
    let mut links = Vec::new();
    let mut entries = Vec::with_capacity(32);

    for entry in fs::read_dir(&*dir_path)?.flatten() {
        let file_name = entry.file_name();
        let name = file_name.as_bytes();
        if hide_hidden && name.first() == Some(&b'.') {
            continue;
        }

        let kind = match entry.file_type() {
            Ok(ft) if ft.is_symlink() => EntryKind::Symlink,
            Ok(ft) if ft.is_dir() => EntryKind::Dir,
            _ => EntryKind::Other,
        };

        let Ok(name_start) = u32::try_from(names.len()) else {
            return Err(io::Error::new(ErrorKind::Other, "directory too large"));
        };
        names.extend_from_slice(name);
        let Ok(name_end) = u32::try_from(names.len()) else {
            return Err(io::Error::new(ErrorKind::Other, "directory too large"));
        };

        let (link_start, link_end) = if kind == EntryKind::Symlink {
            dir_path.push(OsStr::from_bytes(name));
            let range = match fs::read_link(&*dir_path) {
                Ok(target) => {
                    let s = links.len() as u32;
                    links.extend_from_slice(target.as_os_str().as_bytes());
                    let e = links.len() as u32;
                    (s, e)
                }
                Err(_) => (0, 0),
            };
            dir_path.pop();
            range
        } else {
            (0, 0)
        };

        entries.push(NodeEntry {
            name_start,
            name_end,
            link_start,
            link_end,
            child_id: CHILD_NONE,
            kind,
        });
    }

    entries.sort_unstable_by(|a, b| {
        names[a.name_start as usize..a.name_end as usize]
            .cmp(&names[b.name_start as usize..b.name_end as usize])
    });

    Ok(DirData {
        names,
        links,
        entries,
    })
}

#[inline]
fn scan_dir(
    dir_path: &mut PathBuf,
    hide_hidden: bool,
    scratch: &mut WorkerScratch,
) -> io::Result<DirData> {
    #[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        linux_dir::scan_dir(dir_path, hide_hidden, scratch)
    }
    #[cfg(not(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))))]
    {
        scan_dir_std(dir_path, hide_hidden, scratch)
    }
}

struct SharedState {
    nodes: Vec<DirNode>,
    queue: VecDeque<DirTask>,
    active: usize,
    done: bool,
}

fn spawn_child_tasks(
    nodes: &mut Vec<DirNode>,
    queue: &mut VecDeque<DirTask>,
    parent_path: &Path,
    depth: usize,
    data: &mut DirData,
) -> usize {
    let mut pushed = 0usize;
    let next_depth = depth + 1;

    for entry in &mut data.entries {
        if entry.kind != EntryKind::Dir {
            continue;
        }
        if next_depth >= MAX_DEPTH {
            entry.child_id = CHILD_MAX_DEPTH;
            continue;
        }
        let Ok(child_id) = u32::try_from(nodes.len()) else {
            entry.child_id = CHILD_MAX_DEPTH;
            continue;
        };
        let name = &data.names[entry.name_start as usize..entry.name_end as usize];
        let mut child_path = PathBuf::with_capacity(parent_path.as_os_str().len() + 1 + name.len());
        child_path.push(parent_path);
        child_path.push(OsStr::from_bytes(name));

        nodes.push(DirNode::Pending);
        queue.push_back(DirTask {
            dir_id: child_id as usize,
            path: child_path,
            depth: next_depth,
        });
        entry.child_id = child_id;
        pushed += 1;
    }

    pushed
}

fn build_tree_nodes(cfg: &Config) -> io::Result<Vec<DirNode>> {
    let mut scratch = WorkerScratch::new();
    let mut root_path = cfg.root.clone();
    let mut root_data = scan_dir(&mut root_path, cfg.hide_hidden, &mut scratch)?;

    let mut nodes = Vec::with_capacity(64);
    nodes.push(DirNode::Pending);
    let mut queue = VecDeque::with_capacity(64);

    spawn_child_tasks(&mut nodes, &mut queue, &cfg.root, 0, &mut root_data);
    nodes[0] = DirNode::Loaded(root_data);

    let mut processed = 1usize;
    while queue.len() < 2 && processed < SINGLE_THREAD_BUDGET {
        let Some(mut task) = queue.pop_front() else {
            return Ok(nodes);
        };
        processed += 1;
        match scan_dir(&mut task.path, cfg.hide_hidden, &mut scratch) {
            Ok(mut data) => {
                spawn_child_tasks(&mut nodes, &mut queue, &task.path, task.depth, &mut data);
                nodes[task.dir_id] = DirNode::Loaded(data);
            }
            Err(_) => {
                nodes[task.dir_id] = DirNode::Denied;
            }
        }
    }

    if queue.is_empty() {
        return Ok(nodes);
    }

    let worker_count = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(MAX_WORKERS);

    if worker_count <= 1 {
        while let Some(mut task) = queue.pop_front() {
            match scan_dir(&mut task.path, cfg.hide_hidden, &mut scratch) {
                Ok(mut data) => {
                    spawn_child_tasks(&mut nodes, &mut queue, &task.path, task.depth, &mut data);
                    nodes[task.dir_id] = DirNode::Loaded(data);
                }
                Err(_) => {
                    nodes[task.dir_id] = DirNode::Denied;
                }
            }
        }
        return Ok(nodes);
    }

    let shared = Mutex::new(SharedState {
        nodes,
        queue,
        active: 0,
        done: false,
    });
    let cvar = Condvar::new();
    let hide_hidden = cfg.hide_hidden;

    thread::scope(|scope| {
        for _ in 0..worker_count {
            let shared_ref = &shared;
            let cvar_ref = &cvar;
            scope.spawn(move || {
                let mut scratch = WorkerScratch::new();
                loop {
                    let mut task = {
                        let mut guard = shared_ref.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if let Some(t) = guard.queue.pop_back() {
                                guard.active += 1;
                                break t;
                            }
                            if guard.done {
                                return;
                            }
                            if guard.active == 0 {
                                guard.done = true;
                                cvar_ref.notify_all();
                                return;
                            }
                            guard = cvar_ref.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                    };

                    let scan_res = scan_dir(&mut task.path, hide_hidden, &mut scratch);

                    let mut guard = shared_ref.lock().unwrap_or_else(|e| e.into_inner());
                    match scan_res {
                        Ok(mut data) => {
                            let SharedState { nodes, queue, .. } = &mut *guard;
                            let pushed =
                                spawn_child_tasks(nodes, queue, &task.path, task.depth, &mut data);
                            nodes[task.dir_id] = DirNode::Loaded(data);
                            guard.active -= 1;
                            if pushed == 1 {
                                cvar_ref.notify_one();
                            } else if pushed > 1 {
                                cvar_ref.notify_all();
                            }
                        }
                        Err(_) => {
                            guard.nodes[task.dir_id] = DirNode::Denied;
                            guard.active -= 1;
                        }
                    }

                    if guard.queue.is_empty() && guard.active == 0 {
                        guard.done = true;
                        cvar_ref.notify_all();
                        return;
                    }
                }
            });
        }
    });

    Ok(shared.into_inner().unwrap_or_else(|e| e.into_inner()).nodes)
}

enum OutWriter<'a> {
    Stream {
        buf: Vec<u8>,
        stdout: io::StdoutLock<'a>,
    },
    Collect(Vec<u8>),
}

impl<'a> OutWriter<'a> {
    #[inline]
    fn push_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self {
            OutWriter::Stream { buf, stdout } => {
                if buf.len() + bytes.len() > OUTPUT_BUF_SIZE && !buf.is_empty() {
                    stdout.write_all(buf)?;
                    buf.clear();
                }
                if bytes.len() >= OUTPUT_BUF_SIZE {
                    stdout.write_all(bytes)
                } else {
                    buf.extend_from_slice(bytes);
                    Ok(())
                }
            }
            OutWriter::Collect(vec) => {
                vec.extend_from_slice(bytes);
                Ok(())
            }
        }
    }

    #[inline]
    fn push_os_bytes(&mut self, bytes: &[u8]) -> io::Result<()> {
        match std::str::from_utf8(bytes) {
            Ok(s) => self.push_bytes(s.as_bytes()),
            Err(_) => {
                let lossy = String::from_utf8_lossy(bytes);
                self.push_bytes(lossy.as_bytes())
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            OutWriter::Stream { buf, stdout } => {
                if !buf.is_empty() {
                    stdout.write_all(buf)?;
                    buf.clear();
                }
                stdout.flush()
            }
            OutWriter::Collect(_) => Ok(()),
        }
    }
}

fn emit_dir(
    nodes: &[DirNode],
    dir_id: usize,
    prefix: &mut Vec<u8>,
    out: &mut OutWriter<'_>,
) -> io::Result<()> {
    let data = match &nodes[dir_id] {
        DirNode::Loaded(d) => d,
        DirNode::Denied | DirNode::Pending => {
            out.push_bytes(prefix)?;
            out.push_bytes(BRANCH_END)?;
            out.push_bytes(ACCESS_DENIED)?;
            return Ok(());
        }
    };

    let count = data.entries.len();
    for (idx, entry) in data.entries.iter().enumerate() {
        let is_last = idx + 1 == count;
        let branch = if is_last { BRANCH_END } else { BRANCH_MID };
        let name = &data.names[entry.name_start as usize..entry.name_end as usize];

        out.push_bytes(prefix)?;
        out.push_bytes(branch)?;
        out.push_os_bytes(name)?;

        match entry.kind {
            EntryKind::Symlink => {
                if entry.link_end > entry.link_start {
                    let target = &data.links[entry.link_start as usize..entry.link_end as usize];
                    out.push_bytes(b" -> ")?;
                    out.push_os_bytes(target)?;
                }
                out.push_bytes(b"\n")?;
            }
            EntryKind::Dir => {
                out.push_bytes(b"\n")?;
                let old_len = prefix.len();
                prefix.extend_from_slice(if is_last { INDENT_SPACE } else { INDENT_PIPE });

                if entry.child_id == CHILD_MAX_DEPTH {
                    out.push_bytes(prefix)?;
                    out.push_bytes(BRANCH_END)?;
                    out.push_bytes(MAX_DEPTH_MSG)?;
                } else if entry.child_id != CHILD_NONE {
                    emit_dir(nodes, entry.child_id as usize, prefix, out)?;
                }

                prefix.truncate(old_len);
            }
            EntryKind::Other => {
                out.push_bytes(b"\n")?;
            }
        }
    }

    Ok(())
}

fn try_clipboard_cmd(cmd: &str, args: &[&str], bytes: &[u8]) -> Result<(), Option<String>> {
    let mut child = match Command::new(cmd)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(err) if err.kind() == ErrorKind::NotFound => return Err(None),
        Err(err) => return Err(Some(format!("{cmd}: {err}"))),
    };

    if let Some(mut stdin) = child.stdin.take()
        && let Err(err) = stdin.write_all(bytes)
    {
        let _ = child.wait();
        return Err(Some(format!("{cmd}: {err}")));
    }

    match child.wait() {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(Some(format!("{cmd} exited with {status}"))),
        Err(err) => Err(Some(format!("{cmd}: {err}"))),
    }
}

fn copy_to_clipboard(bytes: &[u8]) -> Result<(), String> {
    let mut candidates: Vec<(&str, &[&str])> = Vec::with_capacity(2);
    if env::var_os("WAYLAND_DISPLAY").is_some() {
        candidates.push(("wl-copy", &[]));
        if env::var_os("DISPLAY").is_some() {
            candidates.push(("xclip", &["-selection", "clipboard"]));
        }
    } else {
        if env::var_os("DISPLAY").is_some() {
            candidates.push(("xclip", &["-selection", "clipboard"]));
        }
        candidates.push(("wl-copy", &[]));
    }

    let mut last_err = None;
    for (cmd, args) in candidates {
        match try_clipboard_cmd(cmd, args, bytes) {
            Ok(()) => return Ok(()),
            Err(Some(msg)) => last_err = Some(msg),
            Err(None) => {}
        }
    }

    Err(last_err
        .unwrap_or_else(|| "no clipboard tool found (install wl-clipboard or xclip)".to_string()))
}

fn parse_args() -> Result<Option<Config>, String> {
    let mut hide_hidden = false;
    let mut copy = false;
    let mut target: Option<PathBuf> = None;

    for arg in env::args_os().skip(1) {
        let bytes = arg.as_bytes();
        match bytes {
            b"-h" => hide_hidden = true,
            b"-c" | b"--copy" => copy = true,
            b"--help" => {
                println!(
                    "Usage: ftr [OPTIONS] [PATH]\n\n\
                     Options:\n  \
                     -h          Hide hidden files and directories\n  \
                     -c, --copy  Copy tree output to clipboard\n  \
                     --help      Show this help message"
                );
                return Ok(None);
            }
            _ if bytes.starts_with(b"-") && bytes.len() > 1 => {
                return Err(format!("unknown option: {}", arg.to_string_lossy()));
            }
            _ => {
                if target.is_some() {
                    return Err("only one path argument is supported".to_string());
                }
                target = Some(PathBuf::from(arg));
            }
        }
    }

    let root = match target {
        Some(path) => path,
        None => env::current_dir().map_err(|err| format!("failed to get current directory: {err}"))?,
    };

    Ok(Some(Config {
        root,
        hide_hidden,
        copy,
    }))
}

fn main() -> ExitCode {
    let cfg = match parse_args() {
        Ok(Some(cfg)) => cfg,
        Ok(None) => return ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("ftr: {msg}");
            return ExitCode::FAILURE;
        }
    };

    let nodes = match build_tree_nodes(&cfg) {
        Ok(n) => n,
        Err(err) => {
            eprintln!("ftr: {err}");
            return ExitCode::FAILURE;
        }
    };

    let root_name = cfg
        .root
        .file_name()
        .map(|n| n.as_bytes())
        .unwrap_or_else(|| cfg.root.as_os_str().as_bytes());
    let mut prefix = Vec::with_capacity(256);

    let res = if cfg.copy {
        let mut out = OutWriter::Collect(Vec::with_capacity(OUTPUT_BUF_SIZE));
        let emit_res = out
            .push_os_bytes(root_name)
            .and_then(|()| out.push_bytes(b"\n"))
            .and_then(|()| emit_dir(&nodes, 0, &mut prefix, &mut out));
        match emit_res {
            Ok(()) => {
                let OutWriter::Collect(buf) = out else {
                    unreachable!();
                };
                let mut stdout = io::stdout().lock();
                match stdout.write_all(&buf).and_then(|()| stdout.flush()) {
                    Ok(()) => {}
                    Err(err) if err.kind() == ErrorKind::BrokenPipe => return ExitCode::SUCCESS,
                    Err(err) => {
                        eprintln!("ftr: {err}");
                        return ExitCode::FAILURE;
                    }
                }
                if let Err(msg) = copy_to_clipboard(&buf) {
                    eprintln!("ftr: clipboard failed: {msg}");
                    return ExitCode::FAILURE;
                }
                Ok(())
            }
            Err(err) => Err(err),
        }
    } else {
        let mut out = OutWriter::Stream {
            buf: Vec::with_capacity(OUTPUT_BUF_SIZE),
            stdout: io::stdout().lock(),
        };
        out.push_os_bytes(root_name)
            .and_then(|()| out.push_bytes(b"\n"))
            .and_then(|()| emit_dir(&nodes, 0, &mut prefix, &mut out))
            .and_then(|()| out.flush())
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) if err.kind() == ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("ftr: {err}");
            ExitCode::FAILURE
        }
    }
}
