//! PID and creation identity prevent an orphan task surviving PID reuse.
pub fn stamp(pid: u32) -> Option<String> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let started = proc_start(&stat)?;
        let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
        Some(format!("{}:{}", boot.trim(), started))
    }
    #[cfg(target_os = "macos")]
    {
        let output = std::process::Command::new("/bin/ps")
            .args(["-p", &pid.to_string(), "-o", "state=,lstart="])
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .output()
            .ok()?;
        let text = String::from_utf8(output.stdout).ok()?;
        if !output.status.success() {
            return None;
        }
        ps_start(&text).map(str::to_owned)
    }
    #[cfg(target_os = "windows")]
    {
        use std::ffi::c_void;
        #[repr(C)]
        struct FileTime {
            low: u32,
            high: u32,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
            fn GetProcessTimes(
                handle: *mut c_void,
                created: *mut FileTime,
                exited: *mut FileTime,
                kernel: *mut FileTime,
                user: *mut FileTime,
            ) -> i32;
            fn GetExitCodeProcess(handle: *mut c_void, code: *mut u32) -> i32;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }
        unsafe {
            let handle = OpenProcess(0x1000, 0, pid);
            if handle.is_null() {
                return None;
            }
            let mut code = 0;
            let mut created = FileTime { low: 0, high: 0 };
            let mut exited = FileTime { low: 0, high: 0 };
            let mut kernel = FileTime { low: 0, high: 0 };
            let mut user = FileTime { low: 0, high: 0 };
            let alive = GetExitCodeProcess(handle, &mut code) != 0 && code == 259;
            let ok =
                GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) != 0;
            CloseHandle(handle);
            (alive && ok).then(|| format!("{:08x}{:08x}", created.high, created.low))
        }
    }
    #[cfg(not(any(
        target_os = "android",
        target_os = "linux",
        target_os = "macos",
        target_os = "windows"
    )))]
    {
        let _ = pid;
        None
    }
}

#[cfg(any(test, target_os = "linux", target_os = "android"))]
fn proc_start(stat: &str) -> Option<&str> {
    let mut fields = stat.get(stat.rfind(')')? + 2..)?.split_whitespace();
    match fields.next()? {
        "Z" | "X" => None,
        _ => fields.nth(18),
    }
}

#[cfg(any(test, target_os = "macos"))]
fn ps_start(text: &str) -> Option<&str> {
    let (state, started) = text.trim().split_once(char::is_whitespace)?;
    (!state.starts_with('Z') && !started.trim().is_empty()).then(|| started.trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn truncated_and_zombie_processes_have_no_stamp() {
        assert_eq!(proc_start("42 (name)"), None);
        for state in ["S", "Z", "X"] {
            let stat = format!("42 (a)b) {state} {} 123", "0 ".repeat(18));
            assert_eq!(proc_start(&stat), (state == "S").then_some("123"));
        }
        assert_eq!(ps_start("Z+ Thu Dec 10"), None);
        assert_eq!(ps_start("S+   Thu Dec 10"), Some("Thu Dec 10"));
    }
}
