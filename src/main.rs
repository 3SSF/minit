use std::ffi::CString;
use std::ptr;
use std::io::{Error, Write};
use std::fs::{self, File, OpenOptions};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::os::unix::fs::OpenOptionsExt;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct ServiceTable {
    name: String,
    short_name: String,
    groups: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct RunTable {
    exec: String,
    args: Vec<String>,
    restart: String,
    restart_delay: u32,
}

#[derive(Debug, Deserialize)]
struct DependenciesTable {
    services: Vec<String>,
    service_groups: Vec<String>,
    service_conflicts: Vec<String>,
    service_group_conflicts: Vec<String>,
    service_warnings: Vec<String>,
    service_group_warnings: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct ProcessTable {
    stdin: String,
    stdout: String,
    stderr: String,
    tty: Option<String>,
    session: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct Service {
    service: ServiceTable,
    run: RunTable,
    dependencies: DependenciesTable,
    process: ProcessTable,
}

#[derive(Debug)]
struct FstabEntry {
    source: String,
    target: String,
    fstype: String,
    options: Vec<String>,
    dump: i32,
    pass: i32,
}

static KMSG: OnceLock<Mutex<File>> = OnceLock::new();

const KERN_ERR: &str = "<3>";
const KERN_INFO: &str = "<5>";

fn init_logging() {
    if let Ok(file) = File::options().write(true).open("/dev/kmsg") {
        let _ = KMSG.set(Mutex::new(file));
    }
}

fn klog(level: &str, message: &str) {
    if let Some(mutex) = KMSG.get() {
        if let Ok(mut file) = mutex.lock() {
            let _ = writeln!(file, "{}minit: {}", level, message);
            return;
        }
    }
    eprintln!("minit: {}", message);
}

fn mount(
    source: &str,
    target: &str,
    fstype: &str,
    flags: libc::c_ulong,
    data: Option<&str>,
) {
    let _ = fs::create_dir_all(target);

    let source_c = CString::new(source).unwrap();
    let target_c = CString::new(target).unwrap();
    let fstype_c = CString::new(fstype).unwrap();

    let data_c = data.map(|d| CString::new(d).unwrap());
    let data_ptr = data_c
        .as_ref()
        .map(|d| d.as_ptr() as *const libc::c_void)
        .unwrap_or(ptr::null());

    let result = unsafe {
        libc::mount(
            source_c.as_ptr(),
            target_c.as_ptr(),
            fstype_c.as_ptr(),
            flags,
            data_ptr,
        )
    };

    if result != 0 {
        eprintln!("mount error {}: {}", target, Error::last_os_error());
    } else {
        klog(KERN_INFO, &format!("Mounted {}", target));
    }
}

fn parse_fstab() -> Vec<FstabEntry> {
    let mut entries = Vec::new();
    let content = match fs::read_to_string("/etc/fstab") {
        Ok(c) => c,
        Err(_) => return entries,
    };

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 6 {
            continue;
        }

        entries.push(FstabEntry {
            source: parts[0].to_string(),
            target: parts[1].to_string(),
            fstype: parts[2].to_string(),
            options: parts[3].split(',').map(|s| s.to_string()).collect(),
            dump: parts[4].parse().unwrap_or(0),
            pass: parts[5].parse().unwrap_or(0),
        });
    }

    entries
}

fn init() {
    println!("Minit ALPHA");

    mount("proc", "/proc", "proc", 0, None);
    mount("sys", "/sys", "sysfs", 0, None);
    mount("dev", "/dev", "devtmpfs", 0, None);

    mount("tmpfs", "/run", "tmpfs", 0, Some("mode=0755,size=32M"));
    mount("tmpfs", "/tmp", "tmpfs", 0, Some("mode=1777,size=128M"));

    mount("devpts", "/dev/pts", "devpts", 0, Some("mode=0620"));
    mount("tmpfs", "/dev/shm", "tmpfs", 0, Some("mode=1777,size=64M"));

    let _ = fs::create_dir_all("/var");
    let _ = fs::remove_file("/var/run");
    let _ = fs::remove_dir_all("/var/run");
    let _ = std::os::unix::fs::symlink("/run", "/var/run");

    unsafe {
        libc::prctl(libc::PR_SET_NAME, "minit\0".as_ptr() as usize);
    }
}

fn build_stdio(mode: &str, tty: Option<&str>) -> Stdio {
    match mode {
        "null" => Stdio::null(),
        "inherit" => Stdio::inherit(),

        "tty" => {
            let path = tty.unwrap_or("/dev/console");
            match OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NOCTTY)
                .open(path)
            {
                Ok(f) => Stdio::from(f),
                Err(_) => Stdio::null(),
            }
        }

        _ => Stdio::null(),
    }
}

fn sort_and_run_services(service_path_vec: Vec<PathBuf>) {
    let mut services = Vec::new();

    for path in service_path_vec {
        if let Ok(c) = fs::read_to_string(&path) {
            if let Ok(s) = toml::from_str::<Service>(&c) {
                services.push(s);
            }
        }
    }

    services.sort_by(|a, b| a.service.name.cmp(&b.service.name));

    let mut running = Vec::new();

    while running.len() != services.len() {
        for service in &services {
            if running.contains(&service.service.name) {
                continue;
            }

            if !service
                .dependencies
                .services
                .iter()
                .all(|d| running.contains(d))
            {
                continue;
            }

            let tty = service.process.tty.clone();

            let mut cmd = Command::new(&service.run.exec);
            cmd.args(&service.run.args);

            cmd.stdin(build_stdio(&service.process.stdin, tty.as_deref()));
            cmd.stdout(build_stdio(&service.process.stdout, tty.as_deref()));
            cmd.stderr(build_stdio(&service.process.stderr, tty.as_deref()));

            if service.process.session.unwrap_or(false) {
                unsafe {
                    cmd.pre_exec(|| {
                        if libc::setsid() < 0 {
                            return Err(Error::last_os_error());
                        }
                        Ok(())
                    });
                }
            }

            match cmd.spawn() {
                Ok(child) => {
                    println!("started {} pid {}", service.service.short_name, child.id());
                    running.push(service.service.name.clone());
                }
                Err(e) => {
                    eprintln!("failed {}: {}", service.service.short_name, e);
                }
            }
        }
    }
}

fn run_services() {
    let mut paths = Vec::new();

    if let Ok(dir) = fs::read_dir("/etc/minit.d/services/") {
        for e in dir.flatten() {
            paths.push(e.path());
        }
    }

    sort_and_run_services(paths);
}

fn main() {
    init_logging();
    init();
    run_services();

    loop {
        let mut status = 0;
        unsafe {
            let pid = libc::waitpid(-1, &mut status, 0);
            if pid > 0 {
                klog(KERN_INFO, &format!("reaped {}", pid));
            }
        }
    }
}
