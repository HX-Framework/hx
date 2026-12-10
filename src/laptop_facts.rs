//! What a laptop says about itself before it may hold a customer's code: its
//! name, its system and that system's version, and whether its disk is
//! encrypted. hx reads these at `hx git setup` and with each request for a
//! git password, and sends them as it reads them; the server decides from
//! them and keeps them with the Allow.
//!
//! Every read is local, needs no administrator rights and takes well under
//! 200 ms, since it runs at each Allow. `hx doctor laptop-facts` prints the
//! facts, how hx read the disk, and how long the read took.
//!
//! - macOS: the computer's name from System Configuration, the version and
//!   build from `kern.osproductversion` and `kern.osversion`, and FileVault
//!   from `fdesetup status`.
//! - Windows: the computer's name, the version and build from `RtlGetVersion`
//!   and the registry, the edition from the registry's EditionID, and BitLocker
//!   on the system drive from the BitLocker library (`FveGetStatusW` in
//!   fveapi.dll), which answers a standard user, or from the shell's
//!   `System.Volume.BitLockerProtection` when the library cannot answer.
//! - Linux: the pretty name or the host name, the kernel, the distribution and
//!   its release from `/etc/os-release`, and whether `/` and the home folder
//!   sit on LUKS all the way down to their disks, from `/proc/self/mountinfo`
//!   and `/sys`.
//!
//! `disk_encrypted` is None whenever hx cannot tell, never a guess: a read
//! that fails or takes longer than its limit, an answer hx does not know, or a
//! file system it cannot follow down to its disks.

use std::time::{Duration, Instant};

use crate::json::{obj, Json};
use crate::logger::say;

/// This laptop, as hx sends it with its key and with each request for a git
/// password.
pub struct LaptopFacts {
    pub name: String,
    pub os: &'static str, // "macos" | "windows" | "linux"
    pub version: String,
    pub build: Option<String>,
    pub edition: Option<String>, // Windows only: "Home" | "Pro" | "Enterprise" | "Education"
    pub distro: Option<String>,
    pub distro_version: Option<String>,
    pub disk_encrypted: Option<bool>, // None: hx cannot tell
    pub encryption: Option<String>,   // "FileVault" | "BitLocker" | "LUKS"
}

/// The longest the disk check may take. Past it, hx cannot tell.
const DISK_CHECK_LIMIT: Duration = Duration::from_secs(3);

/// This laptop's facts, read now.
#[allow(dead_code)] // `hx git setup` and `hx git-credential` call it.
pub fn read_laptop_facts() -> LaptopFacts {
    read().0
}

impl LaptopFacts {
    /// The JSON the server reads:
    /// `{ "name", "os", "version", "build", "edition", "distro", "distroVersion", "diskEncrypted", "encryption" }`.
    pub fn to_json(&self) -> String {
        self.json().stringify()
    }

    fn json(&self) -> Json {
        obj(vec![
            ("name", Json::str(&self.name)),
            ("os", Json::str(self.os)),
            ("version", Json::str(&self.version)),
            ("build", Json::opt_str(self.build.as_deref())),
            ("edition", Json::opt_str(self.edition.as_deref())),
            ("distro", Json::opt_str(self.distro.as_deref())),
            ("distroVersion", Json::opt_str(self.distro_version.as_deref())),
            ("diskEncrypted", self.disk_encrypted.map(Json::Bool).unwrap_or(Json::Null)),
            ("encryption", Json::opt_str(self.encryption.as_deref())),
        ])
    }
}

/// `hx doctor laptop-facts [--json]`: what hx reads about this laptop, how it
/// read the disk and how long the read took. Exit 0 when the disk is
/// encrypted, 1 when it is not or hx cannot tell.
pub fn cmd_doctor_laptop_facts(json_only: bool) -> i32 {
    let started = Instant::now();
    let (facts, how) = read();
    let took = started.elapsed();
    if json_only {
        // Exactly what hx sends.
        say(&facts.to_json());
    } else {
        say(&format!("This laptop, read in {} ms:", took.as_millis()));
        say(&facts.json().stringify_pretty());
        say(&format!("Disk: {}", how));
    }
    if facts.disk_encrypted == Some(true) {
        0
    } else {
        1
    }
}

/// The disk check's answer, and how hx came to it.
struct Disk {
    encrypted: Option<bool>,
    encryption: Option<&'static str>,
    how: String,
}

impl Disk {
    fn on(encryption: &'static str, how: String) -> Disk {
        Disk { encrypted: Some(true), encryption: Some(encryption), how }
    }

    fn off(how: String) -> Disk {
        Disk { encrypted: Some(false), encryption: None, how }
    }

    fn unknown(how: String) -> Disk {
        Disk { encrypted: None, encryption: None, how }
    }
}

/// What the system says about itself, besides its disk.
struct System {
    name: String,
    version: String,
    build: Option<String>,
    edition: Option<String>,
    distro: Option<String>,
    distro_version: Option<String>,
}

/// The facts, and how hx read the disk.
fn read() -> (LaptopFacts, String) {
    // The disk check runs beside the rest, within its limit: a command or a
    // system call that hangs costs DISK_CHECK_LIMIT once, and the answer is
    // that hx cannot tell.
    let (tx, rx) = std::sync::mpsc::channel();
    let started = std::thread::Builder::new()
        .name("hx-laptop-disk".to_string())
        .spawn(move || {
            let _ = tx.send(system::read_disk());
        })
        .is_ok();
    let sys = system::read_system();
    let disk = if started {
        match rx.recv_timeout(DISK_CHECK_LIMIT) {
            Ok(disk) => disk,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                Disk::unknown(format!("the disk check took longer than {} seconds", DISK_CHECK_LIMIT.as_secs()))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Disk::unknown("the disk check stopped before it answered".to_string()),
        }
    } else {
        system::read_disk()
    };
    let facts = LaptopFacts {
        name: sys.name,
        os: system::OS,
        version: sys.version,
        build: sys.build,
        edition: sys.edition,
        distro: sys.distro,
        distro_version: sys.distro_version,
        disk_encrypted: disk.encrypted,
        encryption: disk.encryption.map(str::to_string),
    };
    (facts, disk.how)
}

/// At most `max` characters of `text`, for a message.
#[cfg(any(target_os = "macos", test))]
fn clip(text: &str, max: usize) -> String {
    let text = text.trim();
    match text.char_indices().nth(max) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_string(),
    }
}

// ── macOS ───────────────────────────────────────────────────────────────────

#[cfg(target_os = "macos")]
mod system {
    use super::{filevault_from_status, run_with_limit, Disk, System};
    use std::ffi::{c_char, c_void, CStr, CString};
    use std::time::Duration;

    pub const OS: &str = "macos";

    /// `fdesetup status` answers in tens of milliseconds; this bounds a hang.
    const FDESETUP_LIMIT: Duration = Duration::from_millis(2500);

    pub fn read_system() -> System {
        System {
            name: computer_name().unwrap_or_else(crate::connect::os_hostname),
            version: sysctl_string("kern.osproductversion").unwrap_or_default(),
            build: sysctl_string("kern.osversion"),
            edition: None,
            distro: None,
            distro_version: None,
        }
    }

    pub fn read_disk() -> Disk {
        match run_with_limit("/usr/bin/fdesetup", &["status"], FDESETUP_LIMIT) {
            Ok((code, out)) => filevault_from_status(code, &out),
            Err(why) => Disk::unknown(format!("fdesetup status did not answer: {}", why)),
        }
    }

    /// A string sysctl, such as `kern.osproductversion` ("15.2").
    fn sysctl_string(name: &str) -> Option<String> {
        let name = CString::new(name).ok()?;
        let mut len: libc::size_t = 0;
        // SAFETY: a null buffer asks only for the value's length.
        let r = unsafe { libc::sysctlbyname(name.as_ptr(), std::ptr::null_mut(), &mut len, std::ptr::null_mut(), 0) };
        if r != 0 || len == 0 {
            return None;
        }
        let mut buf = vec![0u8; len];
        // SAFETY: buf holds len bytes, and sysctlbyname writes at most len.
        let r = unsafe { libc::sysctlbyname(name.as_ptr(), buf.as_mut_ptr() as *mut c_void, &mut len, std::ptr::null_mut(), 0) };
        if r != 0 {
            return None;
        }
        buf.truncate(len);
        let value = CStr::from_bytes_until_nul(&buf).ok()?.to_str().ok()?.trim().to_string();
        (!value.is_empty()).then_some(value)
    }

    #[link(name = "SystemConfiguration", kind = "framework")]
    extern "C" {
        fn SCDynamicStoreCopyComputerName(store: *const c_void, name_encoding: *mut u32) -> *const c_void;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFStringGetLength(string: *const c_void) -> isize;
        fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
        fn CFStringGetCString(string: *const c_void, buffer: *mut c_char, buffer_size: isize, encoding: u32) -> u8;
        fn CFRelease(cf: *const c_void);
    }

    const UTF8: u32 = 0x0800_0100;

    /// The name the person gave this Mac (System Settings › General › Sharing).
    fn computer_name() -> Option<String> {
        // SAFETY: a null store asks the system's store; the string it returns
        // is ours, and is released below.
        let name = unsafe { SCDynamicStoreCopyComputerName(std::ptr::null(), std::ptr::null_mut()) };
        if name.is_null() {
            return None;
        }
        // SAFETY: name is a live CFString until the CFRelease; buf holds size bytes.
        let text = unsafe {
            let size = CFStringGetMaximumSizeForEncoding(CFStringGetLength(name), UTF8).max(0) + 1;
            let mut buf = vec![0 as c_char; size as usize];
            let ok = CFStringGetCString(name, buf.as_mut_ptr(), size, UTF8) != 0;
            CFRelease(name);
            if !ok {
                return None;
            }
            CStr::from_ptr(buf.as_ptr()).to_string_lossy().trim().to_string()
        };
        (!text.is_empty()).then_some(text)
    }
}

/// FileVault from `fdesetup status`: "FileVault is On." or "FileVault is
/// Off.", with a line such as "Encryption in progress: Percent completed =
/// 42.1" while the disk is still being encrypted or decrypted. On is an
/// encrypted disk only when no such line follows and fdesetup ended well.
#[cfg(any(target_os = "macos", test))]
fn filevault_from_status(code: Option<i32>, out: &str) -> Disk {
    let lines: Vec<&str> = out.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let on = lines.iter().any(|l| l.starts_with("FileVault is On"));
    let off = lines.iter().any(|l| l.starts_with("FileVault is Off"));
    let converting = lines.iter().find(|l| {
        let l = l.to_ascii_lowercase();
        (l.starts_with("encryption") || l.starts_with("decryption")) && (l.contains("in progress") || l.contains("paused"))
    });
    match (on, off) {
        (true, false) => match converting {
            Some(line) => Disk::off(format!("FileVault is on, but the disk is not fully encrypted yet (fdesetup: \"{}\")", clip(line, 120))),
            None if code == Some(0) => Disk::on("FileVault", "fdesetup says FileVault is on".to_string()),
            None => Disk::unknown(format!(
                "fdesetup says FileVault is on, but ended with {}",
                code.map_or("no exit code".to_string(), |c| format!("code {}", c))
            )),
        },
        (false, true) => Disk::off(format!("fdesetup says \"{}\"", clip(lines.iter().find(|l| l.starts_with("FileVault is Off")).unwrap_or(&""), 120))),
        _ if out.trim().is_empty() => Disk::unknown("fdesetup status answered nothing".to_string()),
        _ => Disk::unknown(format!("fdesetup status answered neither on nor off: \"{}\"", clip(out, 160))),
    }
}

/// Run `program` with no input and return its exit code and output, or why
/// it did not answer within `limit`. A program still running at the limit is
/// killed.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn run_with_limit(program: &str, args: &[&str], limit: Duration) -> Result<(Option<i32>, String), String> {
    use std::io::Read;
    use std::process::{Command, Stdio};

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{} could not start: {}", program, e))?;
    let mut stdout = child.stdout.take().ok_or_else(|| format!("{} has no output", program))?;
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        out
    });
    let deadline = Instant::now() + limit;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(2)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{} took longer than {} ms", program, limit.as_millis()));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{} could not be waited for: {}", program, e));
            }
        }
    };
    let out = reader.join().map_err(|_| format!("{}'s output could not be read", program))?;
    Ok((status.code(), String::from_utf8_lossy(&out).into_owned()))
}

// ── Windows ─────────────────────────────────────────────────────────────────

#[cfg(windows)]
mod system {
    use super::{bitlocker_from_fve_flags, bitlocker_from_shell_value, windows_edition, windows_version, Disk, System};
    use std::ffi::c_void;

    pub const OS: &str = "windows";

    type Handle = *mut c_void;

    const CURRENT_VERSION: &str = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion";
    const RRF_RT_REG_SZ: u32 = 0x0000_0002;
    const RRF_RT_REG_DWORD: u32 = 0x0000_0010;
    const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
    const COMPUTER_NAME_PHYSICAL_DNS_HOSTNAME: i32 = 5;

    /// HKEY_LOCAL_MACHINE, the predefined handle `(HKEY)(LONG)0x80000002`.
    fn hklm() -> Handle {
        0x8000_0002u32 as i32 as isize as Handle
    }

    /// OSVERSIONINFOW.
    #[repr(C)]
    struct OsVersionInfo {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform: u32,
        service_pack: [u16; 128],
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryExW(name: *const u16, file: Handle, flags: u32) -> Handle;
        fn GetProcAddress(module: Handle, name: *const u8) -> *const c_void;
        fn GetComputerNameExW(kind: i32, buffer: *mut u16, size: *mut u32) -> i32;
        fn GetSystemWindowsDirectoryW(buffer: *mut u16, size: u32) -> u32;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn RegGetValueW(key: Handle, subkey: *const u16, value: *const u16, flags: u32, kind: *mut u32, data: *mut c_void, size: *mut u32) -> i32;
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn RtlGetVersion(info: *mut OsVersionInfo) -> i32;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn read_system() -> System {
        let mut info = OsVersionInfo { size: std::mem::size_of::<OsVersionInfo>() as u32, major: 0, minor: 0, build: 0, platform: 0, service_pack: [0; 128] };
        // SAFETY: info is an OSVERSIONINFOW whose size field is set.
        let kernel = (unsafe { RtlGetVersion(&mut info) } == 0 && info.major > 0).then_some((info.major, info.minor, info.build));
        let build = kernel.map(|k| k.2).filter(|b| *b > 0).or_else(|| reg_string("CurrentBuildNumber").and_then(|b| b.parse().ok()));
        let feature = reg_string("DisplayVersion").or_else(|| reg_string("ReleaseId"));
        let version = windows_version(
            kernel.map(|k| (k.0, k.1)),
            build,
            feature.as_deref(),
            reg_string("InstallationType").as_deref(),
            reg_string("ProductName").as_deref(),
        );
        let build = build.map(|b| match reg_dword("UBR") {
            Some(ubr) => format!("{}.{}", b, ubr),
            None => b.to_string(),
        });
        System {
            name: computer_name().unwrap_or_else(crate::connect::os_hostname),
            version,
            build,
            edition: reg_string("EditionID").and_then(|id| windows_edition(&id)).map(str::to_string),
            distro: None,
            distro_version: None,
        }
    }

    /// A string value of the CurrentVersion key.
    fn reg_string(name: &str) -> Option<String> {
        let key = wide(CURRENT_VERSION);
        let value = wide(name);
        let mut bytes: u32 = 0;
        // SAFETY: a null buffer asks for the value's size in bytes.
        let r = unsafe { RegGetValueW(hklm(), key.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), std::ptr::null_mut(), &mut bytes) };
        if r != 0 || bytes == 0 {
            return None;
        }
        let mut buf = vec![0u16; bytes as usize / 2 + 2];
        let mut bytes = (buf.len() * 2) as u32;
        // SAFETY: buf holds `bytes` bytes, and RegGetValueW writes at most that.
        let r = unsafe { RegGetValueW(hklm(), key.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr() as *mut c_void, &mut bytes) };
        if r != 0 {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let text = String::from_utf16_lossy(&buf[..end]).trim().to_string();
        (!text.is_empty()).then_some(text)
    }

    /// A DWORD value of the CurrentVersion key.
    fn reg_dword(name: &str) -> Option<u32> {
        let key = wide(CURRENT_VERSION);
        let value = wide(name);
        let mut data: u32 = 0;
        let mut bytes: u32 = 4;
        // SAFETY: data holds the 4 bytes of a DWORD.
        let r = unsafe { RegGetValueW(hklm(), key.as_ptr(), value.as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), &mut data as *mut u32 as *mut c_void, &mut bytes) };
        (r == 0).then_some(data)
    }

    /// The computer's name, as Settings › System › About shows it.
    fn computer_name() -> Option<String> {
        let mut len: u32 = 0;
        // SAFETY: a null buffer asks for the length, in characters with the null.
        unsafe { GetComputerNameExW(COMPUTER_NAME_PHYSICAL_DNS_HOSTNAME, std::ptr::null_mut(), &mut len) };
        if len == 0 {
            return None;
        }
        let mut buf = vec![0u16; len as usize + 1];
        let mut len = buf.len() as u32;
        // SAFETY: buf holds len characters.
        if unsafe { GetComputerNameExW(COMPUTER_NAME_PHYSICAL_DNS_HOSTNAME, buf.as_mut_ptr(), &mut len) } == 0 {
            return None;
        }
        let name = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]).trim().to_string();
        (!name.is_empty()).then_some(name)
    }

    /// The drive Windows runs from, such as "C:".
    fn system_drive() -> Option<String> {
        let mut buf = [0u16; 260];
        // SAFETY: buf holds 260 characters.
        let n = unsafe { GetSystemWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
        if n < 2 || n >= buf.len() {
            return None;
        }
        let dir = String::from_utf16_lossy(&buf[..n]);
        let mut chars = dir.chars();
        match (chars.next(), chars.next()) {
            (Some(letter), Some(':')) if letter.is_ascii_alphabetic() => Some(format!("{}:", letter.to_ascii_uppercase())),
            _ => None,
        }
    }

    pub fn read_disk() -> Disk {
        match system_drive() {
            Some(drive) => bitlocker(&drive),
            None => Disk::unknown("Windows did not say which drive it runs from".to_string()),
        }
    }

    /// BitLocker on `drive` ("C:"): the BitLocker library's status, else the
    /// shell's property when the library cannot answer.
    pub fn bitlocker(drive: &str) -> Disk {
        let library = fve_flags(drive).and_then(|flags| {
            bitlocker_from_fve_flags(flags).map(|state| (state, flags)).ok_or_else(|| format!("the BitLocker library's flags 0x{:08X} are not a state hx knows", flags))
        });
        let library_why = match library {
            Ok(((true, state), flags)) => return Disk::on("BitLocker", format!("BitLocker on {} is {} (the BitLocker library's flags 0x{:08X})", drive, state, flags)),
            Ok(((false, state), flags)) => return Disk::off(format!("BitLocker on {} is {} (the BitLocker library's flags 0x{:08X})", drive, state, flags)),
            Err(why) => why,
        };
        match shell_value(drive) {
            Ok(value) => match bitlocker_from_shell_value(value) {
                Some((true, state)) => Disk::on("BitLocker", format!("BitLocker on {} is {} (the shell's BitLocker property is {}; {})", drive, state, value, library_why)),
                Some((false, state)) => Disk::off(format!("BitLocker on {} is {} (the shell's BitLocker property is {}; {})", drive, state, value, library_why)),
                None => Disk::unknown(format!("the shell's BitLocker property for {} is {}, which hx does not know; {}", drive, value, library_why)),
            },
            Err(shell_why) => Disk::unknown(format!("neither read of BitLocker on {} answered: {}; {}", drive, library_why, shell_why)),
        }
    }

    /// A function of a DLL in System32, which stays loaded for the process.
    fn system_function(dll: &str, name: &'static [u8]) -> Option<*const c_void> {
        let dll = wide(dll);
        // SAFETY: dll is a null-terminated name; System32 is the only place searched.
        let module = unsafe { LoadLibraryExW(dll.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if module.is_null() {
            return None;
        }
        // SAFETY: name is a null-terminated export name.
        let function = unsafe { GetProcAddress(module, name.as_ptr()) };
        (!function.is_null()).then_some(function)
    }

    /// FVE_STATUS, version 1: 32 bytes.
    #[repr(C)]
    struct FveStatus {
        size: u32,
        version: u32,
        flags: u32,
        reserved: u32,
        converted_percent: f64,
        last_convert_status: i32,
        reserved2: u32,
    }

    type FveGetStatusW = unsafe extern "system" fn(volume: *const u16, status: *mut FveStatus) -> i32;

    /// The BitLocker library's status flags for `drive`, as `FveGetStatusW`
    /// reports them to any user.
    pub fn fve_flags(drive: &str) -> Result<u32, String> {
        let function = system_function("fveapi.dll", b"FveGetStatusW\0").ok_or("this Windows has no BitLocker library (FveGetStatusW in fveapi.dll)")?;
        // SAFETY: FveGetStatusW takes a volume's device name and a version 1 FVE_STATUS.
        let get: FveGetStatusW = unsafe { std::mem::transmute(function) };
        let volume = wide(&format!("\\\\.\\{}", drive));
        let mut status = FveStatus { size: std::mem::size_of::<FveStatus>() as u32, version: 1, flags: 0, reserved: 0, converted_percent: 0.0, last_convert_status: 0, reserved2: 0 };
        // SAFETY: volume is null-terminated, and status is a version 1 FVE_STATUS of the size it says.
        let hr = unsafe { get(volume.as_ptr(), &mut status) };
        if hr < 0 {
            return Err(format!("the BitLocker library answered 0x{:08X}", hr as u32));
        }
        Ok(status.flags)
    }

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    #[repr(C)]
    struct PropertyKey {
        fmtid: Guid,
        pid: u32,
    }

    /// PROPVARIANT: the type, three reserved words, and 16 bytes of value on a
    /// 64-bit Windows.
    #[repr(C)]
    struct PropVariant {
        vt: u16,
        reserved: [u16; 3],
        data: [usize; 2],
    }

    /// IPropertyStore's methods, in order; only Release and GetValue are called.
    #[repr(C)]
    struct PropertyStoreMethods {
        query_interface: usize,
        add_ref: usize,
        release: unsafe extern "system" fn(this: *mut c_void) -> u32,
        get_count: usize,
        get_at: usize,
        get_value: unsafe extern "system" fn(this: *mut c_void, key: *const PropertyKey, value: *mut PropVariant) -> i32,
        set_value: usize,
        commit: usize,
    }

    #[repr(C)]
    struct PropertyStore {
        methods: *const PropertyStoreMethods,
    }

    /// IID_IPropertyStore, {886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99}.
    const IID_IPROPERTYSTORE: Guid = Guid { data1: 0x886d_8eeb, data2: 0x8cf2, data3: 0x4446, data4: [0x8d, 0x02, 0xcd, 0xba, 0x1d, 0xbd, 0xcf, 0x99] };
    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const GPS_DEFAULT: i32 = 0;
    const VT_I2: u16 = 2;
    const VT_I4: u16 = 3;
    const VT_I1: u16 = 16;
    const VT_UI1: u16 = 17;
    const VT_UI2: u16 = 18;
    const VT_UI4: u16 = 19;
    const VT_INT: u16 = 22;
    const VT_UINT: u16 = 23;

    type CoInitializeEx = unsafe extern "system" fn(reserved: *mut c_void, flags: u32) -> i32;
    type CoUninitialize = unsafe extern "system" fn();
    type PropVariantClear = unsafe extern "system" fn(value: *mut PropVariant) -> i32;
    type PsGetPropertyKeyFromName = unsafe extern "system" fn(name: *const u16, key: *mut PropertyKey) -> i32;
    type ShGetPropertyStoreFromParsingName = unsafe extern "system" fn(path: *const u16, bind: *mut c_void, flags: i32, iid: *const Guid, out: *mut *mut c_void) -> i32;

    /// The shell's functions this file calls, loaded from System32.
    struct Shell {
        clear: PropVariantClear,
        key_from_name: PsGetPropertyKeyFromName,
        store_from_path: ShGetPropertyStoreFromParsingName,
    }

    /// Runs `read` on a thread of its own, with COM started there and ended
    /// after it: the shell's property system answers only on such a thread.
    fn on_com_thread<T: Send + 'static>(read: impl FnOnce(&Shell) -> Result<T, String> + Send + 'static) -> Result<T, String> {
        std::thread::spawn(move || {
            let missing = |what: &str| format!("this Windows has no {}", what);
            let co_initialize = system_function("ole32.dll", b"CoInitializeEx\0").ok_or_else(|| missing("CoInitializeEx"))?;
            let co_uninitialize = system_function("ole32.dll", b"CoUninitialize\0").ok_or_else(|| missing("CoUninitialize"))?;
            let clear = system_function("ole32.dll", b"PropVariantClear\0").ok_or_else(|| missing("PropVariantClear"))?;
            let key_from_name = system_function("propsys.dll", b"PSGetPropertyKeyFromName\0").ok_or_else(|| missing("PSGetPropertyKeyFromName"))?;
            let store_from_path = system_function("shell32.dll", b"SHGetPropertyStoreFromParsingName\0").ok_or_else(|| missing("SHGetPropertyStoreFromParsingName"))?;
            // SAFETY: each pointer is the named export, whose signature its type spells out.
            let (co_initialize, co_uninitialize, shell) = unsafe {
                (
                    std::mem::transmute::<*const c_void, CoInitializeEx>(co_initialize),
                    std::mem::transmute::<*const c_void, CoUninitialize>(co_uninitialize),
                    Shell {
                        clear: std::mem::transmute::<*const c_void, PropVariantClear>(clear),
                        key_from_name: std::mem::transmute::<*const c_void, PsGetPropertyKeyFromName>(key_from_name),
                        store_from_path: std::mem::transmute::<*const c_void, ShGetPropertyStoreFromParsingName>(store_from_path),
                    },
                )
            };
            // SAFETY: this thread is hx's own; a successful CoInitializeEx is matched below.
            let initialized = unsafe { co_initialize(std::ptr::null_mut(), COINIT_APARTMENTTHREADED) } >= 0;
            let answer = read(&shell);
            if initialized {
                // SAFETY: matches the CoInitializeEx above, on the same thread.
                unsafe { co_uninitialize() };
            }
            answer
        })
        .join()
        .unwrap_or_else(|_| Err("the shell's read stopped".to_string()))
    }

    /// The key of `System.Volume.BitLockerProtection`, which the shell's
    /// schema names; no header of the Windows SDK holds it.
    fn bitlocker_key(shell: &Shell) -> Result<PropertyKey, String> {
        let name = wide("System.Volume.BitLockerProtection");
        let mut key = PropertyKey { fmtid: Guid { data1: 0, data2: 0, data3: 0, data4: [0; 8] }, pid: 0 };
        // SAFETY: name is null-terminated; key is a PROPERTYKEY.
        let hr = unsafe { (shell.key_from_name)(name.as_ptr(), &mut key) };
        if hr < 0 {
            return Err(format!("the shell does not know System.Volume.BitLockerProtection (0x{:08X})", hr as u32));
        }
        Ok(key)
    }

    /// The shell's `System.Volume.BitLockerProtection` for `drive`: the value
    /// Explorer reads to badge a drive.
    pub fn shell_value(drive: &str) -> Result<i64, String> {
        let path = format!("{}\\", drive);
        on_com_thread(move |shell| {
            let key = bitlocker_key(shell)?;
            let path16 = wide(&path);
            let mut store: *mut c_void = std::ptr::null_mut();
            // SAFETY: path16 is null-terminated; store receives an IPropertyStore.
            let hr = unsafe { (shell.store_from_path)(path16.as_ptr(), std::ptr::null_mut(), GPS_DEFAULT, &IID_IPROPERTYSTORE, &mut store) };
            if hr < 0 || store.is_null() {
                return Err(format!("the shell could not open {} (0x{:08X})", path, hr as u32));
            }
            let mut value = PropVariant { vt: 0, reserved: [0; 3], data: [0; 2] };
            // SAFETY: store is a live IPropertyStore, released once below; value is a PROPVARIANT, cleared below.
            unsafe {
                let methods = &*(*(store as *mut PropertyStore)).methods;
                let hr = (methods.get_value)(store, &key, &mut value);
                let read = if hr < 0 {
                    Err(format!("the shell could not read {}'s BitLocker property (0x{:08X})", path, hr as u32))
                } else {
                    variant_integer(&value).ok_or_else(|| format!("the shell answered no BitLocker value for {} (a value of type {})", path, value.vt))
                };
                (shell.clear)(&mut value);
                (methods.release)(store);
                read
            }
        })
    }

    /// The integer a PROPVARIANT holds, for the integer types.
    fn variant_integer(v: &PropVariant) -> Option<i64> {
        let raw = v.data[0] as u64;
        match v.vt {
            VT_I4 | VT_INT => Some(raw as u32 as i32 as i64),
            VT_UI4 | VT_UINT => Some(raw as u32 as i64),
            VT_I2 => Some(raw as u16 as i16 as i64),
            VT_UI2 => Some(raw as u16 as i64),
            VT_I1 => Some(raw as u8 as i8 as i64),
            VT_UI1 => Some(raw as u8 as i64),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn shell_key() -> Result<(u32, u16, u16, [u8; 8], u32), String> {
        on_com_thread(|shell| bitlocker_key(shell).map(|k| (k.fmtid.data1, k.fmtid.data2, k.fmtid.data3, k.fmtid.data4, k.pid)))
    }
}

// FVE_STATUS flags, as the BitLocker library sets them (the names of
// KNSoft.NDK's FveApi.h, checked against Win32_EncryptableVolume and
// manage-bde by the projects that read them).
#[cfg(any(windows, test))]
const FVE_INITIALIZED: u32 = 0x0000_0001;
#[cfg(any(windows, test))]
const FVE_FULLY_DECRYPTED: u32 = 0x0000_0004;
#[cfg(any(windows, test))]
const FVE_FULLY_ENCRYPTED: u32 = 0x0000_0008;
#[cfg(any(windows, test))]
const FVE_DECRYPTING: u32 = 0x0000_0010;
#[cfg(any(windows, test))]
const FVE_ENCRYPTING: u32 = 0x0000_0020;
#[cfg(any(windows, test))]
const FVE_NON_TPM_PROTECTOR: u32 = 0x0000_0100;
#[cfg(any(windows, test))]
const FVE_TPM_PROTECTOR: u32 = 0x0000_0200;
#[cfg(any(windows, test))]
const FVE_CLEAR_KEY: u32 = 0x0000_0400;
#[cfg(any(windows, test))]
const FVE_LOCKED: u32 = 0x0000_0800;
#[cfg(any(windows, test))]
const FVE_PROTECTION_ACTIVE: u32 = 0x0000_1000;

/// BitLocker's state from the BitLocker library's flags: whether the volume
/// is encrypted, and the state in words. Encrypted means fully encrypted with
/// its protection on (or locked); a volume still converting, suspended, or
/// waiting for activation (encrypted with its key in the clear) is not. None
/// for flags that are no state hx knows.
#[cfg(any(windows, test))]
fn bitlocker_from_fve_flags(flags: u32) -> Option<(bool, &'static str)> {
    if flags & FVE_LOCKED != 0 {
        return Some((true, "locked"));
    }
    if flags & FVE_FULLY_DECRYPTED != 0 {
        return Some((false, "off"));
    }
    if flags & FVE_INITIALIZED == 0 {
        return None;
    }
    if flags & FVE_ENCRYPTING != 0 {
        return Some((false, "still encrypting"));
    }
    if flags & FVE_DECRYPTING != 0 {
        return Some((false, "decrypting"));
    }
    if flags & FVE_FULLY_ENCRYPTED == 0 {
        return None;
    }
    if flags & FVE_PROTECTION_ACTIVE != 0 {
        return Some((true, "on"));
    }
    if flags & FVE_CLEAR_KEY != 0 && flags & (FVE_TPM_PROTECTOR | FVE_NON_TPM_PROTECTOR) == 0 {
        return Some((false, "waiting for activation"));
    }
    Some((false, "suspended"))
}

/// BitLocker's state from the shell's `System.Volume.BitLockerProtection`,
/// whose values the property's own schema names: 1 On, 2 Off, 3 Encrypting,
/// 4 Decrypting, 5 Suspended, 6 Locked, 7 Not encryptable, 8 Waiting for
/// activation. None for any other value.
#[cfg(any(windows, test))]
fn bitlocker_from_shell_value(value: i64) -> Option<(bool, &'static str)> {
    match value {
        1 => Some((true, "on")),
        2 => Some((false, "off")),
        3 => Some((false, "still encrypting")),
        4 => Some((false, "decrypting")),
        5 => Some((false, "suspended")),
        6 => Some((true, "locked")),
        7 => Some((false, "not encryptable")),
        8 => Some((false, "waiting for activation")),
        _ => None,
    }
}

/// Windows' edition, from the registry's EditionID, by the dates Microsoft
/// serves it: "Home" and "Pro" for two years from a version's release,
/// "Enterprise" and "Education" for three. Pro Education and Pro for
/// Workstations are served as Pro; LTSC and IoT Enterprise at least as long as
/// Enterprise. None for any other edition, such as a server's.
#[cfg(any(windows, test))]
fn windows_edition(edition_id: &str) -> Option<&'static str> {
    // N, KN, G, S and other suffixes name the same edition for a market.
    let id = edition_id.trim();
    if id.starts_with("Core") {
        Some("Home")
    } else if id.starts_with("Professional") {
        Some("Pro")
    } else if id.starts_with("Education") {
        Some("Education")
    } else if id.starts_with("Enterprise") || id.starts_with("IoTEnterprise") {
        Some("Enterprise")
    } else {
        None
    }
}

/// Windows' version as people name it: "11 24H2" (Windows 11, version 24H2),
/// "10 22H2"; a server's product, "Server 2022 Datacenter 21H2". Windows 11
/// still calls itself Windows 10 in the registry's ProductName, so 10 and 11
/// come from the build: 22000 and later is Windows 11.
#[cfg(any(windows, test))]
fn windows_version(kernel: Option<(u32, u32)>, build: Option<u32>, feature: Option<&str>, installation: Option<&str>, product: Option<&str>) -> String {
    let feature = feature.map(str::trim).filter(|f| !f.is_empty());
    let with_feature = |head: &str| match (head.is_empty(), feature) {
        (false, Some(f)) => format!("{} {}", head, f),
        (true, Some(f)) => f.to_string(),
        (_, None) => head.to_string(),
    };
    if installation.is_some_and(|i| i.trim().starts_with("Server")) {
        let product = product.map(str::trim).map(|p| p.strip_prefix("Windows ").unwrap_or(p)).filter(|p| !p.is_empty()).unwrap_or("Server");
        return with_feature(product);
    }
    let head = match (kernel, build) {
        (Some((10, 0)) | None, Some(b)) => (if b >= 22000 { "11" } else { "10" }).to_string(),
        (Some((major, minor)), _) if major != 10 || minor != 0 => format!("{}.{}", major, minor),
        _ => String::new(),
    };
    with_feature(&head)
}

// ── Linux ───────────────────────────────────────────────────────────────────

#[cfg(not(any(target_os = "macos", windows)))]
mod system {
    use super::{dev_major, dev_minor, os_release_value, parse_mountinfo, read_trimmed, root_and_home, Disk, Disks, System};
    use std::path::Path;

    pub const OS: &str = "linux";

    pub fn read_system() -> System {
        let os_release = std::fs::read_to_string("/etc/os-release").or_else(|_| std::fs::read_to_string("/usr/lib/os-release")).unwrap_or_default();
        let pretty = std::fs::read_to_string("/etc/machine-info").ok().and_then(|t| os_release_value(&t, "PRETTY_HOSTNAME"));
        System {
            name: pretty.or_else(|| read_trimmed("/proc/sys/kernel/hostname")).unwrap_or_else(crate::connect::os_hostname),
            version: read_trimmed("/proc/sys/kernel/osrelease").or_else(uname_release).unwrap_or_default(),
            build: None,
            edition: None,
            distro: os_release_value(&os_release, "ID"),
            distro_version: os_release_value(&os_release, "VERSION_ID"),
        }
    }

    /// The kernel's release from uname(2), when /proc cannot be read.
    fn uname_release() -> Option<String> {
        // SAFETY: utsname is plain bytes, and uname fills it.
        let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
        if unsafe { libc::uname(&mut uts) } != 0 {
            return None;
        }
        let bytes: Vec<u8> = uts.release.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
        let release = String::from_utf8_lossy(&bytes).trim().to_string();
        (!release.is_empty()).then_some(release)
    }

    pub fn read_disk() -> Disk {
        let mountinfo = match std::fs::read_to_string("/proc/self/mountinfo") {
            Ok(text) => text,
            Err(e) => return Disk::unknown(format!("hx could not read /proc/self/mountinfo: {}", e)),
        };
        let mounts = parse_mountinfo(&mountinfo);
        let disks = Disks { sys: Path::new("/sys"), mounts: &mounts, device_of: &block_device_of, canonical: &canonical };
        let home = std::env::var("HOME").ok().filter(|h| h.starts_with('/'));
        root_and_home(&disks, home.as_deref())
    }

    /// The major and minor numbers of the block device at `path`.
    fn block_device_of(path: &str) -> Option<(u32, u32)> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let md = std::fs::metadata(path).ok()?;
        if !md.file_type().is_block_device() {
            return None;
        }
        Some((dev_major(md.rdev()), dev_minor(md.rdev())))
    }

    fn canonical(path: &str) -> Option<String> {
        std::fs::canonicalize(path).ok().map(|p| p.to_string_lossy().into_owned())
    }
}

/// A device number's major part, as Linux encodes it.
#[cfg(any(not(any(target_os = "macos", windows)), test))]
fn dev_major(dev: u64) -> u32 {
    (((dev >> 32) & 0xffff_f000) | ((dev >> 8) & 0x0000_0fff)) as u32
}

/// A device number's minor part, as Linux encodes it.
#[cfg(any(not(any(target_os = "macos", windows)), test))]
fn dev_minor(dev: u64) -> u32 {
    (((dev >> 12) & 0xffff_ff00) | (dev & 0x0000_00ff)) as u32
}

/// A file's first line, trimmed; None when it cannot be read or is empty.
#[cfg(any(not(any(target_os = "macos", windows)), test))]
fn read_trimmed(path: impl AsRef<std::path::Path>) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let line = text.lines().next().unwrap_or("").trim().to_string();
    (!line.is_empty()).then_some(line)
}

/// A value of an os-release style file (`/etc/os-release`,
/// `/etc/machine-info`): `KEY=value`, `KEY="value"` or `KEY='value'`, with
/// backslash escapes inside double quotes. None when absent or empty.
#[cfg(any(not(any(target_os = "macos", windows)), test))]
fn os_release_value(text: &str, key: &str) -> Option<String> {
    let mut found = None;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        let Some((k, raw)) = line.split_once('=') else { continue };
        if k.trim() != key {
            continue;
        }
        let raw = raw.trim();
        let value = if let Some(inner) = raw.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
            let mut out = String::new();
            let mut chars = inner.chars();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    match chars.next() {
                        Some(next @ ('"' | '\\' | '$' | '`')) => out.push(next),
                        Some(next) => {
                            out.push('\\');
                            out.push(next);
                        }
                        None => out.push('\\'),
                    }
                } else {
                    out.push(c);
                }
            }
            out
        } else if let Some(inner) = raw.strip_prefix('\'').and_then(|r| r.strip_suffix('\'')) {
            inner.to_string()
        } else {
            raw.to_string()
        };
        // The last assignment wins, as in the shell that sources the file.
        found = Some(value.trim().to_string());
    }
    found.filter(|v| !v.is_empty())
}

/// One line of `/proc/self/mountinfo`.
#[cfg(any(not(any(target_os = "macos", windows)), test))]
struct Mount {
    major: u32,
    minor: u32,
    point: String,
    fstype: String,
    source: String,
}

/// The mounts of `/proc/self/mountinfo`, in its order:
/// `36 35 98:0 /mnt1 /mnt2 rw,noatime master:1 - ext3 /dev/root rw,errors=continue`.
#[cfg(any(not(any(target_os = "macos", windows)), test))]
fn parse_mountinfo(text: &str) -> Vec<Mount> {
    let mut mounts = Vec::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split(' ').collect();
        let Some(sep) = fields.iter().position(|f| *f == "-") else { continue };
        if sep < 6 || fields.len() < sep + 3 {
            continue;
        }
        let Some((major, minor)) = fields[2].split_once(':') else { continue };
        let (Ok(major), Ok(minor)) = (major.parse(), minor.parse()) else { continue };
        mounts.push(Mount { major, minor, point: unescape_octal(fields[4]), fstype: fields[sep + 1].to_string(), source: unescape_octal(fields[sep + 2]) });
    }
    mounts
}

/// mountinfo's octal escapes: `\040` for a space, `\011` a tab, `\012` a
/// newline, `\134` a backslash.
#[cfg(any(not(any(target_os = "macos", windows)), test))]
fn unescape_octal(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() && bytes[i + 1..i + 4].iter().all(|b| (b'0'..=b'7').contains(b)) {
            out.push((bytes[i + 1] - b'0') * 64 + (bytes[i + 2] - b'0') * 8 + (bytes[i + 3] - b'0'));
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// How deep hx follows a file system's devices: device-mapper layers, RAID,
/// and loop devices to the file systems holding their files.
#[cfg(any(not(any(target_os = "macos", windows)), test))]
const MAX_DEPTH: u32 = 16;

/// What a device-mapper device is, from its uuid.
#[cfg(any(not(any(target_os = "macos", windows)), test))]
#[derive(Debug, PartialEq)]
enum DmKind {
    /// dm-crypt opened from a LUKS1 or LUKS2 header.
    Luks,
    /// dm-crypt of another kind: plain, TrueCrypt, BitLocker, FileVault 2.
    OtherEncryption(String),
    /// A layer to read through: LVM, multipath, partitions, integrity, verity.
    Layer,
    /// No uuid, so nothing says what it is.
    Unnamed,
}

#[cfg(any(not(any(target_os = "macos", windows)), test))]
fn dm_kind(uuid: &str) -> DmKind {
    let uuid = uuid.trim();
    if uuid.is_empty() {
        return DmKind::Unnamed;
    }
    let Some(rest) = uuid.strip_prefix("CRYPT-") else { return DmKind::Layer };
    let kind = rest.split('-').next().unwrap_or("");
    match kind {
        "LUKS1" | "LUKS2" => DmKind::Luks,
        // Integrity and verity check data; they do not hide it. A LUKS2
        // volume with integrity sits on a SUBDEV, read through.
        "INTEGRITY" | "VERITY" | "SUBDEV" => DmKind::Layer,
        other => DmKind::OtherEncryption(other.to_string()),
    }
}

/// What hx found under a file system: encrypted or not, and the devices that
/// say so.
#[cfg(any(not(any(target_os = "macos", windows)), test))]
#[derive(Clone, Debug)]
struct Found {
    encrypted: bool,
    via: String,
}

/// The devices under the file systems, read from a `/sys` tree.
#[cfg(any(not(any(target_os = "macos", windows)), test))]
struct Disks<'a> {
    sys: &'a std::path::Path,
    mounts: &'a [Mount],
    /// The major and minor numbers of a block device node, such as a mount's source.
    device_of: &'a dyn Fn(&str) -> Option<(u32, u32)>,
    /// A path with its links resolved.
    canonical: &'a dyn Fn(&str) -> Option<String>,
}

#[cfg(any(not(any(target_os = "macos", windows)), test))]
impl Disks<'_> {
    /// The mount that holds `path`: the longest mount point it sits under,
    /// the last one mounted when several share it.
    fn mount_of(&self, path: &str) -> Option<&Mount> {
        let under = |point: &str| point == "/" || path == point || path.strip_prefix(point).is_some_and(|rest| rest.starts_with('/'));
        let mut best: Option<&Mount> = None;
        for m in self.mounts {
            if under(&m.point) && best.map_or(true, |b| m.point.len() >= b.point.len()) {
                best = Some(m);
            }
        }
        best
    }

    /// Whether the file system holding `path` sits on LUKS all the way down.
    fn path(&self, path: &str, depth: u32) -> Result<Found, String> {
        let m = self.mount_of(path).ok_or_else(|| format!("no mount holds {}", path))?;
        self.mount(m, depth)
    }

    fn mount(&self, m: &Mount, depth: u32) -> Result<Found, String> {
        if m.major != 0 {
            return self.device(&self.sys.join(format!("dev/block/{}:{}", m.major, m.minor)), depth);
        }
        // Btrfs and bcachefs give each mount a number of its own; their
        // devices are named by the source, and btrfs lists every device of
        // the file system under /sys/fs/btrfs.
        match m.fstype.as_str() {
            "btrfs" => {
                let (major, minor) = (self.device_of)(&m.source).ok_or_else(|| format!("{} is btrfs on {}, which is not a block device hx can read", m.point, m.source))?;
                let members = self.btrfs_devices(major, minor);
                all_of(members.iter().map(|d| self.device(d, depth + 1)).collect())
            }
            "bcachefs" => {
                let mut found = Vec::new();
                for source in m.source.split(':').filter(|s| !s.is_empty()) {
                    let (major, minor) = (self.device_of)(source).ok_or_else(|| format!("{} is bcachefs on {}, which is not a block device hx can read", m.point, source))?;
                    found.push(self.device(&self.sys.join(format!("dev/block/{}:{}", major, minor)), depth + 1));
                }
                if found.is_empty() {
                    return Err(format!("{} is bcachefs with no device named", m.point));
                }
                all_of(found)
            }
            other => Err(format!("{} is {} ({}), which hx cannot follow down to a disk", m.point, other, m.source)),
        }
    }

    /// Every device of the btrfs file system on major:minor.
    fn btrfs_devices(&self, major: u32, minor: u32) -> Vec<std::path::PathBuf> {
        let device = self.sys.join(format!("dev/block/{}:{}", major, minor));
        let name = std::fs::canonicalize(&device).ok().and_then(|p| p.file_name().map(|n| n.to_os_string()));
        if let (Some(name), Ok(filesystems)) = (name, std::fs::read_dir(self.sys.join("fs/btrfs"))) {
            for fs in filesystems.flatten() {
                let devices = fs.path().join("devices");
                if devices.join(&name).exists() {
                    let mut members: Vec<std::path::PathBuf> = std::fs::read_dir(&devices).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default();
                    members.sort();
                    if !members.is_empty() {
                        return members;
                    }
                }
            }
        }
        vec![device]
    }

    /// Whether the block device at `dir` (a /sys directory or a link to one)
    /// is LUKS, or sits on LUKS through every device beneath it.
    fn device(&self, dir: &std::path::Path, depth: u32) -> Result<Found, String> {
        if depth > MAX_DEPTH {
            return Err("its devices nest deeper than hx follows".to_string());
        }
        let real = std::fs::canonicalize(dir).map_err(|e| format!("hx could not read {}: {}", dir.display(), e))?;
        let name = real.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| real.display().to_string());
        let mapped = real.join("dm").is_dir();
        if mapped {
            match dm_kind(&read_trimmed(real.join("dm/uuid")).unwrap_or_default()) {
                DmKind::Luks => return Ok(Found { encrypted: true, via: format!("{} (LUKS)", name) }),
                DmKind::OtherEncryption(kind) => return Err(format!("{} is encrypted by dm-crypt as {}, not LUKS", name, kind)),
                DmKind::Unnamed => return Err(format!("{} is a device-mapper device with no uuid, so nothing says what it is", name)),
                DmKind::Layer => {}
            }
        }
        if let Some(file) = read_trimmed(real.join("loop/backing_file")) {
            if file.ends_with("(deleted)") {
                return Err(format!("{} reads a file that was deleted", name));
            }
            let file = (self.canonical)(&file).ok_or_else(|| format!("{} reads {}, which hx cannot find", name, file))?;
            return self.path(&file, depth + 1).map(|f| Found { encrypted: f.encrypted, via: format!("{} on {}", name, f.via) });
        }
        let mut beneath: Vec<String> = std::fs::read_dir(real.join("slaves")).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
        beneath.sort();
        if beneath.is_empty() {
            if mapped {
                return Err(format!("{} is a device-mapper device with nothing beneath it", name));
            }
            return Ok(Found { encrypted: false, via: name });
        }
        let found = all_of(beneath.iter().map(|b| self.device(&real.join("slaves").join(b), depth + 1)).collect())?;
        Ok(Found { encrypted: found.encrypted, via: if found.encrypted { format!("{} on {}", name, found.via) } else { found.via } })
    }
}

/// Every device must be encrypted: one that is not makes the whole not
/// encrypted, else one hx cannot read makes it unknown.
#[cfg(any(not(any(target_os = "macos", windows)), test))]
fn all_of(found: Vec<Result<Found, String>>) -> Result<Found, String> {
    if found.is_empty() {
        return Err("no device was found".to_string());
    }
    if let Some(plain) = found.iter().find_map(|f| f.as_ref().ok().filter(|f| !f.encrypted)) {
        return Ok(plain.clone());
    }
    if let Some(why) = found.iter().find_map(|f| f.as_ref().err()) {
        return Err(why.clone());
    }
    let via: Vec<String> = found.into_iter().filter_map(|f| f.ok()).map(|f| f.via).collect();
    Ok(Found { encrypted: true, via: via.join(" and ") })
}

/// The disk check on Linux: the file system of `/`, and of the home folder
/// when it is another, each on LUKS all the way down to its disks.
#[cfg(any(not(any(target_os = "macos", windows)), test))]
fn root_and_home(disks: &Disks, home: Option<&str>) -> Disk {
    let mut read: Vec<(String, Result<Found, String>)> = vec![("/".to_string(), disks.path("/", 0))];
    if let Some(home) = home.and_then(|h| (disks.canonical)(h)) {
        let same = match (disks.mount_of("/"), disks.mount_of(&home)) {
            (Some(root), Some(home)) => std::ptr::eq(root, home),
            _ => false,
        };
        if !same {
            read.push((format!("the home folder {}", home), disks.path(&home, 0)));
        }
    }
    if let Some((what, found)) = read.iter().find_map(|(what, r)| r.as_ref().ok().filter(|f| !f.encrypted).map(|f| (what, f))) {
        return Disk::off(format!("{} is not on LUKS: it sits on {}, which is not encrypted", what, found.via));
    }
    if let Some((what, why)) = read.iter().find_map(|(what, r)| r.as_ref().err().map(|why| (what, why))) {
        return Disk::unknown(format!("hx cannot tell whether {} is on LUKS: {}", what, why));
    }
    let said: Vec<String> = read.iter().filter_map(|(what, r)| r.as_ref().ok().map(|f| format!("{} is on {}", what, f.via))).collect();
    Disk::on("LUKS", said.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_facts_are_the_json_the_server_reads() {
        let facts = LaptopFacts {
            name: "Ada's MacBook Pro".to_string(),
            os: "macos",
            version: "15.2".to_string(),
            build: Some("24C101".to_string()),
            edition: None,
            distro: None,
            distro_version: None,
            disk_encrypted: Some(true),
            encryption: Some("FileVault".to_string()),
        };
        assert_eq!(
            facts.to_json(),
            "{\"name\":\"Ada's MacBook Pro\",\"os\":\"macos\",\"version\":\"15.2\",\"build\":\"24C101\",\"edition\":null,\"distro\":null,\"distroVersion\":null,\"diskEncrypted\":true,\"encryption\":\"FileVault\"}"
        );
        let unknown = LaptopFacts { disk_encrypted: None, encryption: None, ..facts };
        assert!(unknown.to_json().contains("\"diskEncrypted\":null,\"encryption\":null"));
        let windows = LaptopFacts {
            name: "ADA-LAPTOP".to_string(),
            os: "windows",
            version: "11 24H2".to_string(),
            build: Some("26100.2605".to_string()),
            edition: Some("Enterprise".to_string()),
            distro: None,
            distro_version: None,
            disk_encrypted: Some(true),
            encryption: Some("BitLocker".to_string()),
        };
        assert_eq!(
            windows.to_json(),
            "{\"name\":\"ADA-LAPTOP\",\"os\":\"windows\",\"version\":\"11 24H2\",\"build\":\"26100.2605\",\"edition\":\"Enterprise\",\"distro\":null,\"distroVersion\":null,\"diskEncrypted\":true,\"encryption\":\"BitLocker\"}"
        );
    }

    /// The real read on the machine the tests run on: every system's CI runs
    /// it, and prints what it read and how long it took.
    #[test]
    fn this_machine_is_read_well_within_the_limit() {
        let started = Instant::now();
        let (facts, how) = read();
        let first = started.elapsed();
        let started = Instant::now();
        let _ = read();
        let second = started.elapsed();
        println!("laptop facts: {}", facts.to_json());
        println!("disk: {}", how);
        println!("read in {} ms, then {} ms", first.as_millis(), second.as_millis());
        let os = if cfg!(target_os = "macos") {
            "macos"
        } else if cfg!(windows) {
            "windows"
        } else {
            "linux"
        };
        assert_eq!(facts.os, os);
        assert!(!facts.name.is_empty(), "no name");
        assert!(!facts.version.is_empty(), "no version");
        if facts.os == "linux" {
            assert!(facts.distro.is_some(), "no distribution");
        } else {
            assert!(facts.build.is_some(), "no build");
        }
        // Only Windows has an edition; a server's is none of the four.
        if facts.os != "windows" {
            assert_eq!(facts.edition, None);
        }
        assert_eq!(facts.encryption.is_some(), facts.disk_encrypted == Some(true));
        // The read runs at each Allow; a runner is slower than a laptop, so
        // the faster of two reads must be under the 200 ms the check allows.
        assert!(first.min(second) < Duration::from_millis(200), "the read took {} ms and {} ms", first.as_millis(), second.as_millis());
    }

    /// CI runners are machines whose disk is known not to be encrypted, so
    /// hx must never read one as encrypted. A Mac or Windows runner reads as
    /// exactly that. A Linux runner may not be readable: GitHub's Ubuntu
    /// image can put `/` on a device-mapper snapshot with no uuid, which hx
    /// reads as cannot tell. On a laptop the answer is the laptop's own.
    #[test]
    fn a_ci_runner_reads_as_not_encrypted() {
        if std::env::var("GITHUB_ACTIONS").as_deref() != Ok("true") {
            return;
        }
        let (_, how) = read();
        let facts = read_laptop_facts();
        if facts.os == "linux" {
            assert_ne!(facts.disk_encrypted, Some(true), "{}", how);
        } else {
            assert_eq!(facts.disk_encrypted, Some(false), "{}", how);
        }
        assert_eq!(facts.encryption, None);
    }

    // ── macOS: fdesetup status ──────────────────────────────────────────────

    #[test]
    fn filevault_on_is_an_encrypted_disk() {
        let disk = filevault_from_status(Some(0), "FileVault is On.\n");
        assert_eq!((disk.encrypted, disk.encryption), (Some(true), Some("FileVault")));
    }

    #[test]
    fn filevault_off_is_not() {
        for out in ["FileVault is Off.\n", "FileVault is Off, but will be enabled after the next restart.\n", "FileVault is Off.\nDeferred enablement appears to be active for user 'ada'.\n"] {
            let disk = filevault_from_status(Some(0), out);
            assert_eq!((disk.encrypted, disk.encryption), (Some(false), None), "{}", out);
        }
        // fdesetup's exit code for Off does not change the answer.
        assert_eq!(filevault_from_status(Some(1), "FileVault is Off.\n").encrypted, Some(false));
    }

    #[test]
    fn filevault_still_converting_is_not_an_encrypted_disk() {
        for out in [
            "FileVault is On.\nEncryption in progress: Percent completed = 42.10\n",
            "FileVault is On.\nEncryption paused: Percent completed = 12.00\n",
            "FileVault is Off.\nDecryption in progress: Percent complete = 35.00\n",
            "FileVault is On.\nDecryption in progress: Percent completed = 3.00\n",
        ] {
            let disk = filevault_from_status(Some(0), out);
            assert_eq!(disk.encrypted, Some(false), "{}", out);
        }
    }

    #[test]
    fn fdesetup_answers_that_are_no_state_are_unknown() {
        for (code, out) in [
            (Some(0), ""),
            (Some(0), "Error: Unable to get FileVault status.\n"),
            (Some(0), "FileVault is On.\nFileVault is Off.\n"),
            (Some(2), "FileVault is On.\n"),
            (None, "FileVault is On.\n"),
        ] {
            let disk = filevault_from_status(code, out);
            assert_eq!((disk.encrypted, disk.encryption), (None, None), "{:?} {}", code, out);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_command_that_takes_too_long_is_stopped() {
        let started = Instant::now();
        let r = run_with_limit("/bin/sh", &["-c", "sleep 5"], Duration::from_millis(100));
        assert!(r.is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
        let (code, out) = run_with_limit("/bin/sh", &["-c", "echo FileVault is On.; exit 0"], Duration::from_secs(5)).unwrap();
        assert_eq!((code, out.as_str()), (Some(0), "FileVault is On.\n"));
        assert!(run_with_limit("/nonexistent/fdesetup", &[], Duration::from_secs(1)).is_err());
    }

    // ── Windows: BitLocker ──────────────────────────────────────────────────

    #[test]
    fn bitlocker_library_flags_name_each_state() {
        // Flags seen on Windows 11 for each state, compared there with
        // Win32_EncryptableVolume and manage-bde.
        for (flags, want) in [
            (0x0000_0004, Some((false, "off"))),
            (0x0004_01A1, Some((false, "still encrypting"))),
            (0x0004_2121, Some((false, "still encrypting"))),
            (0x0004_1109, Some((true, "on"))),
            (0x0004_5309, Some((true, "on"))),
            (0x0004_0509, Some((false, "suspended"))),
            (0x0004_1909, Some((true, "locked"))),
            (0x0004_0191, Some((false, "decrypting"))),
            (0x0004_2111, Some((false, "decrypting"))),
            (0x0000_0409, Some((false, "waiting for activation"))),
            // Flags that are no state are never read as off.
            (0x0000_0000, None),
            (0x0000_0001, None),
            (0x0000_1001, None),
        ] {
            assert_eq!(bitlocker_from_fve_flags(flags), want, "0x{:08X}", flags);
        }
    }

    #[test]
    fn the_shells_bitlocker_values_name_each_state() {
        assert_eq!(bitlocker_from_shell_value(1), Some((true, "on")));
        assert_eq!(bitlocker_from_shell_value(6), Some((true, "locked")));
        for value in [2, 3, 4, 5, 7, 8] {
            assert_eq!(bitlocker_from_shell_value(value).map(|s| s.0), Some(false), "{}", value);
        }
        for value in [0, 9, -1, 1717] {
            assert_eq!(bitlocker_from_shell_value(value), None, "{}", value);
        }
    }

    #[test]
    fn windows_versions_read_as_people_name_them() {
        assert_eq!(windows_version(Some((10, 0)), Some(26100), Some("24H2"), Some("Client"), Some("Windows 10 Pro")), "11 24H2");
        assert_eq!(windows_version(Some((10, 0)), Some(26200), Some("25H2"), Some("Client"), Some("Windows 10 Enterprise")), "11 25H2");
        assert_eq!(windows_version(Some((10, 0)), Some(19045), Some("22H2"), Some("Client"), Some("Windows 10 Pro")), "10 22H2");
        assert_eq!(windows_version(Some((10, 0)), Some(18363), Some("1909"), Some("Client"), None), "10 1909");
        assert_eq!(windows_version(None, Some(22631), None, None, None), "11");
        assert_eq!(windows_version(Some((10, 0)), Some(20348), Some("21H2"), Some("Server"), Some("Windows Server 2022 Datacenter")), "Server 2022 Datacenter 21H2");
        assert_eq!(windows_version(Some((10, 0)), Some(26100), Some("24H2"), Some("Server Core"), None), "Server 24H2");
        assert_eq!(windows_version(Some((6, 3)), Some(9600), None, Some("Client"), None), "6.3");
        assert_eq!(windows_version(None, None, Some("24H2"), None, None), "24H2");
        assert_eq!(windows_version(None, None, None, None, None), "");
    }

    #[test]
    fn windows_editions_go_by_how_long_microsoft_serves_them() {
        for (id, want) in [
            ("Core", Some("Home")),
            ("CoreN", Some("Home")),
            ("CoreSingleLanguage", Some("Home")),
            ("CoreCountrySpecific", Some("Home")),
            ("Professional", Some("Pro")),
            ("ProfessionalN", Some("Pro")),
            ("ProfessionalEducation", Some("Pro")),
            ("ProfessionalWorkstation", Some("Pro")),
            ("Enterprise", Some("Enterprise")),
            ("EnterpriseN", Some("Enterprise")),
            ("EnterpriseG", Some("Enterprise")),
            ("EnterpriseS", Some("Enterprise")),
            ("IoTEnterprise", Some("Enterprise")),
            ("IoTEnterpriseS", Some("Enterprise")),
            ("Education", Some("Education")),
            ("EducationN", Some("Education")),
            ("ServerDatacenter", None),
            ("ServerStandard", None),
            ("ServerRdsh", None),
            ("CloudEdition", None),
            ("", None),
        ] {
            assert_eq!(windows_edition(id), want, "{}", id);
        }
    }

    // ── Linux: os-release, mountinfo, LUKS ──────────────────────────────────

    #[test]
    fn os_release_values_are_unquoted() {
        let text = "NAME=\"Ubuntu\"\nVERSION_ID=\"24.04\"\nID=ubuntu\nID_LIKE=debian\n# ID=commented\nPRETTY_NAME='Ubuntu 24.04.1 LTS'\nEMPTY=\"\"\nQUOTED=\"Ada\\'s \\\"laptop\\\" \\$HOME\"\n";
        assert_eq!(os_release_value(text, "ID").as_deref(), Some("ubuntu"));
        assert_eq!(os_release_value(text, "VERSION_ID").as_deref(), Some("24.04"));
        assert_eq!(os_release_value(text, "PRETTY_NAME").as_deref(), Some("Ubuntu 24.04.1 LTS"));
        assert_eq!(os_release_value(text, "EMPTY"), None);
        assert_eq!(os_release_value(text, "MISSING"), None);
        assert_eq!(os_release_value(text, "QUOTED").as_deref(), Some("Ada\\'s \"laptop\" $HOME"));
        assert_eq!(os_release_value("PRETTY_HOSTNAME=\"Ada’s ThinkPad\"\n", "PRETTY_HOSTNAME").as_deref(), Some("Ada’s ThinkPad"));
        // Arch has no VERSION_ID: a rolling distribution has no release.
        assert_eq!(os_release_value("NAME=\"Arch Linux\"\nID=arch\nBUILD_ID=rolling\n", "VERSION_ID"), None);
    }

    #[test]
    fn device_numbers_split_as_linux_encodes_them() {
        // makedev(253, 1), makedev(259, 3), makedev(8, 17), makedev(4095, 1048575)
        for (major, minor) in [(253u64, 1u64), (259, 3), (8, 17), (4095, 1_048_575)] {
            let dev = ((major & 0xffff_f000) << 32) | ((major & 0x0000_0fff) << 8) | ((minor & 0xffff_ff00) << 12) | (minor & 0x0000_00ff);
            assert_eq!((dev_major(dev) as u64, dev_minor(dev) as u64), (major, minor));
        }
    }

    #[test]
    fn mountinfo_lines_are_read() {
        let text = "\
22 1 253:1 / / rw,relatime shared:1 - ext4 /dev/mapper/vgubuntu-root rw,errors=remount-ro
25 22 0:30 /@home /home rw,relatime shared:2 master:4 - btrfs /dev/mapper/luks-1234 rw,space_cache=v2,subvolid=257
26 22 0:31 / /mnt/my\\040disk rw - ext4 /dev/sdb\\0401 rw
bad line
27 22 259:3 / /boot/efi rw - vfat /dev/nvme0n1p1 rw
";
        let mounts = parse_mountinfo(text);
        assert_eq!(mounts.len(), 4);
        assert_eq!((mounts[0].major, mounts[0].minor, mounts[0].point.as_str(), mounts[0].fstype.as_str()), (253, 1, "/", "ext4"));
        assert_eq!((mounts[1].point.as_str(), mounts[1].fstype.as_str(), mounts[1].source.as_str()), ("/home", "btrfs", "/dev/mapper/luks-1234"));
        assert_eq!((mounts[2].point.as_str(), mounts[2].source.as_str()), ("/mnt/my disk", "/dev/sdb 1"));
        assert_eq!(mounts[3].point, "/boot/efi");
    }

    #[test]
    fn device_mapper_uuids_say_what_each_device_is() {
        assert_eq!(dm_kind("CRYPT-LUKS2-3f4ab21c9d6e4b0f8a1c2d3e4f5a6b7c-luks-3f4ab21c"), DmKind::Luks);
        assert_eq!(dm_kind("CRYPT-LUKS1-0123456789abcdef0123456789abcdef-sda3_crypt"), DmKind::Luks);
        assert_eq!(dm_kind("CRYPT-PLAIN-cryptswap"), DmKind::OtherEncryption("PLAIN".to_string()));
        assert_eq!(dm_kind("CRYPT-BITLK-usb"), DmKind::OtherEncryption("BITLK".to_string()));
        assert_eq!(dm_kind("CRYPT-VERITY-0123-root"), DmKind::Layer);
        assert_eq!(dm_kind("CRYPT-SUBDEV-0123-luks_dif"), DmKind::Layer);
        assert_eq!(dm_kind("LVM-Xx0ZkGZr3a6ojY0aNq5SfEKcqPUxAgDiDtTWtdVHq5MVYSNeAzT62D0BedtCbs2F"), DmKind::Layer);
        assert_eq!(dm_kind("mpath-3600508b400105e210000900000490000"), DmKind::Layer);
        assert_eq!(dm_kind(""), DmKind::Unnamed);
    }

    /// A /sys tree made of directories and links, as the kernel lays it out,
    /// for the stacks a laptop's disks are built from.
    #[cfg(unix)]
    struct FakeSys {
        root: std::path::PathBuf,
    }

    #[cfg(unix)]
    impl FakeSys {
        fn new(tag: &str) -> FakeSys {
            let root = std::env::temp_dir().join(format!("hx-laptop-facts-{}-{}", tag, std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            FakeSys { root }
        }

        /// A block device at `rel` (under devices/), with its dev/block link.
        fn device(&self, rel: &str, major: u32, minor: u32) -> std::path::PathBuf {
            let dir = self.root.join("devices").join(rel);
            std::fs::create_dir_all(&dir).unwrap();
            let link = self.root.join(format!("dev/block/{}:{}", major, minor));
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&dir, &link).unwrap();
            dir
        }

        /// A device-mapper device with `uuid`, on the devices `beneath`.
        fn mapped(&self, name: &str, major: u32, minor: u32, uuid: &str, beneath: &[&std::path::Path]) -> std::path::PathBuf {
            let dir = self.device(&format!("virtual/block/{}", name), major, minor);
            std::fs::create_dir_all(dir.join("dm")).unwrap();
            std::fs::write(dir.join("dm/uuid"), format!("{}\n", uuid)).unwrap();
            self.beneath(&dir, beneath);
            dir
        }

        fn beneath(&self, dir: &std::path::Path, beneath: &[&std::path::Path]) {
            std::fs::create_dir_all(dir.join("slaves")).unwrap();
            for b in beneath {
                std::os::unix::fs::symlink(b, dir.join("slaves").join(b.file_name().unwrap())).unwrap();
            }
        }

        fn btrfs(&self, fsid: &str, members: &[&std::path::Path]) {
            let devices = self.root.join("fs/btrfs").join(fsid).join("devices");
            std::fs::create_dir_all(&devices).unwrap();
            for m in members {
                std::os::unix::fs::symlink(m, devices.join(m.file_name().unwrap())).unwrap();
            }
        }

        fn check(&self, mountinfo: &str, sources: &[(&str, (u32, u32))], home: Option<&str>) -> Disk {
            let mounts = parse_mountinfo(mountinfo);
            let sources: Vec<(String, (u32, u32))> = sources.iter().map(|(s, d)| (s.to_string(), *d)).collect();
            let device_of = move |path: &str| sources.iter().find(|(s, _)| s == path).map(|(_, d)| *d);
            let canonical = |path: &str| Some(path.to_string());
            let disks = Disks { sys: &self.root, mounts: &mounts, device_of: &device_of, canonical: &canonical };
            root_and_home(&disks, home)
        }
    }

    #[cfg(unix)]
    impl Drop for FakeSys {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[cfg(unix)]
    fn nvme(sys: &FakeSys) -> (std::path::PathBuf, std::path::PathBuf) {
        let p2 = sys.device("pci0000:00/nvme/nvme0n1/nvme0n1p2", 259, 2);
        let p3 = sys.device("pci0000:00/nvme/nvme0n1/nvme0n1p3", 259, 3);
        (p2, p3)
    }

    #[cfg(unix)]
    #[test]
    fn lvm_on_luks_is_encrypted() {
        // Ubuntu's encrypted install: / on an LVM volume, on LUKS, on a partition.
        let sys = FakeSys::new("lvm-luks");
        let (_, p3) = nvme(&sys);
        let crypt = sys.mapped("dm-0", 253, 0, "CRYPT-LUKS2-c0ffee-nvme0n1p3_crypt", &[&p3]);
        sys.mapped("dm-1", 253, 1, "LVM-abc", &[&crypt]);
        let disk = sys.check("22 1 253:1 / / rw - ext4 /dev/mapper/vgubuntu-root rw\n", &[], Some("/home/ada"));
        assert_eq!((disk.encrypted, disk.encryption), (Some(true), Some("LUKS")), "{}", disk.how);
        assert!(disk.how.contains("dm-0 (LUKS)"), "{}", disk.how);
    }

    #[cfg(unix)]
    #[test]
    fn a_plain_partition_is_not_encrypted() {
        let sys = FakeSys::new("plain");
        nvme(&sys);
        let disk = sys.check("22 1 259:2 / / rw - ext4 /dev/nvme0n1p2 rw\n", &[], None);
        assert_eq!((disk.encrypted, disk.encryption), (Some(false), None), "{}", disk.how);
        assert!(disk.how.contains("nvme0n1p2"), "{}", disk.how);
    }

    #[cfg(unix)]
    #[test]
    fn lvm_on_a_plain_partition_is_not_encrypted() {
        let sys = FakeSys::new("lvm-plain");
        let (_, p3) = nvme(&sys);
        sys.mapped("dm-0", 253, 0, "LVM-root", &[&p3]);
        let disk = sys.check("22 1 253:0 / / rw - xfs /dev/mapper/rhel-root rw\n", &[], None);
        assert_eq!(disk.encrypted, Some(false), "{}", disk.how);
    }

    #[cfg(unix)]
    #[test]
    fn a_home_folder_on_another_plain_partition_is_not_encrypted() {
        let sys = FakeSys::new("home-plain");
        let (p2, p3) = nvme(&sys);
        sys.mapped("dm-0", 253, 0, "CRYPT-LUKS2-beef-luks-root", &[&p3]);
        let _ = p2;
        let mountinfo = "22 1 253:0 / / rw - ext4 /dev/mapper/luks-root rw\n23 22 259:2 / /home rw - ext4 /dev/nvme0n1p2 rw\n";
        let disk = sys.check(mountinfo, &[], Some("/home/ada"));
        assert_eq!(disk.encrypted, Some(false), "{}", disk.how);
        assert!(disk.how.starts_with("the home folder /home/ada is not on LUKS"), "{}", disk.how);
        // The same machine, with the home folder on the encrypted root.
        let disk = sys.check("22 1 253:0 / / rw - ext4 /dev/mapper/luks-root rw\n", &[], Some("/home/ada"));
        assert_eq!(disk.encrypted, Some(true), "{}", disk.how);
    }

    #[cfg(unix)]
    #[test]
    fn btrfs_counts_every_device_of_the_file_system() {
        // Fedora's encrypted install: btrfs subvolumes on LUKS. A second
        // device added to the file system without LUKS leaves part of it plain.
        let sys = FakeSys::new("btrfs");
        let (p2, p3) = nvme(&sys);
        let crypt = sys.mapped("dm-0", 253, 0, "CRYPT-LUKS2-aaaa-luks-aaaa", &[&p3]);
        let mountinfo = "22 1 0:30 /root / rw - btrfs /dev/mapper/luks-aaaa rw,subvol=/root\n23 22 0:31 /home /home rw - btrfs /dev/mapper/luks-aaaa rw,subvol=/home\n";
        sys.btrfs("4c3b0e4e-1111", &[&crypt]);
        let disk = sys.check(mountinfo, &[("/dev/mapper/luks-aaaa", (253, 0))], Some("/home/ada"));
        assert_eq!(disk.encrypted, Some(true), "{}", disk.how);
        sys.btrfs("4c3b0e4e-1111", &[&p2]);
        let disk = sys.check(mountinfo, &[("/dev/mapper/luks-aaaa", (253, 0))], Some("/home/ada"));
        assert_eq!(disk.encrypted, Some(false), "{}", disk.how);
        assert!(disk.how.contains("nvme0n1p2"), "{}", disk.how);
    }

    #[cfg(unix)]
    #[test]
    fn raid_needs_every_member_on_luks() {
        let sys = FakeSys::new("raid");
        let a = sys.device("pci0000:00/ata1/sda/sda1", 8, 1);
        let b = sys.device("pci0000:00/ata2/sdb/sdb1", 8, 17);
        let crypt_a = sys.mapped("dm-0", 253, 0, "CRYPT-LUKS2-a-luks-a", &[&a]);
        let crypt_b = sys.mapped("dm-1", 253, 1, "CRYPT-LUKS2-b-luks-b", &[&b]);
        let md = sys.device("virtual/block/md0", 9, 0);
        sys.beneath(&md, &[&crypt_a, &crypt_b]);
        let disk = sys.check("22 1 9:0 / / rw - ext4 /dev/md0 rw\n", &[], None);
        assert_eq!(disk.encrypted, Some(true), "{}", disk.how);
        let md1 = sys.device("virtual/block/md1", 9, 1);
        sys.beneath(&md1, &[&crypt_a, &b]);
        let disk = sys.check("22 1 9:1 / / rw - ext4 /dev/md1 rw\n", &[], None);
        assert_eq!(disk.encrypted, Some(false), "{}", disk.how);
    }

    #[cfg(unix)]
    #[test]
    fn what_hx_cannot_follow_is_unknown_never_a_guess() {
        let sys = FakeSys::new("unknown");
        let (p2, p3) = nvme(&sys);
        // ZFS, an overlay, a network file system: no disk to follow.
        for line in ["22 1 0:25 / / rw - zfs rpool/ROOT/ubuntu rw\n", "22 1 0:40 / / rw - overlay overlay rw\n", "22 1 0:51 / / rw - nfs4 server:/export rw\n"] {
            let disk = sys.check(line, &[], None);
            assert_eq!((disk.encrypted, disk.encryption), (None, None), "{}", disk.how);
        }
        // dm-crypt that is not LUKS: encrypted, but not what the check asks.
        sys.mapped("dm-5", 253, 5, "CRYPT-PLAIN-root", &[&p2]);
        assert_eq!(sys.check("22 1 253:5 / / rw - ext4 /dev/mapper/root rw\n", &[], None).encrypted, None);
        // A device-mapper device with no uuid says nothing of what it is.
        sys.mapped("dm-6", 253, 6, "", &[&p3]);
        assert_eq!(sys.check("22 1 253:6 / / rw - ext4 /dev/dm-6 rw\n", &[], None).encrypted, None);
        // A device /sys does not have.
        assert_eq!(sys.check("22 1 8:99 / / rw - ext4 /dev/sdz9 rw\n", &[], None).encrypted, None);
        // No mount at all.
        assert_eq!(sys.check("", &[], None).encrypted, None);
        // A plain device anywhere beneath still says not encrypted.
        let disk = sys.check("22 1 259:3 / / rw - ext4 /dev/nvme0n1p3 rw\n23 22 0:51 / /home rw - nfs4 server:/home rw\n", &[], Some("/home/ada"));
        assert_eq!(disk.encrypted, Some(false), "{}", disk.how);
    }

    #[cfg(unix)]
    #[test]
    fn a_loop_device_is_read_through_its_file() {
        // / on a loop device whose file sits on LUKS (an image on an
        // encrypted disk), and one whose file sits on a plain disk.
        let sys = FakeSys::new("loop");
        let (p2, p3) = nvme(&sys);
        sys.mapped("dm-0", 253, 0, "CRYPT-LUKS2-cafe-luks-cafe", &[&p3]);
        let loop0 = sys.device("virtual/block/loop0", 7, 0);
        std::fs::create_dir_all(loop0.join("loop")).unwrap();
        std::fs::write(loop0.join("loop/backing_file"), "/data/root.img\n").unwrap();
        let _ = p2;
        let on_luks = "22 1 7:0 / / rw - ext4 /dev/loop0 rw\n23 22 253:0 / /data rw - ext4 /dev/mapper/luks-cafe rw\n";
        let disk = sys.check(on_luks, &[], None);
        assert_eq!(disk.encrypted, Some(true), "{}", disk.how);
        let on_plain = "22 1 7:0 / / rw - ext4 /dev/loop0 rw\n23 22 259:2 / /data rw - ext4 /dev/nvme0n1p2 rw\n";
        assert_eq!(sys.check(on_plain, &[], None).encrypted, Some(false));
        std::fs::write(loop0.join("loop/backing_file"), "/data/root.img (deleted)\n").unwrap();
        assert_eq!(sys.check(on_luks, &[], None).encrypted, None);
    }

    #[cfg(unix)]
    #[test]
    fn a_device_that_loops_back_on_itself_is_unknown() {
        let sys = FakeSys::new("cycle");
        let loop0 = sys.device("virtual/block/loop0", 7, 0);
        std::fs::create_dir_all(loop0.join("loop")).unwrap();
        std::fs::write(loop0.join("loop/backing_file"), "/root.img\n").unwrap();
        let disk = sys.check("22 1 7:0 / / rw - ext4 /dev/loop0 rw\n", &[], None);
        assert_eq!(disk.encrypted, None, "{}", disk.how);
    }

    #[test]
    fn the_mount_holding_a_path_is_the_deepest_and_last() {
        let mounts = parse_mountinfo(
            "1 0 8:1 / / rw - ext4 /dev/sda1 rw\n2 1 8:2 / /home rw - ext4 /dev/sda2 rw\n3 2 8:3 / /home/ada/code rw - ext4 /dev/sda3 rw\n4 1 8:4 / /home rw - ext4 /dev/sda4 rw\n5 1 8:5 / /homework rw - ext4 /dev/sda5 rw\n",
        );
        let none = |_: &str| -> Option<(u32, u32)> { None };
        let same = |p: &str| Some(p.to_string());
        let disks = Disks { sys: std::path::Path::new("/nonexistent"), mounts: &mounts, device_of: &none, canonical: &same };
        let source = |p: &str| disks.mount_of(p).map(|m| m.source.clone());
        assert_eq!(source("/etc").as_deref(), Some("/dev/sda1"));
        // /home was mounted twice: the later mount hides the first.
        assert_eq!(source("/home/ada").as_deref(), Some("/dev/sda4"));
        assert_eq!(source("/home").as_deref(), Some("/dev/sda4"));
        assert_eq!(source("/home/ada/code/x").as_deref(), Some("/dev/sda3"));
        assert_eq!(source("/homework/a").as_deref(), Some("/dev/sda5"));
    }

    /// The disks a CI runner builds for this check (LUKS on loop devices,
    /// LVM on LUKS, btrfs on LUKS and on a plain device), read for real.
    /// The workflow sets them up and names their mount points.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "needs the LUKS disks the CI workflow builds"]
    fn real_luks_disks_are_read() {
        let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
        let mounts = parse_mountinfo(&mountinfo);
        let device_of = |path: &str| {
            use std::os::unix::fs::{FileTypeExt, MetadataExt};
            let md = std::fs::metadata(path).ok()?;
            md.file_type().is_block_device().then(|| (dev_major(md.rdev()), dev_minor(md.rdev())))
        };
        let canonical = |path: &str| std::fs::canonicalize(path).ok().map(|p| p.to_string_lossy().into_owned());
        let disks = Disks { sys: std::path::Path::new("/sys"), mounts: &mounts, device_of: &device_of, canonical: &canonical };
        let mut checked = 0;
        for (var, want) in [
            ("HX_TEST_LUKS2", Some(true)),
            ("HX_TEST_LVM_ON_LUKS1", Some(true)),
            ("HX_TEST_BTRFS_ON_LUKS", Some(true)),
            ("HX_TEST_BTRFS_HALF_ON_LUKS", Some(false)),
            ("HX_TEST_LOOP_ON_PLAIN", Some(false)),
            ("HX_TEST_PLAIN_DM_CRYPT", None),
        ] {
            let Ok(dir) = std::env::var(var) else { continue };
            let found = disks.path(&canonical(&dir).unwrap(), 0);
            println!("{} ({}): {:?}", var, dir, found);
            match want {
                Some(encrypted) => assert_eq!(found.as_ref().map(|f| f.encrypted).ok(), Some(encrypted), "{}: {:?}", var, found),
                None => assert!(found.is_err(), "{}: {:?}", var, found),
            }
            checked += 1;
        }
        assert_eq!(checked, 6, "the workflow names six disks");
    }

    /// BitLocker volumes a Windows CI runner builds (one on, one suspended,
    /// one never encrypted), read by both of hx's reads. The workflow runs
    /// this once as its administrator and once as a standard user. The
    /// shell's property gives a standard user's process on the runner no
    /// value (`HX_TEST_SHELL_MAY_BE_SILENT`): it may stay silent, which hx
    /// reads as cannot tell, but it may never answer wrong.
    #[cfg(windows)]
    #[test]
    #[ignore = "needs the BitLocker volumes the CI workflow builds"]
    fn real_bitlocker_volumes_are_read() {
        let shell_may_be_silent = std::env::var_os("HX_TEST_SHELL_MAY_BE_SILENT").is_some();
        let mut checked = 0;
        for (var, want) in [("HX_TEST_BITLOCKER_ON", true), ("HX_TEST_BITLOCKER_SUSPENDED", false), ("HX_TEST_BITLOCKER_OFF", false)] {
            let Ok(drive) = std::env::var(var) else { continue };
            let library = system::fve_flags(&drive).map(|f| (f, bitlocker_from_fve_flags(f)));
            let shell = system::shell_value(&drive).map(|v| (v, bitlocker_from_shell_value(v)));
            let disk = system::bitlocker(&drive);
            println!("{} ({}): library {:?}, shell {:?}, read {:?}: {}", var, drive, library, shell, disk.encrypted, disk.how);
            assert_eq!(library.as_ref().ok().and_then(|l| l.1).map(|s| s.0), Some(want), "{}: the library read {:?}", var, library);
            match &shell {
                Ok((value, state)) => assert_eq!(state.map(|s| s.0), Some(want), "{}: the shell's property is {}", var, value),
                Err(why) => assert!(shell_may_be_silent, "{}: the shell gave no answer: {}", var, why),
            }
            assert_eq!(disk.encrypted, Some(want), "{}", disk.how);
            checked += 1;
        }
        assert_eq!(checked, 3, "the workflow names three volumes");
    }

    /// The shell knows the BitLocker property by its name, under the key
    /// Explorer uses.
    #[cfg(windows)]
    #[test]
    fn the_shell_knows_the_bitlocker_property() {
        let key = system::shell_key().expect("System.Volume.BitLockerProtection");
        assert_eq!(key, (0x2d15_a9a1, 0xa556, 0x4189, [0x91, 0xad, 0x02, 0x74, 0x58, 0xf1, 0x1a, 0x07], 1717));
    }
}
