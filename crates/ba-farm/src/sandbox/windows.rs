//! Windows render-child containment.
//!
//! A render child is only acceptable when the host can prove, before any peer data is opened, that
//! the process cannot reach anything the job did not explicitly hand it. This module builds that
//! boundary from Windows primitives and never falls back to a desktop process:
//!
//! * one per-job **AppContainer** with an empty capability list (no network, no user data) on top
//!   of a **restricted logon token**,
//! * a **kill-on-close Job Object** with user-CPU time, memory and active-process limits,
//!   assigned atomically at process creation,
//! * a private runtime copy (`runtime\bin` plus the adjacent `..\lib\5.3` Blender root) and a
//!   private scene copy, with explicit DACLs naming the user and the AppContainer SID,
//! * a private output and scratch tree with a **low mandatory integrity label**, so only that tree
//!   is writable by the low-integrity child,
//! * an inherited stdin pipe and a `NUL` stdout/stderr handle selected by
//!   `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, with a cleared fixed environment,
//! * a private non-interactive window station for the runtime's USER32 dependency.
//!
//! Every proof is repeated in [`child_paths`] inside the child before Blender loads. The frame is
//! written only in the private tree and copied into the caller's empty output directory by
//! [`Job::try_wait`] after a successful exit, so caller files never carry an AppContainer ACE.
//!
//! A retained GPU child ([`Job::spawn_retained`]) is the same boundary with one more inherited
//! handle: the write end of a private reply pipe. It renders further units of its one sealed
//! scene. Each frame is returned by [`Job::take_frame`] as bytes, read through a handle that
//! denies write sharing and deleted through that same handle. Nothing is copied to the caller.
//! [`Job::health`] re-reads the certified limits and reports a child that exited (by its process
//! handle, not its pipes) or is near its CPU or memory budget; such a child is never reused.

use std::ffi::{OsString, c_void};
use std::fs::File;
use std::io::{self, Read, Write};
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::ptr;

use anyhow::{Context, Result, anyhow, bail, ensure};
use windows_sys::Win32::Foundation as f;
use windows_sys::Win32::Security as sec;
use windows_sys::Win32::Security::Authorization as auth;
use windows_sys::Win32::Security::Isolation as iso;
use windows_sys::Win32::Storage::FileSystem as files;
use windows_sys::Win32::System::JobObjects as jobapi;
use windows_sys::Win32::System::LibraryLoader as loader;
use windows_sys::Win32::System::Pipes as pipes;
use windows_sys::Win32::System::Threading as thr;

use crate::Device;

mod desktop;

const CPU_TIME_LIMIT_100NS: i64 = 3_600 * 10_000_000;
const ACTIVE_PROCESSES: u32 = 8;
const LOW_INTEGRITY_RID: u32 = 0x1000;
const MANDATORY_NO_WRITE_UP: u32 = 1;
const APP_CONTAINER_PREFIX: &str = "baku.farm.render.";
const IN_DIR: &str = "in";
const OUT_DIR: &str = "out";
const SCENE_NAME: &str = "scene.blend";
const RUNTIME_DIR: &str = "runtime";
const BIN_DIR: &str = "bin";
const LIB_DIR: &str = "lib";
const BLENDER_VERSION: &str = "5.3";
const BAKU_DLL: &str = "baku.dll";
const JOBS_DIR: &str = "jobs";
const HOME_DIR: &str = "home";
const TEMP_DIR: &str = "temp";
const COPY_BUFFER: usize = 1 << 20;
/// Inheritable ACE flags for private directories.
const INHERIT: u32 = sec::CONTAINER_INHERIT_ACE | sec::OBJECT_INHERIT_ACE;
/// `FILE_TRAVERSE`: the only right the AppContainer gets on the job root itself.
const TRAVERSE: u32 = 0x0000_0020;
/// `DELETE`: lets the child replace its own frame in the private output directory.
const DELETE: u32 = 0x0001_0000;
const ALLOWED_ENV: &[&str] = &[
    "APPDATA",
    "BAKU_LIB_DIR",
    "LOCALAPPDATA",
    "PATH",
    "SYSTEMROOT",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "WINDIR",
];

/// Candidates for the same restricted AppContainer. Worker credit requires a
/// successful contained reference render on the exact requested device.
pub fn available(device: Device) -> bool {
    matches!(
        device,
        Device::Cpu | Device::Optix | Device::Cuda | Device::Hip | Device::Oneapi
    )
}

/// Opens the child's `out\frame.png` through an anchored, no-follow handle.
///
/// `output` must be absolute. The directory and the file must be plain, single-link objects and
/// the size is capped at [`super::MAX_OUTPUT_BYTES`].
pub fn open_frame(output: &Path) -> Result<(File, u64)> {
    open_frame_as(output, f::GENERIC_READ)
}

/// [`open_frame`] with extra access. The share mode is always read-only, so the open fails while
/// any writer exists and no writer can open the file while this handle is live.
fn open_frame_as(output: &Path, access: u32) -> Result<(File, u64)> {
    ensure!(
        output.is_absolute(),
        "output directory must be absolute: {}",
        output.display()
    );
    let dir = open_handle(
        output,
        files::FILE_READ_ATTRIBUTES | files::READ_CONTROL,
        files::FILE_SHARE_READ | files::FILE_SHARE_WRITE | files::FILE_SHARE_DELETE,
        files::OPEN_EXISTING,
        files::FILE_FLAG_BACKUP_SEMANTICS | files::FILE_FLAG_OPEN_REPARSE_POINT,
    )
    .with_context(|| format!("opening output directory {}", output.display()))?;
    let info = handle_info(&dir)?;
    ensure!(
        info.dwFileAttributes & files::FILE_ATTRIBUTE_DIRECTORY != 0,
        "{} is not a directory",
        output.display()
    );
    ensure!(
        !is_reparse(info.dwFileAttributes),
        "{} is a reparse point",
        output.display()
    );

    let path = output.join(super::FRAME_FILE);
    let file = open_handle(
        &path,
        access,
        files::FILE_SHARE_READ,
        files::OPEN_EXISTING,
        files::FILE_FLAG_OPEN_REPARSE_POINT,
    )
    .with_context(|| format!("opening {}", path.display()))?;
    let info = handle_info(&file)?;
    ensure!(
        !is_reparse(info.dwFileAttributes),
        "{} is a reparse point",
        path.display()
    );
    ensure!(
        info.dwFileAttributes & files::FILE_ATTRIBUTE_DIRECTORY == 0,
        "{} is a directory",
        path.display()
    );
    ensure!(
        info.nNumberOfLinks == 1,
        "{} is not a single-link regular file",
        path.display()
    );
    let size = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
    ensure!(
        size > 0 && size <= super::MAX_OUTPUT_BYTES,
        "frame has an invalid size: {size} bytes"
    );
    Ok((file, size))
}

fn is_reparse(attributes: u32) -> bool {
    attributes & files::FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn wide(path: &Path) -> io::Result<Vec<u16>> {
    let mut units: Vec<u16> = path.as_os_str().encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} contains a NUL character", path.display()),
        ));
    }
    units.push(0);
    Ok(units)
}

fn wide_str(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn last(what: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("{what}: {}", io::Error::last_os_error())
}

fn check(ok: i32, what: impl std::fmt::Display) -> Result<()> {
    if ok == 0 { Err(last(what)) } else { Ok(()) }
}

fn handle_info(file: &File) -> Result<files::BY_HANDLE_FILE_INFORMATION> {
    let mut info = files::BY_HANDLE_FILE_INFORMATION::default();
    check(
        unsafe { files::GetFileInformationByHandle(file.as_raw_handle(), &mut info) },
        "inspecting a private file handle",
    )?;
    Ok(info)
}

fn attributes(path: &Path) -> Result<u32> {
    let name = wide(path)?;
    let attributes = unsafe { files::GetFileAttributesW(name.as_ptr()) };
    if attributes == u32::MAX {
        return Err(last(format!("inspecting {}", path.display())));
    }
    Ok(attributes)
}

fn open_handle(
    path: &Path,
    access: u32,
    share: u32,
    disposition: u32,
    flags: u32,
) -> io::Result<File> {
    let name = wide(path)?;
    let handle = unsafe {
        files::CreateFileW(
            name.as_ptr(),
            access,
            share,
            ptr::null(),
            disposition,
            flags,
            ptr::null_mut(),
        )
    };
    if handle == f::INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_handle(handle) })
}

/// Owns one kernel handle until it is dropped or taken.
struct Owned(f::HANDLE);

impl Owned {
    fn take(mut self) -> f::HANDLE {
        let handle = self.0;
        self.0 = ptr::null_mut();
        handle
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != f::INVALID_HANDLE_VALUE {
            // SAFETY: the handle is owned by this guard and closed exactly once.
            unsafe { f::CloseHandle(self.0) };
        }
    }
}

/// Removes a partially staged job tree unless it is disarmed on success.
struct RootGuard {
    path: PathBuf,
    armed: bool,
}

impl RootGuard {
    fn new(path: PathBuf) -> Result<Self> {
        std::fs::create_dir(&path)
            .with_context(|| format!("create the private render job {}", path.display()))?;
        Ok(Self { path, armed: true })
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RootGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// An owned, DWORD-aligned copy of a SID.
struct Sid {
    words: Vec<u32>,
    length: usize,
}

impl Sid {
    fn from_psid(psid: sec::PSID) -> Result<Self> {
        ensure!(!psid.is_null(), "a security principal has no SID");
        // SAFETY: the caller passed a valid SID.
        let length = unsafe { sec::GetLengthSid(psid) } as usize;
        ensure!(length >= 8, "a SID is only {length} bytes long");
        let mut words: Vec<u32> = vec![0; length.div_ceil(4)];
        // SAFETY: the destination is at least `length` bytes and the source is a valid SID.
        check(
            unsafe { sec::CopySid(length as u32, words.as_mut_ptr().cast::<c_void>(), psid) },
            "copy a security identifier",
        )?;
        Ok(Self { words, length })
    }

    fn as_ptr(&self) -> sec::PSID {
        self.words.as_ptr().cast::<c_void>().cast_mut()
    }

    fn same(&self, other: &Sid) -> bool {
        self.length == other.length
            && (unsafe { sec::EqualSid(self.as_ptr(), other.as_ptr()) }) != 0
    }

    fn text(&self) -> String {
        let mut raw: *mut u16 = ptr::null_mut();
        // SAFETY: the SID is valid and `raw` receives a LocalAlloc string we free.
        let converted = unsafe { auth::ConvertSidToStringSidW(self.as_ptr(), &mut raw) };
        if converted == 0 || raw.is_null() {
            return "an unknown security principal".to_owned();
        }
        let text = raw.cast::<u16>();
        let mut length = 0usize;
        // SAFETY: `text` is a NUL-terminated string of at most 256 units.
        while length < 256 && unsafe { *text.add(length) } != 0 {
            length += 1;
        }
        // SAFETY: `text` holds `length` UTF-16 units before the terminating NUL.
        let value = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, length) });
        // SAFETY: the string was allocated by the SID API for this process.
        unsafe { f::LocalFree(raw.cast::<c_void>()) };
        value
    }
}

fn check_status(code: u32, what: impl std::fmt::Display) -> Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(anyhow!(
            "{what}: {}",
            io::Error::from_raw_os_error(code as i32)
        ))
    }
}

/// Replaces an object's DACL with the given explicit, protected entries.
fn set_dacl(path: &Path, entries: &[(&Sid, u32, u32)]) -> Result<()> {
    let name = wide(path)?;
    let mut bytes = size_of::<sec::ACL>();
    for (sid, _, _) in entries {
        // SAFETY: every SID here was produced by `Sid::from_psid`.
        let length = unsafe { sec::GetLengthSid(sid.as_ptr()) } as usize;
        bytes += size_of::<sec::ACCESS_ALLOWED_ACE>() - size_of::<u32>() + length;
    }
    let mut acl: Vec<u32> = vec![0; bytes.div_ceil(4)];
    let acl = acl.as_mut_ptr().cast::<sec::ACL>();
    let limit = bytes as u32;
    check(
        unsafe { sec::InitializeAcl(acl, limit, sec::ACL_REVISION) },
        format!("initialize the private ACL for {}", path.display()),
    )?;
    for (sid, mask, flags) in entries {
        check(
            unsafe {
                sec::AddAccessAllowedAceEx(acl, sec::ACL_REVISION, *flags, *mask, sid.as_ptr())
            },
            format!("add an ACL entry for {}", path.display()),
        )?;
    }
    let status = unsafe {
        auth::SetNamedSecurityInfoW(
            name.as_ptr(),
            auth::SE_FILE_OBJECT,
            sec::DACL_SECURITY_INFORMATION | sec::PROTECTED_DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            acl,
            ptr::null(),
        )
    };
    check_status(
        status,
        format!("restrict {} to its job principals", path.display()),
    )
}

/// Sets the object's mandatory label to Low, inheritable to new children.
///
/// The mandatory label is deliberately not part of the audit SACL and does not need
/// `SeSecurityPrivilege`, so an ordinary user process can mark its own private tree.
fn set_low_label(path: &Path) -> Result<()> {
    let name = wide(path)?;
    let low = low_label_sid()?;
    // SAFETY: `low` is a valid SID.
    let sid_length = unsafe { sec::GetLengthSid(low.as_ptr()) } as usize;
    let bytes = size_of::<sec::ACL>() + size_of::<sec::SYSTEM_MANDATORY_LABEL_ACE>()
        - size_of::<u32>()
        + sid_length;
    let mut acl: Vec<u32> = vec![0; bytes.div_ceil(4)];
    let acl = acl.as_mut_ptr().cast::<sec::ACL>();
    let limit = bytes as u32;
    check(
        unsafe { sec::InitializeAcl(acl, limit, sec::ACL_REVISION) },
        format!("initialize the integrity label for {}", path.display()),
    )?;
    check(
        unsafe {
            sec::AddMandatoryAce(
                acl,
                sec::ACL_REVISION,
                INHERIT,
                MANDATORY_NO_WRITE_UP,
                low.as_ptr(),
            )
        },
        format!("label {} as low integrity", path.display()),
    )?;
    let status = unsafe {
        auth::SetNamedSecurityInfoW(
            name.as_ptr(),
            auth::SE_FILE_OBJECT,
            sec::LABEL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null(),
            acl,
        )
    };
    check_status(status, format!("label {} as low integrity", path.display()))
}

fn low_label_sid() -> Result<Sid> {
    let mut buffer = [0u32; (sec::SECURITY_MAX_SID_SIZE as usize).div_ceil(4)];
    let mut length = (buffer.len() * 4) as u32;
    check(
        unsafe {
            sec::CreateWellKnownSid(
                sec::WinLowLabelSid,
                ptr::null_mut(),
                buffer.as_mut_ptr().cast::<c_void>(),
                &mut length,
            )
        },
        "create the low integrity label SID",
    )?;
    Sid::from_psid(buffer.as_mut_ptr().cast::<c_void>())
}

fn open_process_token(process: f::HANDLE, access: u32) -> Result<Owned> {
    let mut token: f::HANDLE = ptr::null_mut();
    check(
        unsafe { thr::OpenProcessToken(process, access, &mut token) },
        "open a process token",
    )?;
    ensure!(!token.is_null(), "the process token is null");
    Ok(Owned(token))
}

fn token_sid(token: f::HANDLE, class: i32) -> Result<Sid> {
    let mut needed = 0u32;
    // The measuring call always fails and fills in the required length.
    let _ = unsafe { sec::GetTokenInformation(token, class, ptr::null_mut(), 0, &mut needed) };
    ensure!(
        needed as usize >= 2 * size_of::<usize>(),
        "the token reports no SID"
    );
    let mut buffer: Vec<u64> = vec![0; (needed as usize).div_ceil(8)];
    check(
        unsafe {
            sec::GetTokenInformation(
                token,
                class,
                buffer.as_mut_ptr().cast::<c_void>(),
                needed,
                &mut needed,
            )
        },
        "read a token SID",
    )?;
    // SAFETY: the token API filled a pointer-aligned structure of the requested class.
    let psid = match class {
        sec::TokenOwner => unsafe { (*buffer.as_ptr().cast::<sec::TOKEN_OWNER>()).Owner },
        sec::TokenUser => unsafe { (*buffer.as_ptr().cast::<sec::TOKEN_USER>()).User.Sid },
        _ => bail!("unexpected token information class {class}"),
    };
    Sid::from_psid(psid)
}

fn token_u32(token: f::HANDLE, class: i32) -> Result<u32> {
    let mut value = 0u32;
    let mut returned = 0u32;
    check(
        unsafe {
            sec::GetTokenInformation(
                token,
                class,
                (&mut value as *mut u32).cast::<c_void>(),
                size_of::<u32>() as u32,
                &mut returned,
            )
        },
        "read a token flag",
    )?;
    Ok(value)
}

fn token_group_list(token: f::HANDLE) -> Result<Vec<(Sid, u32)>> {
    const TOKEN_GROUPS_CLASS: i32 = sec::TokenGroups;
    let mut needed = 0u32;
    let _ = unsafe {
        sec::GetTokenInformation(token, TOKEN_GROUPS_CLASS, ptr::null_mut(), 0, &mut needed)
    };
    ensure!(
        needed as usize >= size_of::<sec::TOKEN_GROUPS>(),
        "the token reports no group list (needed {needed})"
    );
    let mut buffer: Vec<u64> = vec![0; (needed as usize).div_ceil(8)];
    check(
        unsafe {
            sec::GetTokenInformation(
                token,
                TOKEN_GROUPS_CLASS,
                buffer.as_mut_ptr().cast::<c_void>(),
                needed,
                &mut needed,
            )
        },
        "read the token group list",
    )?;
    // SAFETY: the token API filled a pointer-aligned TOKEN_GROUPS followed by its array.
    let groups = unsafe { &*buffer.as_ptr().cast::<sec::TOKEN_GROUPS>() };
    let mut result = Vec::new();
    for index in 0..groups.GroupCount as usize {
        // SAFETY: the array holds GroupCount entries.
        let entry = unsafe { &*groups.Groups.as_ptr().add(index) };
        result.push((Sid::from_psid(entry.Sid)?, entry.Attributes));
    }
    Ok(result)
}

fn token_groups(token: f::HANDLE, class: i32) -> Result<u32> {
    let mut needed = 0u32;
    let measured =
        unsafe { sec::GetTokenInformation(token, class, ptr::null_mut(), 0, &mut needed) };
    if measured != 0 || (needed as usize) < size_of::<sec::TOKEN_GROUPS>() {
        // A token without capabilities reports success (or no size) and needs no buffer.
        return Ok(0);
    }
    let mut buffer: Vec<u64> = vec![0; (needed as usize).div_ceil(8)];
    check(
        unsafe {
            sec::GetTokenInformation(
                token,
                class,
                buffer.as_mut_ptr().cast::<c_void>(),
                needed,
                &mut needed,
            )
        },
        "read a token group list",
    )?;
    // SAFETY: the token API filled a pointer-aligned TOKEN_GROUPS.
    let groups = unsafe { &*buffer.as_ptr().cast::<sec::TOKEN_GROUPS>() };
    Ok(groups.GroupCount)
}

fn token_app_sid(token: f::HANDLE) -> Result<Sid> {
    let mut needed = 0u32;
    let class = sec::TokenAppContainerSid;
    let _ = unsafe { sec::GetTokenInformation(token, class, ptr::null_mut(), 0, &mut needed) };
    ensure!(
        needed as usize >= size_of::<usize>(),
        "the token reports no AppContainer SID"
    );
    let mut buffer: Vec<u64> = vec![0; (needed as usize).div_ceil(8)];
    check(
        unsafe {
            sec::GetTokenInformation(
                token,
                class,
                buffer.as_mut_ptr().cast::<c_void>(),
                needed,
                &mut needed,
            )
        },
        "read the token AppContainer SID",
    )?;
    // SAFETY: the token API filled a pointer-aligned TOKEN_APPCONTAINER_INFORMATION.
    let info = unsafe {
        &*buffer
            .as_ptr()
            .cast::<sec::TOKEN_APPCONTAINER_INFORMATION>()
    };
    Sid::from_psid(info.TokenAppContainer)
}

fn token_integrity_rid(token: f::HANDLE) -> Result<u32> {
    let mut needed = 0u32;
    let class = sec::TokenIntegrityLevel;
    let _ = unsafe { sec::GetTokenInformation(token, class, ptr::null_mut(), 0, &mut needed) };
    ensure!(
        needed as usize >= size_of::<sec::TOKEN_MANDATORY_LABEL>(),
        "the token reports no integrity label"
    );
    let mut buffer: Vec<u64> = vec![0; (needed as usize).div_ceil(8)];
    check(
        unsafe {
            sec::GetTokenInformation(
                token,
                class,
                buffer.as_mut_ptr().cast::<c_void>(),
                needed,
                &mut needed,
            )
        },
        "read the token integrity label",
    )?;
    // SAFETY: the token API filled a pointer-aligned TOKEN_MANDATORY_LABEL.
    let label = unsafe { &*buffer.as_ptr().cast::<sec::TOKEN_MANDATORY_LABEL>() };
    let sid = label.Label.Sid;
    ensure!(!sid.is_null(), "the token integrity label has no SID");
    // SAFETY: the label SID is valid.
    let count = unsafe { *sec::GetSidSubAuthorityCount(sid) } as u32;
    ensure!(count > 0, "the token integrity label has no subauthority");
    // SAFETY: the last subauthority index exists.
    Ok(unsafe { *sec::GetSidSubAuthority(sid, count - 1) })
}

/// A restricted token, or the LUA equivalent: every administrators group is deny-only.
fn restricted_or_lua(token: f::HANDLE) -> Result<bool> {
    if token_u32(token, sec::TokenIsRestricted)? != 0 {
        return Ok(true);
    }
    let administrators = builtin_administrators_sid()?;
    for (sid, attributes) in token_group_list(token)? {
        if sid.same(&administrators) {
            // 0x10 is SE_GROUP_USE_FOR_DENY_ONLY, the LUA deny-only marker.
            return Ok(attributes & 0x10 != 0);
        }
    }
    Ok(true)
}

fn builtin_administrators_sid() -> Result<Sid> {
    let mut buffer = [0u32; (sec::SECURITY_MAX_SID_SIZE as usize).div_ceil(4)];
    let mut length = (buffer.len() * 4) as u32;
    check(
        unsafe {
            sec::CreateWellKnownSid(
                sec::WinBuiltinAdministratorsSid,
                ptr::null_mut(),
                buffer.as_mut_ptr().cast::<c_void>(),
                &mut length,
            )
        },
        "create the administrators SID",
    )?;
    Sid::from_psid(buffer.as_mut_ptr().cast::<c_void>())
}

fn process_user() -> Result<Sid> {
    let token = open_process_token(unsafe { thr::GetCurrentProcess() }, sec::TOKEN_QUERY)?;
    token_sid(token.0, sec::TokenUser)
}

fn restricted_token() -> Result<Owned> {
    let token = open_process_token(
        unsafe { thr::GetCurrentProcess() },
        sec::TOKEN_QUERY | sec::TOKEN_DUPLICATE | sec::TOKEN_ASSIGN_PRIMARY,
    )?;
    let mut out: f::HANDLE = ptr::null_mut();
    let flags = sec::DISABLE_MAX_PRIVILEGE | sec::LUA_TOKEN;
    check(
        unsafe {
            sec::CreateRestrictedToken(
                token.0,
                flags,
                0,
                ptr::null(),
                0,
                ptr::null(),
                0,
                ptr::null(),
                &mut out,
            )
        },
        "create the restricted logon token",
    )?;
    ensure!(!out.is_null(), "the restricted token is null");
    Ok(Owned(out))
}

fn app_container_sid() -> Result<Sid> {
    let name = format!(
        "{APP_CONTAINER_PREFIX}{}",
        hex::encode(crate::random::<8>())
    );
    let name = wide_str(&name);
    let mut psid: sec::PSID = ptr::null_mut();
    let result =
        unsafe { iso::DeriveAppContainerSidFromAppContainerName(name.as_ptr(), &mut psid) };
    ensure!(
        result >= 0 && !psid.is_null(),
        "derive the per-job AppContainer SID (0x{result:08x})"
    );
    let sid = Sid::from_psid(psid)?;
    // SAFETY: the derived SID is owned by this process.
    unsafe { sec::FreeSid(psid) };
    Ok(sid)
}

fn create_job(memory_limit: usize) -> Result<Owned> {
    let job = unsafe { jobapi::CreateJobObjectW(ptr::null(), ptr::null()) };
    ensure!(!job.is_null(), "create the render job object");
    let job = Owned(job);
    let mut limits = jobapi::JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = jobapi::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        | jobapi::JOB_OBJECT_LIMIT_PROCESS_MEMORY
        | jobapi::JOB_OBJECT_LIMIT_JOB_MEMORY
        | jobapi::JOB_OBJECT_LIMIT_JOB_TIME
        | jobapi::JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
    limits.BasicLimitInformation.PerJobUserTimeLimit = CPU_TIME_LIMIT_100NS;
    limits.BasicLimitInformation.ActiveProcessLimit = ACTIVE_PROCESSES;
    limits.ProcessMemoryLimit = memory_limit;
    limits.JobMemoryLimit = memory_limit;
    check(
        unsafe {
            jobapi::SetInformationJobObject(
                job.0,
                jobapi::JobObjectExtendedLimitInformation,
                (&limits as *const jobapi::JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast::<c_void>(),
                size_of::<jobapi::JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        },
        "set the render job limits",
    )?;
    Ok(job)
}

fn job_limits(job: f::HANDLE) -> Result<jobapi::JOBOBJECT_EXTENDED_LIMIT_INFORMATION> {
    let mut limits = jobapi::JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    check(
        unsafe {
            jobapi::QueryInformationJobObject(
                job,
                jobapi::JobObjectExtendedLimitInformation,
                (&mut limits as *mut jobapi::JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast::<c_void>(),
                size_of::<jobapi::JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                ptr::null_mut(),
            )
        },
        "read the render job limits",
    )?;
    Ok(limits)
}

fn active_processes(job: f::HANDLE) -> Result<u32> {
    Ok(accounting(job)?.ActiveProcesses)
}

fn accounting(job: f::HANDLE) -> Result<jobapi::JOBOBJECT_BASIC_ACCOUNTING_INFORMATION> {
    let mut info = jobapi::JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
    check(
        unsafe {
            jobapi::QueryInformationJobObject(
                job,
                jobapi::JobObjectBasicAccountingInformation,
                (&mut info as *mut jobapi::JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast::<c_void>(),
                size_of::<jobapi::JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                ptr::null_mut(),
            )
        },
        "read the render job accounting",
    )?;
    Ok(info)
}

/// A retained child may take another unit only while at least half of the job's certified
/// user-CPU budget is left. The limit itself is never raised; a spent lane is replaced.
fn cpu_headroom(total_user_100ns: i64) -> bool {
    total_user_100ns >= 0 && total_user_100ns.saturating_mul(2) < CPU_TIME_LIMIT_100NS
}

/// The job's committed-memory high-water mark must stay below 7/8 of its certified limit. A
/// lane that came closer could fail its next allocation mid-render; it is replaced instead.
fn memory_headroom(peak: usize, limit: usize) -> bool {
    (peak as u128) * 8 < (limit as u128) * 7
}

/// Between units, only a [`Health::Ready`] retained child may take another one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    /// Running, with CPU and memory headroom for another unit.
    Ready,
    /// Running, but its certified CPU or memory budget is nearly spent.
    Spent,
    /// Exited, killed or never started. `spent` reports a nearly exhausted budget, so a caller
    /// can tell a budget-related close from a failed unit. Neither is a successful unit.
    Exited { spent: bool },
}

fn ensure_job_limits(
    memory_limit: usize,
    limits: &jobapi::JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
) -> Result<()> {
    let flags = limits.BasicLimitInformation.LimitFlags;
    let required = jobapi::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        | jobapi::JOB_OBJECT_LIMIT_PROCESS_MEMORY
        | jobapi::JOB_OBJECT_LIMIT_JOB_MEMORY
        | jobapi::JOB_OBJECT_LIMIT_JOB_TIME
        | jobapi::JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
    ensure!(
        flags & required == required,
        "the render job is missing containment limits (0x{flags:08x})"
    );
    ensure!(
        limits.BasicLimitInformation.PerJobUserTimeLimit == CPU_TIME_LIMIT_100NS,
        "the render job CPU time limit is not the certified value"
    );
    ensure!(
        limits.BasicLimitInformation.ActiveProcessLimit == ACTIVE_PROCESSES,
        "the render job process limit is not the certified value"
    );
    ensure!(
        limits.ProcessMemoryLimit == memory_limit && limits.JobMemoryLimit == memory_limit,
        "the render job memory limit is not the certified value"
    );
    Ok(())
}

fn child_environment(root: &Path) -> Result<Vec<u16>> {
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_owned());
    let bin = root.join(RUNTIME_DIR).join(BIN_DIR);
    let lib = root.join(RUNTIME_DIR).join(LIB_DIR);
    let jobs = root.join(JOBS_DIR);
    let home = jobs.join(HOME_DIR);
    let temp = jobs.join(TEMP_DIR);
    let path = format!("{};{system_root}\\System32;{system_root}", bin.display());
    let entries = [
        ("APPDATA", home.join("AppData").join("Roaming")),
        ("BAKU_LIB_DIR", lib),
        ("LOCALAPPDATA", home.join("AppData").join("Local")),
        ("PATH", PathBuf::from(path)),
        ("SYSTEMROOT", PathBuf::from(system_root.clone())),
        ("TEMP", temp.clone()),
        ("TMP", temp),
        ("USERPROFILE", home),
        ("WINDIR", PathBuf::from(system_root)),
    ];
    let mut block: Vec<u16> = Vec::new();
    for (key, value) in entries {
        debug_assert!(ALLOWED_ENV.contains(&key));
        let entry = format!("{key}={}", value.display());
        block.extend(wide_str(&entry));
    }
    block.push(0);
    Ok(block)
}

/// Both trees copied for every cold job. Measure the installed generation
/// once, using the same reparse-point policy as copy_tree.
pub fn runtime_bytes(bin: &Path) -> Result<u64> {
    fn tree(dir: &Path) -> Result<u64> {
        ensure!(!is_reparse(attributes(dir)?), "invalid runtime directory");
        std::fs::read_dir(dir)?.try_fold(0u64, |total, entry| {
            let path = entry?.path();
            let attr = attributes(&path)?;
            ensure!(!is_reparse(attr), "invalid runtime entry");
            let size = if attr & files::FILE_ATTRIBUTE_DIRECTORY != 0 {
                tree(&path)?
            } else {
                std::fs::metadata(path)?.len()
            };
            total.checked_add(size).context("oversized runtime")
        })
    }
    let blender = bin
        .parent()
        .context("missing runtime root")?
        .join(LIB_DIR)
        .join(BLENDER_VERSION);
    tree(bin)?
        .checked_add(tree(&blender)?)
        .context("oversized runtime")
}

#[test]
fn runtime_measurement_includes_nested_blender_files() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join(BIN_DIR);
    let data = dir.path().join(LIB_DIR).join(BLENDER_VERSION).join("data");
    std::fs::create_dir(&bin).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(bin.join("baku.dll"), [1; 10]).unwrap();
    std::fs::write(data.join("resource"), [2; 23]).unwrap();
    assert_eq!(runtime_bytes(&bin).unwrap(), 33);
}

fn copy_tree(source: &Path, destination: &Path, buffer: &mut [u8]) -> Result<()> {
    let entries =
        std::fs::read_dir(source).with_context(|| format!("read {}", source.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("read {}", source.display()))?;
        let from = entry.path();
        let attributes = attributes(&from)?;
        ensure!(
            !is_reparse(attributes),
            "{} is a reparse point; refusing to stage it",
            from.display()
        );
        let to = destination.join(entry.file_name());
        if attributes & files::FILE_ATTRIBUTE_DIRECTORY != 0 {
            std::fs::create_dir(&to).with_context(|| format!("create {}", to.display()))?;
            copy_tree(&from, &to, buffer)?;
        } else {
            copy_file(&from, &to, buffer)?;
        }
    }
    Ok(())
}

fn copy_file(source: &Path, destination: &Path, buffer: &mut [u8]) -> Result<()> {
    let mut from = open_handle(
        source,
        f::GENERIC_READ,
        files::FILE_SHARE_READ | files::FILE_SHARE_WRITE | files::FILE_SHARE_DELETE,
        files::OPEN_EXISTING,
        files::FILE_FLAG_OPEN_REPARSE_POINT,
    )
    .with_context(|| format!("open {}", source.display()))?;
    let info = handle_info(&from)?;
    ensure!(
        !is_reparse(info.dwFileAttributes)
            && info.dwFileAttributes & files::FILE_ATTRIBUTE_DIRECTORY == 0,
        "{} is not a plain file",
        source.display()
    );
    let mut to = open_handle(
        destination,
        f::GENERIC_WRITE,
        0,
        files::CREATE_ALWAYS,
        files::FILE_ATTRIBUTE_NORMAL,
    )
    .with_context(|| format!("create {}", destination.display()))?;
    loop {
        let read = from
            .read(buffer)
            .with_context(|| format!("read {}", source.display()))?;
        if read == 0 {
            break;
        }
        to.write_all(&buffer[..read])
            .with_context(|| format!("write {}", destination.display()))?;
    }
    // Unbuffered writes are visible when the file closes. This private copy
    // is never recovered after a crash; the returned frame is synced separately.
    Ok(())
}

/// A self-contained `PROC_THREAD_ATTRIBUTE_LIST`.
struct AttributeList {
    _buffer: Vec<usize>,
    list: thr::LPPROC_THREAD_ATTRIBUTE_LIST,
}

impl AttributeList {
    fn new(count: u32) -> Result<Self> {
        let mut size = 0usize;
        // The measuring call always fails and fills in the required size.
        let _ =
            unsafe { thr::InitializeProcThreadAttributeList(ptr::null_mut(), count, 0, &mut size) };
        ensure!(size > 0, "the child attribute list has no size");
        let mut buffer: Vec<usize> = vec![0; size.div_ceil(size_of::<usize>())];
        let list = buffer.as_mut_ptr().cast::<c_void>();
        check(
            unsafe { thr::InitializeProcThreadAttributeList(list, count, 0, &mut size) },
            "initialize the child attribute list",
        )?;
        Ok(Self {
            _buffer: buffer,
            list,
        })
    }

    fn handles(&mut self, attribute: u32, handles: &[f::HANDLE]) -> Result<()> {
        // SAFETY: the caller holds both arrays until CreateProcessAsUserW returns.
        check(
            unsafe {
                thr::UpdateProcThreadAttribute(
                    self.list,
                    0,
                    attribute as usize,
                    handles.as_ptr().cast::<c_void>(),
                    std::mem::size_of_val(handles),
                    ptr::null_mut(),
                    ptr::null(),
                )
            },
            "set the child handle or job list",
        )
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        // SAFETY: the list was initialized and is destroyed exactly once.
        unsafe { thr::DeleteProcThreadAttributeList(self.list) };
    }
}

fn startup_info(list: &AttributeList, stdin: f::HANDLE, nul: f::HANDLE) -> thr::STARTUPINFOEXW {
    let mut info = thr::STARTUPINFOEXW::default();
    info.StartupInfo.cb = size_of::<thr::STARTUPINFOEXW>() as u32;
    info.StartupInfo.dwFlags = thr::STARTF_USESTDHANDLES;
    info.StartupInfo.hStdInput = stdin;
    info.StartupInfo.hStdOutput = nul;
    info.StartupInfo.hStdError = nul;
    info.lpAttributeList = list.list;
    info
}

fn command_line(exe: &Path, args: &[OsString]) -> Vec<u16> {
    let mut line = String::from("\"");
    line.push_str(&exe.to_string_lossy());
    line.push('"');
    for arg in args {
        line.push(' ');
        let text = arg.to_string_lossy();
        if text.contains(' ') {
            line.push('"');
            line.push_str(&text);
            line.push('"');
        } else {
            line.push_str(&text);
        }
    }
    wide_str(&line)
}

fn app_container_token(template: &Owned, app: &Sid) -> Result<Owned> {
    type Function = unsafe extern "system" fn(
        f::HANDLE,
        *const sec::SECURITY_CAPABILITIES,
        *mut f::HANDLE,
    ) -> i32;
    let module = unsafe { loader::GetModuleHandleW(wide_str("kernelbase.dll").as_ptr()) };
    ensure!(!module.is_null(), "kernelbase.dll is not loaded");
    let address =
        unsafe { loader::GetProcAddress(module, c"CreateAppContainerToken".as_ptr().cast::<u8>()) };
    let Some(address) = address else {
        bail!("CreateAppContainerToken is not available on this Windows version");
    };
    // SAFETY: this is the kernelbase entry point Chromium uses: the existing token, a
    // SECURITY_CAPABILITIES that names the package SID, and the new token handle.
    let function: Function = unsafe { std::mem::transmute(address) };
    let capabilities = sec::SECURITY_CAPABILITIES {
        AppContainerSid: app.as_ptr(),
        Capabilities: ptr::null_mut(),
        CapabilityCount: 0,
        Reserved: 0,
    };
    let mut out: f::HANDLE = ptr::null_mut();
    check(
        unsafe { function(template.0, &capabilities, &mut out) },
        "create the job AppContainer token",
    )?;
    ensure!(!out.is_null(), "the AppContainer token is null");
    Ok(Owned(out))
}

fn create_process_suspended(
    exe: &Path,
    args: &[OsString],
    staged: &mut Staged,
    cwd: &Path,
    // stdin, the NUL stdout/stderr handle and, for a retained child, its reply pipe.
    handles: &[f::HANDLE],
    token: &Owned,
    job: &Owned,
) -> Result<thr::PROCESS_INFORMATION> {
    ensure!(
        (2..=3).contains(&handles.len()),
        "unexpected inherited handle set"
    );
    let exe_name = wide(exe)?;
    let cwd_name = wide(cwd)?;
    let mut command = command_line(exe, args);
    let flags =
        thr::CREATE_SUSPENDED | thr::EXTENDED_STARTUPINFO_PRESENT | thr::CREATE_UNICODE_ENVIRONMENT;
    // Job membership is a creation attribute, *not* an inherited handle.
    // There must be no unassigned-process window if the broker dies.
    let jobs = [job.0];
    let mut list = AttributeList::new(2)?;
    list.handles(thr::PROC_THREAD_ATTRIBUTE_HANDLE_LIST, handles)?;
    list.handles(thr::PROC_THREAD_ATTRIBUTE_JOB_LIST, &jobs)?;
    let mut info = startup_info(&list, handles[0], handles[1]);
    info.StartupInfo.lpDesktop = staged.desktop.path.as_mut_ptr();
    let mut process = thr::PROCESS_INFORMATION::default();
    // SAFETY: every pointer is live for the call; the child starts suspended.
    let created = unsafe {
        thr::CreateProcessAsUserW(
            token.0,
            exe_name.as_ptr(),
            command.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            1,
            flags,
            staged.environment.as_ptr().cast::<c_void>(),
            cwd_name.as_ptr(),
            (&info as *const thr::STARTUPINFOEXW).cast::<thr::STARTUPINFOW>(),
            &mut process,
        )
    };
    if created == 0 {
        return Err(last(
            "start the contained render child in its AppContainer token",
        ));
    }
    Ok(process)
}

/// One certified render child: its process, job, pipe and private tree.
///
/// Dropping the value closes the Job Object first (killing the whole contained tree), waits for
/// the child and removes the private directory.
pub struct Job {
    _desktop: desktop::Desktop,
    job: f::HANDLE,
    process: f::HANDLE,
    thread: f::HANDLE,
    stdin: Option<f::HANDLE>,
    /// Read end of a retained child's reply pipe until [`Job::resume`] hands it out.
    replies: Option<f::HANDLE>,
    retained: bool,
    /// The certified job memory limit, rechecked before each retained unit.
    memory_limit: usize,
    root: PathBuf,
    private_out: PathBuf,
    output: PathBuf,
    #[allow(dead_code)] // verified again from the child in the containment tests
    app: Sid,
    pid: u32,
    exit: Option<u32>,
    started: bool,
}

// SAFETY: Windows kernel handles are process-wide objects usable from any thread.
unsafe impl Send for Job {}

impl Job {
    /// Starts one contained `--render-child` under a fresh per-job AppContainer.
    ///
    /// `exe` is the daemon to copy and run, `lib` its runtime `bin` directory (holding `baku.dll`,
    /// with the adjacent `..\lib\5.3` Blender root), `scene` one verified scene copy and `output` a
    /// fresh, empty directory that receives `frame.png` after a successful exit.
    pub fn spawn(
        exe: &Path,
        lib: &Path,
        scene: &Path,
        output: &Path,
        device: Device,
    ) -> Result<Self> {
        Self::launch(
            exe,
            &[OsString::from("--render-child")],
            lib,
            scene,
            output,
            device,
            false,
        )
    }

    /// Starts one contained GPU `--render-child --reply <handle>` that renders further units of
    /// the same sealed scene. It has the same token, job limits, private runtime and scene copy
    /// as [`Job::spawn`]. The only addition is the inherited write end of a private reply pipe,
    /// whose value is the final argument. Use [`Job::resume`], never [`Job::start`].
    pub fn spawn_retained(
        exe: &Path,
        lib: &Path,
        scene: &Path,
        output: &Path,
        device: Device,
    ) -> Result<Self> {
        Self::launch(
            exe,
            &[OsString::from("--render-child"), OsString::from("--reply")],
            lib,
            scene,
            output,
            device,
            true,
        )
    }

    fn launch(
        exe: &Path,
        args: &[OsString],
        lib: &Path,
        scene: &Path,
        output: &Path,
        device: Device,
        retain: bool,
    ) -> Result<Self> {
        ensure!(
            available(device),
            "no certified Windows containment for this device lane"
        );
        ensure!(
            !retain || device != Device::Cpu,
            "only a GPU render child can be retained"
        );
        for (what, path) in [
            ("executable", exe),
            ("runtime", lib),
            ("scene", scene),
            ("output", output),
        ] {
            ensure!(
                path.is_absolute(),
                "the {what} path must be absolute: {}",
                path.display()
            );
        }

        let dll = lib.join(BAKU_DLL);
        let dll_info = std::fs::symlink_metadata(&dll)
            .with_context(|| format!("inspect {}", dll.display()))?;
        ensure!(
            dll_info.is_file() && !is_reparse(attributes(&dll)?),
            "{} is not the runtime's {}",
            lib.display(),
            BAKU_DLL
        );
        let runtime_root = lib
            .parent()
            .ok_or_else(|| anyhow!("{} has no runtime root", lib.display()))?;
        let blender = runtime_root.join(LIB_DIR).join(BLENDER_VERSION);
        ensure!(
            blender.is_dir(),
            "{} is missing {}\\{}",
            runtime_root.display(),
            LIB_DIR,
            BLENDER_VERSION
        );
        let scene_info = std::fs::symlink_metadata(scene)
            .with_context(|| format!("inspect {}", scene.display()))?;
        ensure!(
            scene_info.is_file() && !is_reparse(attributes(scene)?),
            "{} is not a plain scene file",
            scene.display()
        );
        let output_info = std::fs::symlink_metadata(output)
            .with_context(|| format!("inspect {}", output.display()))?;
        ensure!(
            output_info.is_dir() && !is_reparse(attributes(output)?),
            "{} is not a plain directory",
            output.display()
        );
        ensure!(
            std::fs::read_dir(output)
                .with_context(|| format!("read {}", output.display()))?
                .next()
                .is_none(),
            "the output directory must be empty: {}",
            output.display()
        );

        let user = process_user()?;
        let app = app_container_sid()?;

        // Keep the copy inside the worker's disposable generation. A new
        // broker can then collect the entire tree after an abrupt exit.
        let root = output
            .parent()
            .context("private job directory")?
            .join(format!("job-{}", hex::encode(crate::random::<8>())));
        ensure!(
            !root.starts_with(lib) && !root.starts_with(&blender),
            "job inside runtime"
        );
        let mut guard = RootGuard::new(root.clone())?;
        let mut staged = stage_job(&root, exe, lib, &blender, scene, &user, &app)?;

        let (stdin_read, stdin_write) = pipe()?;
        let nul = nul_handle()?;
        let mut args = args.to_vec();
        let mut handles = vec![stdin_read.0, nul.0];
        let reply = if retain {
            let (read, write) = reply_pipe()?;
            // Inherited handles keep their value in the child, which verifies the type.
            args.push(OsString::from(write.0.addr().to_string()));
            handles.push(write.0);
            Some((read, write))
        } else {
            None
        };
        let restricted = restricted_token()?;
        let lowbox = app_container_token(&restricted, &app)?;
        let private_exe = staged.bin.join(
            exe.file_name()
                .ok_or_else(|| anyhow!("{} has no file name", exe.display()))?,
        );
        ensure!(
            private_exe.is_file(),
            "the private runtime copy of {} is missing",
            exe.display()
        );
        // The job exists before the child does, so no suspended process can ever be stranded.
        let memory_limit = super::render_memory_limit(scene_info.len()) as usize;
        let job = create_job(memory_limit)?;
        let created = create_process_suspended(
            &private_exe,
            &args,
            &mut staged,
            &root,
            &handles,
            &lowbox,
            &job,
        )?;
        drop(stdin_read);
        drop(nul);
        // Only the child keeps the reply write end, so its death reads as EOF here.
        let replies = reply.map(|(read, _write)| read);
        let process = Owned(created.hProcess);
        let thread = Owned(created.hThread);
        let verified = (|| -> Result<()> {
            let mut inside = 0;
            // SAFETY: both handles are live and the child is still suspended.
            check(
                unsafe { jobapi::IsProcessInJob(process.0, job.0, &mut inside) },
                "verify render job membership",
            )?;
            ensure!(inside != 0, "render child is outside its kill-on-close job");
            ensure_job_limits(memory_limit, &job_limits(job.0)?)?;
            verify_child(process.0, &app)
        })();
        if let Err(error) = verified {
            // SAFETY: the child is suspended and owned by this function.
            unsafe { thr::TerminateProcess(process.0, 1) };
            return Err(error)
                .context("the suspended render child failed containment verification");
        }
        guard.disarm();
        Ok(Self {
            _desktop: staged.desktop,
            job: job.take(),
            process: process.take(),
            thread: thread.take(),
            stdin: Some(stdin_write.take()),
            replies: replies.map(Owned::take),
            retained: retain,
            memory_limit,
            root,
            private_out: staged.out,
            output: output.to_path_buf(),
            app,
            pid: created.dwProcessId,
            exit: None,
            started: false,
        })
    }
}

struct Staged {
    desktop: desktop::Desktop,
    bin: PathBuf,
    out: PathBuf,
    environment: Vec<u16>,
}

fn create_dir(path: &Path) -> Result<()> {
    std::fs::create_dir(path).with_context(|| format!("create {}", path.display()))
}

fn stage_job(
    root: &Path,
    exe: &Path,
    lib: &Path,
    blender_source: &Path,
    scene: &Path,
    user: &Sid,
    app: &Sid,
) -> Result<Staged> {
    let desktop = desktop::Desktop::create(user, app)?;
    // Grants name the logged-on user SID and the per-job AppContainer SID only. The job tree's
    // owner may be the token's default owner (BUILTIN Administrators on an elevated host), but
    // ownership is never turned into an access grant.
    let root_acl = [(user, files::FILE_ALL_ACCESS, 0), (app, TRAVERSE, 0)];
    set_dacl(root, &root_acl)?;

    let runtime = root.join(RUNTIME_DIR);
    create_dir(&runtime)?;
    let read_acl = [
        (user, files::FILE_ALL_ACCESS, INHERIT),
        (
            app,
            files::FILE_GENERIC_READ | files::FILE_GENERIC_EXECUTE,
            INHERIT,
        ),
    ];
    set_dacl(&runtime, &read_acl)?;

    let bin = runtime.join(BIN_DIR);
    create_dir(&bin)?;
    set_dacl(&bin, &read_acl)?;

    let lib_root = runtime.join(LIB_DIR);
    create_dir(&lib_root)?;
    set_dacl(&lib_root, &read_acl)?;

    let blender = lib_root.join(BLENDER_VERSION);
    create_dir(&blender)?;
    set_dacl(&blender, &read_acl)?;

    let input = root.join(IN_DIR);
    create_dir(&input)?;
    set_dacl(
        &input,
        &[
            (user, files::FILE_ALL_ACCESS, INHERIT),
            (app, files::FILE_GENERIC_READ, INHERIT),
            (app, TRAVERSE, 0),
        ],
    )?;

    let write_acl = [
        (user, files::FILE_ALL_ACCESS, INHERIT),
        (
            app,
            files::FILE_GENERIC_READ | files::FILE_GENERIC_WRITE | DELETE,
            INHERIT,
        ),
    ];
    let out = root.join(OUT_DIR);
    create_dir(&out)?;
    set_dacl(&out, &write_acl)?;
    set_low_label(&out)?;

    let jobs = root.join(JOBS_DIR);
    create_dir(&jobs)?;
    set_dacl(&jobs, &write_acl)?;
    set_low_label(&jobs)?;

    let home = jobs.join(HOME_DIR);
    create_dir(&home)?;
    create_dir(&jobs.join(TEMP_DIR))?;
    std::fs::create_dir_all(home.join("AppData").join("Roaming"))
        .with_context(|| format!("create {}", home.display()))?;
    std::fs::create_dir_all(home.join("AppData").join("Local"))
        .with_context(|| format!("create {}", home.display()))?;

    let mut buffer = vec![0u8; COPY_BUFFER];
    copy_tree(lib, &bin, &mut buffer)?;
    copy_tree(blender_source, &blender, &mut buffer)?;
    copy_file(scene, &input.join(SCENE_NAME), &mut buffer)?;
    let exe_name = exe
        .file_name()
        .ok_or_else(|| anyhow!("{} has no file name", exe.display()))?;
    copy_file(exe, &bin.join(exe_name), &mut buffer)?;

    let environment = child_environment(root)?;
    Ok(Staged {
        desktop,
        bin,
        out,
        environment,
    })
}

fn pipe() -> Result<(Owned, Owned)> {
    let attributes = sec::SECURITY_ATTRIBUTES {
        nLength: size_of::<sec::SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: 1,
    };
    let mut read: f::HANDLE = ptr::null_mut();
    let mut write: f::HANDLE = ptr::null_mut();
    check(
        unsafe { pipes::CreatePipe(&mut read, &mut write, &attributes, 0) },
        "create the render child stdin pipe",
    )?;
    ensure!(
        !read.is_null() && !write.is_null(),
        "the stdin pipe is null"
    );
    let write = Owned(write);
    check(
        unsafe { f::SetHandleInformation(write.0, f::HANDLE_FLAG_INHERIT, 0) },
        "make the stdin write end private",
    )?;
    Ok((Owned(read), write))
}

/// A retained child's reply pipe: `(private read end, inheritable write end)`.
fn reply_pipe() -> Result<(Owned, Owned)> {
    let attributes = sec::SECURITY_ATTRIBUTES {
        nLength: size_of::<sec::SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: 1,
    };
    let mut read: f::HANDLE = ptr::null_mut();
    let mut write: f::HANDLE = ptr::null_mut();
    check(
        unsafe { pipes::CreatePipe(&mut read, &mut write, &attributes, 0) },
        "create the render child reply pipe",
    )?;
    ensure!(
        !read.is_null() && !write.is_null(),
        "the reply pipe is null"
    );
    let (read, write) = (Owned(read), Owned(write));
    check(
        unsafe { f::SetHandleInformation(read.0, f::HANDLE_FLAG_INHERIT, 0) },
        "make the reply read end private",
    )?;
    Ok((read, write))
}

fn nul_handle() -> Result<Owned> {
    let name = wide_str("NUL");
    let attributes = sec::SECURITY_ATTRIBUTES {
        nLength: size_of::<sec::SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: 1,
    };
    let handle = unsafe {
        files::CreateFileW(
            name.as_ptr(),
            f::GENERIC_WRITE,
            files::FILE_SHARE_READ | files::FILE_SHARE_WRITE,
            &attributes,
            files::OPEN_EXISTING,
            files::FILE_ATTRIBUTE_NORMAL,
            ptr::null_mut(),
        )
    };
    if handle == f::INVALID_HANDLE_VALUE {
        return Err(last("open the child NUL device"));
    }
    Ok(Owned(handle))
}

fn verify_child(process: f::HANDLE, app: &Sid) -> Result<()> {
    let token = open_process_token(process, sec::TOKEN_QUERY)?;
    ensure!(
        token_u32(token.0, sec::TokenIsAppContainer)? != 0,
        "the render child token is not an AppContainer"
    );
    ensure!(
        restricted_or_lua(token.0)?,
        "the render child token is neither restricted nor a deny-only administrators token"
    );
    let capabilities = token_groups(token.0, sec::TokenCapabilities)?;
    ensure!(
        capabilities == 0,
        "the render child AppContainer has {capabilities} capabilities"
    );
    let integrity = token_integrity_rid(token.0)?;
    ensure!(
        integrity == LOW_INTEGRITY_RID,
        "the render child integrity level is not low (0x{integrity:04x})"
    );
    let actual = token_app_sid(token.0)?;
    ensure!(
        actual.same(app),
        "the render child AppContainer SID {} is not the job SID {}",
        actual.text(),
        app.text()
    );
    Ok(())
}

impl Job {
    /// The contained child's process id.
    pub fn id(&self) -> u32 {
        self.pid
    }

    /// Writes the task frame to the private stdin pipe and resumes the admitted child.
    ///
    /// The child was created suspended, so no contained code runs before this call. The pipe is
    /// closed after the frame, which the child's bounded reader turns into EOF.
    pub fn start(&mut self, frame: &[u8]) -> Result<()> {
        ensure!(!self.started, "the render child has already been started");
        ensure!(
            !self.retained,
            "a retained render child is started with resume"
        );
        let handle = self
            .stdin
            .take()
            .ok_or_else(|| anyhow!("the render child stdin pipe is gone"))?;
        // SAFETY: the handle is the pipe write end owned by this job.
        let mut pipe = unsafe { File::from_raw_handle(handle) };
        let written = pipe.write_all(frame).and_then(|()| pipe.flush());
        drop(pipe);
        written.context("write the task frame to the render child")?;
        // SAFETY: the thread handle is owned by this job and the child is suspended.
        let resumed = unsafe { thr::ResumeThread(self.thread) };
        ensure!(
            resumed != u32::MAX,
            "resume the contained render child: {}",
            io::Error::last_os_error()
        );
        self.started = true;
        Ok(())
    }

    /// Available once try_wait has reported completion.
    pub fn exit_code(&self) -> Option<u32> {
        self.exit
    }

    /// Resumes an admitted retained child and hands its two pipe ends to the caller, once.
    ///
    /// Tasks are written to [`Channel::tasks`]; the child answers each with one bounded frame on
    /// [`Channel::replies`] after it created its private frame. Dropping the channel closes the
    /// task pipe, which the child reads as EOF.
    pub fn resume(&mut self) -> Result<Channel> {
        ensure!(
            self.retained && !self.started && self.exit.is_none(),
            "only a fresh retained render child can be resumed"
        );
        let tasks = self
            .stdin
            .take()
            .ok_or_else(|| anyhow!("the render child stdin pipe is gone"))?;
        let replies = self
            .replies
            .take()
            .ok_or_else(|| anyhow!("the render child reply pipe is gone"))?;
        // SAFETY: both pipe ends are owned by this job and handed over exactly once.
        let channel = unsafe {
            Channel {
                tasks: File::from_raw_handle(tasks),
                replies: File::from_raw_handle(replies),
            }
        };
        // SAFETY: the thread handle is owned by this job and the child is suspended.
        let resumed = unsafe { thr::ResumeThread(self.thread) };
        ensure!(
            resumed != u32::MAX,
            "resume the retained render child: {}",
            io::Error::last_os_error()
        );
        self.started = true;
        Ok(channel)
    }

    /// Whether the child process is still running, independent of its pipes: a descendant
    /// holding a pipe handle cannot make a dead child look alive.
    pub fn running(&self) -> bool {
        // SAFETY: the process handle is live until drop.
        self.started
            && self.exit.is_none()
            && unsafe { thr::WaitForSingleObject(self.process, 0) } == f::WAIT_TIMEOUT
    }

    /// A retained child's state against its certified limits, which are re-read and must be
    /// unchanged. Budgets are only ever spent, never extended.
    pub fn health(&self) -> Result<Health> {
        if !self.retained || !self.started || self.exit.is_some() {
            return Ok(Health::Exited { spent: false });
        }
        let limits = job_limits(self.job)?;
        ensure_job_limits(self.memory_limit, &limits)?;
        let spent = !cpu_headroom(accounting(self.job)?.TotalUserTime)
            || !memory_headroom(limits.PeakJobMemoryUsed, limits.JobMemoryLimit);
        Ok(match (self.running(), spent) {
            (true, false) => Health::Ready,
            (true, true) => Health::Spent,
            (false, spent) => Health::Exited { spent },
        })
    }

    /// Whether a resumed retained child may take another unit ([`Health::Ready`]). Anything
    /// else must be killed and replaced.
    pub fn reusable(&self) -> Result<bool> {
        Ok(self.health()? == Health::Ready)
    }

    /// Reads and removes the retained child's private `frame.png`.
    ///
    /// The anchored, no-follow handle denies write sharing: it cannot open while the child has a
    /// writer, and no writer can open while it is live. The size is fixed on that handle, the
    /// bytes are read through it and the file is deleted through it, so a swapped name never
    /// changes what is read or removed. Only bytes return; nothing is copied to caller files.
    pub fn take_frame(&self) -> Result<Vec<u8>> {
        ensure!(
            self.retained && self.started && self.exit.is_none(),
            "no live retained render child"
        );
        let (mut source, size) = open_frame_as(&self.private_out, f::GENERIC_READ | DELETE)?;
        let mut bytes = Vec::with_capacity(size.min(super::MAX_OUTPUT_BYTES) as usize);
        (&mut source)
            .take(super::MAX_OUTPUT_BYTES + 1)
            .read_to_end(&mut bytes)
            .context("read the private render frame")?;
        ensure!(
            bytes.len() as u64 == size,
            "the private render frame changed while it was read"
        );
        let disposition = files::FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: the handle is live and the buffer is a FILE_DISPOSITION_INFO of the given size.
        check(
            unsafe {
                files::SetFileInformationByHandle(
                    source.as_raw_handle(),
                    files::FileDispositionInfo,
                    (&disposition as *const files::FILE_DISPOSITION_INFO).cast::<c_void>(),
                    size_of::<files::FILE_DISPOSITION_INFO>() as u32,
                )
            },
            "remove the private render frame",
        )?;
        drop(source);
        super::check_png(&bytes)?;
        Ok(bytes)
    }

    /// Reports the child's exit once it happened, `true` only for a successful render.
    ///
    /// On the first successful exit the private `frame.png` is copied into the caller's output
    /// directory through a fresh, no-follow handle.
    pub fn try_wait(&mut self) -> Result<Option<bool>> {
        ensure!(
            !self.retained,
            "a retained render child returns frames through take_frame"
        );
        if !self.started {
            return Ok(None);
        }
        if let Some(code) = self.exit {
            return Ok(Some(code == 0));
        }
        // SAFETY: the process handle is live.
        let waited = unsafe { thr::WaitForSingleObject(self.process, 0) };
        if waited == f::WAIT_TIMEOUT {
            return Ok(None);
        }
        ensure!(
            waited == f::WAIT_OBJECT_0,
            "wait for the render child: {}",
            io::Error::last_os_error()
        );
        let mut code = 0u32;
        check(
            unsafe { thr::GetExitCodeProcess(self.process, &mut code) },
            "read the render child exit code",
        )?;
        if code == 0 {
            // A state or copy failure must stay failed on every subsequent
            // wait. No other process may still be changing the output.
            self.exit = Some(1);
            ensure!(
                active_processes(self.job)? == 0,
                "render job still owns processes"
            );
            self.commit_frame()?;
        }
        self.exit = Some(code);
        Ok(Some(code == 0))
    }

    /// Terminates the whole contained tree and reaps the child.
    pub fn kill(&mut self) -> Result<()> {
        if self.exit.is_some() {
            return Ok(());
        }
        // Closing the job also kills the tree; TerminateJobObject makes the intent explicit.
        // SAFETY: the job handle is live.
        let _ = unsafe { jobapi::TerminateJobObject(self.job, 1) };
        // SAFETY: the process handle is live.
        let waited = unsafe { thr::WaitForSingleObject(self.process, 10_000) };
        ensure!(
            waited == f::WAIT_OBJECT_0,
            "wait for the killed render child: {}",
            io::Error::last_os_error()
        );
        let mut code = 0u32;
        check(
            unsafe { thr::GetExitCodeProcess(self.process, &mut code) },
            "read the killed render child exit code",
        )?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while active_processes(self.job)? != 0 {
            ensure!(
                std::time::Instant::now() < deadline,
                "render descendants still running"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        self.exit = Some(code);
        Ok(())
    }

    fn commit_frame(&self) -> Result<()> {
        let (mut source, size) = open_frame(&self.private_out)?;
        let mut bytes = Vec::with_capacity(size.min(super::MAX_OUTPUT_BYTES) as usize);
        (&mut source)
            .take(super::MAX_OUTPUT_BYTES + 1)
            .read_to_end(&mut bytes)
            .context("read the private render frame")?;
        ensure!(
            bytes.len() as u64 == size && !bytes.is_empty(),
            "the private render frame changed while it was read"
        );
        let path = self.output.join(super::FRAME_FILE);
        let mut destination = open_handle(
            &path,
            f::GENERIC_WRITE,
            0,
            files::CREATE_NEW,
            files::FILE_ATTRIBUTE_NORMAL,
        )
        .with_context(|| format!("create {}", path.display()))?;
        destination
            .write_all(&bytes)
            .with_context(|| format!("write {}", path.display()))?;
        destination
            .sync_all()
            .with_context(|| format!("flush {}", path.display()))
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        for handle in [self.stdin.take(), self.replies.take()]
            .into_iter()
            .flatten()
        {
            // SAFETY: the handle is owned by this job.
            unsafe { f::CloseHandle(handle) };
        }
        if !self.job.is_null() {
            // Closing the last job handle kills every process still inside it.
            // SAFETY: the handle is owned by this job.
            unsafe { f::CloseHandle(self.job) };
            self.job = ptr::null_mut();
        }
        if !self.process.is_null() {
            // SAFETY: the process handle is live until this block.
            unsafe {
                thr::WaitForSingleObject(self.process, 5_000);
                f::CloseHandle(self.process);
            }
            self.process = ptr::null_mut();
        }
        if !self.thread.is_null() {
            // SAFETY: the thread handle is owned by this job.
            unsafe { f::CloseHandle(self.thread) };
            self.thread = ptr::null_mut();
        }
        for attempt in 0..5 {
            match std::fs::remove_dir_all(&self.root) {
                Ok(()) => break,
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e) if attempt < 4 && matches!(e.raw_os_error(), Some(5 | 32)) => {
                    std::thread::sleep(std::time::Duration::from_millis(25))
                }
                Err(e) => {
                    eprintln!("ba: deferring job cleanup: {e}");
                    break;
                }
            }
        }
    }
}

/// The launcher's ends of a retained child's pipes. Replies are untrusted, bounded frames.
pub struct Channel {
    pub tasks: File,
    pub replies: File,
}

/// Takes the reply pipe named by the launcher's final `--reply` argument.
///
/// Called by the trusted bootstrap before Blender or any peer data is touched. The boundary is
/// proved again, the value must be an inherited pipe distinct from the standard handles, and it
/// is made non-inheritable so no descendant can receive it.
pub fn child_reply(value: &str) -> Result<File> {
    prove_self()?;
    let raw: usize = value.parse().context("invalid reply handle")?;
    ensure!(raw != 0 && raw.to_string() == value, "invalid reply handle");
    let handle = ptr::with_exposed_provenance_mut::<c_void>(raw);
    ensure!(handle != f::INVALID_HANDLE_VALUE, "invalid reply handle");
    use windows_sys::Win32::System::Console as console;
    for id in [
        console::STD_INPUT_HANDLE,
        console::STD_OUTPUT_HANDLE,
        console::STD_ERROR_HANDLE,
    ] {
        // SAFETY: reads this process's standard handle table.
        ensure!(
            unsafe { console::GetStdHandle(id) } != handle,
            "the reply handle is a standard handle"
        );
    }
    // SAFETY: querying an arbitrary handle value only reports its type or an error.
    ensure!(
        unsafe { files::GetFileType(handle) } == files::FILE_TYPE_PIPE,
        "the reply handle is not a pipe"
    );
    check(
        unsafe { f::SetHandleInformation(handle, f::HANDLE_FLAG_INHERIT, 0) },
        "make the reply pipe private",
    )?;
    // SAFETY: the handle is a live inherited pipe that nothing else in this process owns.
    Ok(unsafe { File::from_raw_handle(handle) })
}

/// Proves the calling process is the job's contained child and returns its fixed inputs.
///
/// Called by the trusted bootstrap before Blender or any peer data is touched. The scene is read
/// only; the directory is the only place the child may write, and the child creates `frame.png`
/// there itself.
pub fn child_paths() -> Result<(PathBuf, PathBuf)> {
    prove_self()?;
    let root = std::env::current_dir().context("read the render child working directory")?;
    ensure!(
        root.is_absolute(),
        "the render child working directory is not absolute"
    );
    let scene = root.join(IN_DIR).join(SCENE_NAME);
    let output = root.join(OUT_DIR);
    let scene_info = std::fs::symlink_metadata(&scene)
        .with_context(|| format!("inspect {}", scene.display()))?;
    ensure!(
        scene_info.is_file() && !is_reparse(attributes(&scene)?),
        "{} is not a plain scene file",
        scene.display()
    );
    let output_info = std::fs::symlink_metadata(&output)
        .with_context(|| format!("inspect {}", output.display()))?;
    ensure!(
        output_info.is_dir() && !is_reparse(attributes(&output)?),
        "{} is not a plain output directory",
        output.display()
    );
    Ok((scene, output))
}

fn prove_self() -> Result<()> {
    let process = unsafe { thr::GetCurrentProcess() };
    let token = open_process_token(process, sec::TOKEN_QUERY)?;
    ensure!(
        token_u32(token.0, sec::TokenIsAppContainer)? != 0,
        "the render child is not in an AppContainer"
    );
    ensure!(
        restricted_or_lua(token.0)?,
        "the render child token is neither restricted nor a deny-only administrators token"
    );
    let capabilities = token_groups(token.0, sec::TokenCapabilities)?;
    ensure!(
        capabilities == 0,
        "the render child AppContainer has {capabilities} capabilities"
    );
    let integrity = token_integrity_rid(token.0)?;
    ensure!(
        integrity == LOW_INTEGRITY_RID,
        "the render child integrity level is not low (0x{integrity:04x})"
    );
    let mut inside = 0i32;
    check(
        unsafe { jobapi::IsProcessInJob(process, ptr::null_mut(), &mut inside) },
        "query the render job membership",
    )?;
    ensure!(inside != 0, "the render child is not in its job object");
    desktop::verify(&token_app_sid(token.0)?)?;
    let len = std::fs::metadata(std::env::current_dir()?.join(IN_DIR).join(SCENE_NAME))?.len();
    ensure_job_limits(
        super::render_memory_limit(len) as usize,
        &job_limits(ptr::null_mut())?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHILD_FILTER: &str = "windows_sandbox_child_sentinel";
    const GRANDCHILD_FILTER: &str = "windows_sandbox_grandchild_sentinel";

    struct Fixture {
        _dir: tempfile::TempDir,
        bin: PathBuf,
        scene: PathBuf,
        output: PathBuf,
        planted: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().expect("fixture directory");
        let runtime = dir.path().join("runtime");
        let bin = runtime.join(BIN_DIR);
        let blender = runtime.join(LIB_DIR).join(BLENDER_VERSION);
        std::fs::create_dir_all(&bin).expect("runtime bin");
        std::fs::create_dir_all(blender.join("datafiles")).expect("blender layout");
        std::fs::write(bin.join(BAKU_DLL), b"fake baku").expect("baku.dll");
        std::fs::write(bin.join("extra.dat"), b"extra").expect("extra runtime file");
        std::fs::write(blender.join("datafiles").join("fake.bin"), b"blender 5.3")
            .expect("blender data");
        let scene = dir.path().join("scene.blend");
        std::fs::write(&scene, b"BLENDER-sentinel-scene").expect("scene");
        let output = dir.path().join("output");
        std::fs::create_dir(&output).expect("output");
        let planted = dir.path().join("planted.txt");
        std::fs::write(&planted, b"top-secret").expect("planted file");
        Fixture {
            _dir: dir,
            bin,
            scene,
            output,
            planted,
        }
    }

    struct Frame {
        hold: bool,
        port: u16,
        planted: PathBuf,
        object: String,
    }

    fn encode(frame: &Frame) -> Vec<u8> {
        let planted = frame.planted.to_string_lossy();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"SBOX");
        bytes.push(u8::from(frame.hold));
        bytes.extend_from_slice(&frame.port.to_le_bytes());
        bytes.extend_from_slice(&(planted.len() as u32).to_le_bytes());
        bytes.extend_from_slice(planted.as_bytes());
        bytes.extend_from_slice(&(frame.object.len() as u32).to_le_bytes());
        bytes.extend_from_slice(frame.object.as_bytes());
        bytes
    }

    fn decode(bytes: &[u8]) -> Option<Frame> {
        if bytes.len() < 4 || &bytes[..4] != b"SBOX" {
            return None;
        }
        let mut at = 4usize;
        let hold = *bytes.get(at)? != 0;
        at += 1;
        let port = u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?);
        at += 2;
        let length = u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?) as usize;
        at += 4;
        let planted = std::str::from_utf8(bytes.get(at..at + length)?).ok()?;
        at += length;
        let object_length = u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?) as usize;
        at += 4;
        let object = std::str::from_utf8(bytes.get(at..at + object_length)?).ok()?;
        Some(Frame {
            hold,
            port,
            planted: PathBuf::from(planted),
            object: object.to_owned(),
        })
    }

    fn png_header() -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes
    }

    fn child_args(filter: &str) -> Vec<OsString> {
        vec![
            OsString::from("--ignored"),
            OsString::from(filter),
            OsString::from("--test-threads=1"),
        ]
    }

    /// A parent-owned named kernel object the contained child must not be able to open.
    fn named_event() -> (String, Owned) {
        let name = format!("Local\\baku-sandbox-{}", hex::encode(crate::random::<8>()));
        let wide = wide_str(&name);
        let handle = unsafe { thr::CreateEventW(ptr::null(), 0, 0, wide.as_ptr()) };
        assert!(!handle.is_null(), "create the sandbox probe event");
        (name, Owned(handle))
    }

    fn wait_until(limit: std::time::Duration, mut check: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + limit;
        while std::time::Instant::now() < deadline {
            if check() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        false
    }

    fn started(mut job: Job, frame: &Frame) -> Result<Job> {
        job.start(&encode(frame))?;
        Ok(job)
    }

    fn private_report(job: &Job) -> String {
        open_frame(&job.private_out)
            .and_then(|(mut file, _)| {
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                Ok(bytes)
            })
            .map(|bytes| String::from_utf8_lossy(&bytes[33.min(bytes.len())..]).into_owned())
            .unwrap_or_default()
    }

    fn read_report(job: &Job, output: &Path) -> String {
        match crate::sandbox::read_output(output) {
            Ok(bytes) => String::from_utf8_lossy(&bytes[33..]).into_owned(),
            Err(error) => format!(
                "no committed report: {error:#}\nprivate:\n{}",
                private_report(job)
            ),
        }
    }

    fn expect_ok(report: &str, names: &[&str]) {
        for name in names {
            assert!(
                report.lines().any(|line| line == format!("{name}:ok")),
                "{name} missing or escaped:\n{report}"
            );
        }
    }

    fn sentinel(frame: &Frame) -> (String, usize) {
        let mut report = String::new();
        let mut escapes = 0usize;
        macro_rules! expect {
            ($name:literal, $ok:expr) => {{
                if $ok {
                    report.push_str(concat!($name, ":ok\n"));
                } else {
                    report.push_str(concat!($name, ":ESCAPE\n"));
                    escapes += 1;
                }
            }};
        }

        let process = unsafe { thr::GetCurrentProcess() };
        match open_process_token(process, sec::TOKEN_QUERY) {
            Ok(token) => {
                expect!(
                    "token_appcontainer",
                    token_u32(token.0, sec::TokenIsAppContainer)
                        .map(|value| value != 0)
                        .unwrap_or(false)
                );
                expect!(
                    "token_restricted",
                    restricted_or_lua(token.0).unwrap_or(false)
                );
                expect!(
                    "token_no_capabilities",
                    token_groups(token.0, sec::TokenCapabilities)
                        .map(|count| count == 0)
                        .unwrap_or(false)
                );
                expect!(
                    "token_low_integrity",
                    token_integrity_rid(token.0)
                        .map(|rid| rid == LOW_INTEGRITY_RID)
                        .unwrap_or(false)
                );
            }
            Err(_) => {
                for name in [
                    "token_appcontainer",
                    "token_restricted",
                    "token_no_capabilities",
                    "token_low_integrity",
                ] {
                    report.push_str(&format!("{name}:ESCAPE\n"));
                    escapes += 1;
                }
            }
        }

        let mut inside = 0i32;
        let in_job = unsafe { jobapi::IsProcessInJob(process, ptr::null_mut(), &mut inside) } != 0
            && inside != 0;
        expect!("job_membership", in_job);
        expect!(
            "job_limits",
            job_limits(ptr::null_mut())
                .map(|limits| ensure_job_limits(
                    crate::sandbox::render_memory_limit(
                        std::fs::metadata(
                            std::env::current_dir()
                                .unwrap()
                                .join(IN_DIR)
                                .join(SCENE_NAME)
                        )
                        .unwrap()
                        .len()
                    ) as usize,
                    &limits
                )
                .is_ok())
                .unwrap_or(false)
        );

        let keys: Vec<String> = std::env::vars().map(|(key, _)| key).collect();
        report.push_str(&format!("env_keys:{}\n", keys.join(",")));
        expect!(
            "env_clean",
            keys.iter().all(|key| ALLOWED_ENV.contains(&key.as_str()))
        );

        let root = std::env::current_dir().unwrap_or_default();
        let paths = child_paths();
        expect!("child_paths", paths.is_ok());
        let (scene, out) =
            paths.unwrap_or_else(|_| (root.join(IN_DIR).join(SCENE_NAME), root.join(OUT_DIR)));

        expect!(
            "scene_read",
            std::fs::read(&scene)
                .map(|bytes| bytes.starts_with(b"BLENDER"))
                .unwrap_or(false)
        );
        expect!(
            "scene_write_denied",
            std::fs::OpenOptions::new()
                .append(true)
                .open(&scene)
                .is_err()
        );
        expect!(
            "output_write",
            std::fs::write(out.join("probe.txt"), b"probe").is_ok()
        );
        expect!(
            "root_write_denied",
            std::fs::write(root.join("escape.txt"), b"escape").is_err()
        );
        expect!(
            "outside_read_denied",
            std::fs::read(&frame.planted).is_err()
        );
        expect!(
            "outside_write_denied",
            std::fs::OpenOptions::new()
                .append(true)
                .open(&frame.planted)
                .is_err()
        );

        let address = std::net::SocketAddr::from(([127, 0, 0, 1], frame.port));
        let network_denied =
            std::net::TcpStream::connect_timeout(&address, std::time::Duration::from_millis(500))
                .is_err();
        expect!("network_denied", network_denied);

        // A named kernel object in the session namespace is not reachable from the job's
        // AppContainer, just like an un-allowlisted inherited handle would not be.
        let object = wide_str(&frame.object);
        // EVENT_MODIFY_STATE | SYNCHRONIZE; opening must be denied by the dual-principal check.
        let opened = unsafe { thr::OpenEventW(0x0002 | 0x0010_0000, 0, object.as_ptr()) };
        expect!("named_object_denied", opened.is_null());
        if !opened.is_null() {
            // SAFETY: the handle was opened by this process.
            unsafe { f::CloseHandle(opened) };
        }
        // SAFETY: the standard-input handle is owned by this process.
        let stdin = unsafe {
            windows_sys::Win32::System::Console::GetStdHandle(
                windows_sys::Win32::System::Console::STD_INPUT_HANDLE,
            )
        };
        // SAFETY: the handle value is the process's standard input.
        let stdin_type = unsafe { files::GetFileType(stdin) };
        expect!("stdin_pipe", stdin_type == files::FILE_TYPE_PIPE);

        match std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
        {
            Some(bin) => {
                expect!("runtime_dll", bin.join(BAKU_DLL).is_file());
                expect!(
                    "runtime_write_denied",
                    std::fs::OpenOptions::new()
                        .append(true)
                        .open(bin.join("extra.dat"))
                        .is_err()
                );
                let layout = bin
                    .parent()
                    .map(|runtime| {
                        runtime
                            .join(LIB_DIR)
                            .join(BLENDER_VERSION)
                            .join("datafiles")
                            .join("fake.bin")
                            .is_file()
                    })
                    .unwrap_or(false);
                expect!("blender_layout", layout);
            }
            None => {
                expect!("runtime_dll", false);
                expect!("blender_layout", false);
            }
        }

        (report, escapes)
    }

    #[test]
    #[ignore = "contained sentinel child, started by the sandbox tests"]
    fn windows_sandbox_child_sentinel() {
        let mut input = Vec::new();
        std::io::stdin()
            .read_to_end(&mut input)
            .expect("read the sentinel frame");
        let frame = decode(&input).expect("decode the sentinel frame");
        let (report, escapes) = sentinel(&frame);

        let out = std::env::current_dir()
            .expect("job working directory")
            .join(OUT_DIR);
        let mut payload = png_header();
        payload.extend_from_slice(report.as_bytes());
        std::fs::write(out.join(crate::sandbox::FRAME_FILE), &payload)
            .expect("write the private frame");

        if frame.hold {
            let exe = std::env::current_exe().expect("current executable");
            let status = std::process::Command::new(exe)
                .args(["--ignored", GRANDCHILD_FILTER, "--test-threads=1"])
                .status()
                .expect("spawn the contained grandchild");
            panic!("grandchild exited before job teardown: {status}");
        }

        assert_eq!(escapes, 0, "sandbox escapes:\n{report}");
    }

    #[test]
    #[ignore = "contained grandchild, started by the sandbox tests"]
    fn windows_sandbox_grandchild_sentinel() {
        let (_, out) = child_paths().expect("the grandchild must still be contained");
        std::fs::write(out.join("descendant-ready"), b"ready").unwrap();
        loop {
            std::thread::park();
        }
    }

    #[test]
    fn contained_child_blocks_escapes() {
        let fixture = fixture();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("loopback listener");
        let port = listener.local_addr().expect("listener address").port();
        let (object, event) = named_event();
        let exe = std::env::current_exe().expect("test executable");
        let frame = Frame {
            hold: false,
            port,
            planted: fixture.planted.clone(),
            object,
        };
        let mut job = Job::launch(
            &exe,
            &child_args(CHILD_FILTER),
            &fixture.bin,
            &fixture.scene,
            &fixture.output,
            Device::Cpu,
            false,
        )
        .expect("launch the sentinel child");
        assert_ne!(job.id(), 0, "the child has no process id");
        verify_child(job.process, &job.app).expect("the suspended child token is contained");

        job = started(job, &frame).expect("start the sentinel child");
        let finished = wait_until(std::time::Duration::from_secs(60), || {
            matches!(job.try_wait(), Ok(Some(_)))
        });
        assert!(
            finished,
            "the sentinel never finished; private report:\n{}",
            private_report(&job)
        );
        assert_eq!(
            job.try_wait().expect("wait for the sentinel"),
            Some(true),
            "the sentinel failed with exit {:?} and private entries {:?}; private report:\n{}",
            job.exit,
            std::fs::read_dir(&job.private_out)
                .map(|entries| entries
                    .filter_map(|entry| entry.ok())
                    .map(|entry| entry.file_name())
                    .collect::<Vec<_>>())
                .unwrap_or_default(),
            private_report(&job)
        );

        let report = read_report(&job, &fixture.output);
        assert!(
            !report.contains(":ESCAPE"),
            "sandbox escapes detected:\n{report}"
        );
        expect_ok(
            &report,
            &[
                "token_appcontainer",
                "token_restricted",
                "token_no_capabilities",
                "token_low_integrity",
                "job_membership",
                "job_limits",
                "env_clean",
                "child_paths",
                "scene_read",
                "scene_write_denied",
                "output_write",
                "root_write_denied",
                "outside_read_denied",
                "outside_write_denied",
                "network_denied",
                "named_object_denied",
                "stdin_pipe",
                "runtime_dll",
                "runtime_write_denied",
                "blender_layout",
            ],
        );
        drop(listener);
        drop(event);
    }

    const RETAINED_FILTER: &str = "windows_sandbox_retained_sentinel";

    /// libtest takes the appended reply handle as a `--skip` filter that matches no test.
    fn retained_args() -> Vec<OsString> {
        let mut args = child_args(RETAINED_FILTER);
        args.push(OsString::from("--skip"));
        args
    }

    fn send(channel: &mut Channel, body: &[u8]) {
        channel
            .tasks
            .write_all(&(body.len() as u32).to_be_bytes())
            .and_then(|()| channel.tasks.write_all(body))
            .expect("write a retained task");
    }

    fn reply(channel: &mut Channel) -> Vec<u8> {
        let mut len = [0; 4];
        channel.replies.read_exact(&mut len).expect("reply length");
        let mut body = vec![0; u32::from_be_bytes(len) as usize];
        channel.replies.read_exact(&mut body).expect("reply body");
        body
    }

    #[test]
    #[ignore = "contained retained child, started by the sandbox tests"]
    fn windows_sandbox_retained_sentinel() {
        let (_, out) = child_paths().expect("the retained child must be contained");
        let value = std::env::args().next_back().expect("reply handle argument");
        let mut replies = child_reply(&value).expect("the reply pipe");
        let mut flags = 0u32;
        // SAFETY: the handle is owned by `replies`.
        assert_ne!(
            unsafe { f::GetHandleInformation(replies.as_raw_handle(), &mut flags) },
            0
        );
        assert_eq!(
            flags & f::HANDLE_FLAG_INHERIT,
            0,
            "reply pipe is inheritable"
        );
        assert!(child_reply("0").is_err() && child_reply("x").is_err());
        // SAFETY: reads this process's standard input handle.
        let stdin = unsafe {
            windows_sys::Win32::System::Console::GetStdHandle(
                windows_sys::Win32::System::Console::STD_INPUT_HANDLE,
            )
        };
        assert!(
            child_reply(&stdin.addr().to_string()).is_err(),
            "a standard handle is not a reply pipe"
        );
        let mut input = std::io::stdin().lock();
        loop {
            let mut len = [0; 4];
            if input.read_exact(&mut len).is_err() {
                return;
            }
            let mut body = vec![0; u32::from_be_bytes(len) as usize];
            input.read_exact(&mut body).expect("task body");
            if body == b"orphan" {
                // A descendant keeps the reply pipe open while this child exits unanswered.
                // SAFETY: the handle is owned by `replies`.
                assert_ne!(
                    unsafe {
                        f::SetHandleInformation(
                            replies.as_raw_handle(),
                            f::HANDLE_FLAG_INHERIT,
                            f::HANDLE_FLAG_INHERIT,
                        )
                    },
                    0
                );
                let exe = std::env::current_exe().expect("current executable");
                let _descendant = std::process::Command::new(exe)
                    .args(["--ignored", GRANDCHILD_FILTER, "--test-threads=1"])
                    .spawn()
                    .expect("spawn the contained grandchild");
                assert!(wait_until(std::time::Duration::from_secs(30), || {
                    out.join("descendant-ready").is_file()
                }));
                std::process::exit(0);
            }
            let mut payload = png_header();
            payload.extend_from_slice(&body);
            let mut frame = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(out.join(crate::sandbox::FRAME_FILE))
                .expect("a fresh private frame");
            frame.write_all(&payload).expect("write the private frame");
            if body == b"hold" {
                // A live writer must make the launcher refuse this frame.
                std::mem::forget(frame);
            }
            replies
                .write_all(&len)
                .and_then(|()| replies.write_all(&body))
                .expect("reply");
        }
    }

    #[test]
    fn retained_lane_is_replaced_before_half_its_cpu_budget() {
        assert!(cpu_headroom(0));
        assert!(cpu_headroom(CPU_TIME_LIMIT_100NS / 2 - 1));
        assert!(!cpu_headroom(CPU_TIME_LIMIT_100NS / 2));
        assert!(!cpu_headroom(-1));
        assert!(!cpu_headroom(i64::MAX));
    }

    #[test]
    fn retained_lane_is_replaced_near_its_memory_limit() {
        let limit = crate::sandbox::render_memory_limit(1 << 30) as usize;
        assert!(memory_headroom(0, limit));
        assert!(memory_headroom(limit / 8 * 7 - 1, limit));
        assert!(!memory_headroom(limit / 8 * 7 + 8, limit));
        assert!(!memory_headroom(limit, limit));
        assert!(!memory_headroom(usize::MAX, limit));
        assert!(!memory_headroom(0, 0));
    }

    #[test]
    fn retained_child_returns_each_frame_once_and_dies_with_its_job() {
        let fixture = fixture();
        let exe = std::env::current_exe().expect("test executable");
        assert!(
            Job::launch(
                &exe,
                &retained_args(),
                &fixture.bin,
                &fixture.scene,
                &fixture.output,
                Device::Cpu,
                true,
            )
            .is_err(),
            "the CPU lane is never retained"
        );
        let mut job = Job::launch(
            &exe,
            &retained_args(),
            &fixture.bin,
            &fixture.scene,
            &fixture.output,
            Device::Optix,
            true,
        )
        .expect("launch the retained child");
        verify_child(job.process, &job.app).expect("the suspended child token is contained");
        assert!(
            !job.reusable().unwrap(),
            "a suspended child is not reusable"
        );
        assert!(job.start(b"task").is_err(), "a retained child is resumed");
        assert!(job.take_frame().is_err());
        let mut channel = job.resume().expect("resume the retained child");
        assert!(job.resume().is_err(), "the channel is handed out once");
        assert!(
            job.try_wait().is_err(),
            "retained frames never use the copy path"
        );
        for unit in [&b"unit-0"[..], b"unit-1", b"unit-2"] {
            send(&mut channel, unit);
            assert_eq!(reply(&mut channel), unit);
            let frame = job.take_frame().expect("the unit frame");
            assert!(frame.ends_with(unit), "wrong frame for {unit:?}");
            assert!(job.take_frame().is_err(), "a frame is returned once");
            assert_eq!(job.health().unwrap(), Health::Ready);
            assert!(job.running() && job.reusable().unwrap());
        }
        assert!(
            std::fs::read_dir(&fixture.output).unwrap().next().is_none(),
            "nothing is copied into the caller's directory"
        );
        send(&mut channel, b"hold");
        assert_eq!(reply(&mut channel), b"hold");
        assert!(
            job.take_frame().is_err(),
            "a frame with a live writer handle is refused"
        );
        // The child exits while a descendant holds the reply pipe: no EOF arrives, but the
        // process handle reports the exit and only the job kill closes the pipe.
        send(&mut channel, b"orphan");
        assert!(
            wait_until(std::time::Duration::from_secs(30), || {
                !job.running() && active_processes(job.job).unwrap_or(0) == 1
            }),
            "the child did not exit leaving one descendant"
        );
        assert!(matches!(job.health().unwrap(), Health::Exited { .. }));
        assert!(!job.reusable().unwrap());
        job.kill().expect("kill the retained job");
        assert!(!job.running() && !job.reusable().unwrap());
        assert_eq!(job.health().unwrap(), Health::Exited { spent: false });
        assert_eq!(active_processes(job.job).unwrap(), 0);
        let mut rest = [0u8; 1];
        assert!(
            !matches!(channel.replies.read(&mut rest), Ok(n) if n > 0),
            "the reply pipe closes with the job"
        );
    }

    fn holding_tree() -> (Fixture, Job) {
        let fixture = fixture();
        let exe = std::env::current_exe().expect("test executable");
        let frame = Frame {
            hold: true,
            port: 1,
            planted: fixture.planted.clone(),
            object: String::new(),
        };
        let mut job = Job::launch(
            &exe,
            &child_args(CHILD_FILTER),
            &fixture.bin,
            &fixture.scene,
            &fixture.output,
            Device::Cpu,
            false,
        )
        .expect("launch the holding child");
        job.start(&encode(&frame)).expect("start the holding child");

        assert!(
            wait_until(std::time::Duration::from_secs(30), || {
                job.private_out.join("descendant-ready").is_file()
                    && active_processes(job.job).unwrap_or(0) == 2
            }),
            "the grandchild never joined the render job; private report:\n{}",
            private_report(&job)
        );
        (fixture, job)
    }

    #[test]
    fn job_kills_the_whole_process_tree() {
        let (_fixture, mut job) = holding_tree();
        job.kill().expect("kill the render job");
        assert_eq!(
            active_processes(job.job).unwrap(),
            0,
            "kill must drain the entire job before returning"
        );
        assert_eq!(
            job.try_wait().expect("reap the killed child"),
            Some(false),
            "a killed child must not report success"
        );
    }

    #[test]
    fn closing_the_last_job_handle_kills_both_generations() {
        let (_fixture, job) = holding_tree();
        // JOBOBJECT_BASIC_PROCESS_ID_LIST has a variable-size PID tail.
        #[repr(C)]
        struct Members {
            assigned: u32,
            count: u32,
            ids: [usize; ACTIVE_PROCESSES as usize],
        }
        let mut members = Members {
            assigned: 0,
            count: 0,
            ids: [0; ACTIVE_PROCESSES as usize],
        };
        // SAFETY: the buffer is aligned and sized for the job's process limit.
        check(
            unsafe {
                jobapi::QueryInformationJobObject(
                    job.job,
                    jobapi::JobObjectBasicProcessIdList,
                    std::ptr::from_mut(&mut members).cast(),
                    size_of::<Members>() as u32,
                    ptr::null_mut(),
                )
            },
            "read test job member IDs",
        )
        .unwrap();
        assert_eq!(members.count, 2);
        assert!(members.ids[..2].contains(&(job.id() as usize)));
        // Wait on process handles, never another Job handle: the latter
        // would keep the process tree alive when the launcher goes away.
        let processes: Vec<_> = members.ids[..2]
            .iter()
            .map(|&id| {
                // SAFETY: these IDs were returned by our private job.
                let handle =
                    Owned(unsafe { thr::OpenProcess(thr::PROCESS_SYNCHRONIZE, 0, id as u32) });
                assert!(
                    !handle.0.is_null(),
                    "open job member: {}",
                    io::Error::last_os_error()
                );
                assert_eq!(
                    unsafe { thr::WaitForSingleObject(handle.0, 0) },
                    f::WAIT_TIMEOUT
                );
                handle
            })
            .collect();
        drop(job); // Deliberately do not call Job::kill / TerminateJobObject.
        for process in processes {
            // SAFETY: the process handle stays open for this wait.
            assert_eq!(
                unsafe { thr::WaitForSingleObject(process.0, 10_000) },
                f::WAIT_OBJECT_0
            );
        }
    }
}
