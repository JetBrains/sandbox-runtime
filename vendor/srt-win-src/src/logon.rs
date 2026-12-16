//! Broker-side `CreateProcessWithLogonW` wrapper for the
//! broker→runner two-hop launch.
//!
//! Spawns `srt-win.exe runner` under the `srt-sandbox` account
//! (via the Secondary Logon service — no
//! `SeAssignPrimaryTokenPrivilege` needed on the broker), wires
//! three pipes to its stdio, writes the
//! [`crate::runner::RunnerCmd`] over stdin, pumps stdout/stderr
//! back to the broker's own stdio, waits, and returns the runner's
//! exit code.
//!
//! **The sandbox side only ever holds pipe CLIENT ends**: a server end can
//! `ImpersonateNamedPipeClient` whoever opened the other end, here the real
//! user. The read end of a `CreatePipe` pair is a server end, so stdin is
//! built by [`make_stdin_pipe`] instead.
//!
//! `lpEnvironment = NULL` + `LOGON_WITH_PROFILE` means the runner
//! starts with the **sandbox user's** profile environment
//! (`USERPROFILE`/`TEMP`/`LOCALAPPDATA` isolated; `PATH` = machine
//! `PATH`). The broker's `PATH` and the proxy var set ride to the
//! child via the spec's `env_overlay` instead, applied by the
//! runner's `build_env_block` — so profile-scoped vars stay the
//! sandbox user's while tool-resolution `PATH` is the broker's.
//!
//! **Do not key any ACL/WFP on the logon SID:** seclogon stamps the
//! broker's interactive logon SID into the runner's token. Key on
//! the **user SID** only.

use anyhow::{Context, Result, anyhow};
use serde::Serialize;
use std::ffi::c_void;
use std::io::Read;
use std::mem::{size_of, zeroed};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle as StdAsRawHandle;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_DIRECTORY, ERROR_LOGON_FAILURE, ERROR_NOT_SUPPORTED,
    ERROR_PIPE_BUSY, ERROR_SERVICE_DISABLED, ERROR_SERVICE_DOES_NOT_EXIST, GENERIC_READ, HANDLE,
    HANDLE_FLAG_INHERIT, HANDLE_FLAGS, SetHandleInformation, WAIT_OBJECT_0,
};
use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAGS_AND_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_MODE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK,
    FILE_TYPE_PIPE, FILE_WRITE_ATTRIBUTES, GetDriveTypeW, GetFileInformationByHandle, GetFileType,
    OPEN_EXISTING, PIPE_ACCESS_OUTBOUND, ReadFile, SECURITY_ANONYMOUS, SECURITY_SQOS_PRESENT,
    WriteFile,
};
use windows::Win32::System::Console::{GetStdHandle, STD_INPUT_HANDLE};
use windows::Win32::System::IO::CancelSynchronousIo;
use windows::Win32::System::Pipes::{
    CreateNamedPipeW, CreatePipe, NAMED_PIPE_MODE, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QUERY_SERVICE_CONFIGW, QueryServiceConfigW,
    QueryServiceStatus, SC_HANDLE, SC_MANAGER_CONNECT, SERVICE_DISABLED, SERVICE_QUERY_CONFIG,
    SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START_TYPE, SERVICE_STATUS,
    SERVICE_STATUS_CURRENT_STATE,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessWithLogonW,
    GetExitCodeProcess, INFINITE, LOGON_WITH_PROFILE, PROCESS_INFORMATION, ResumeThread,
    STARTF_USESTDHANDLES, STARTUPINFOW, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::{PCWSTR, PWSTR};

use crate::acl::{Allow, Mask, NO_INHERIT, build_allow_dacl};
use crate::job::Job;
use crate::launch::{SpawnedChild, quote_arg};
use crate::sid::current_user_sid;
use crate::util::{OwnedHandle, pcwstr, scrub_wstr, wstr};
use crate::winsta::{IsolatedDesk, grant_sandbox_on_session_bno, grant_sandbox_on_winsta};

/// Typed error for [`spawn_runner`] with a mapped/network-drive
/// working directory. Per-user drive mappings and SMB share
/// authentication belong to the **real** user's logon session; the
/// `srt-sandbox` logon that seclogon creates for
/// `CreateProcessWithLogonW` has neither, so `lpCurrentDirectory`
/// pointing at a mapped drive fails inside seclogon with
/// `ERROR_DIRECTORY` (`0x8007010B`). A mechanism failure, not a
/// security block — typed so callers can present an actionable
/// message instead of a bare HRESULT.
#[derive(Debug)]
pub struct MappedDriveCwd {
    /// The drive root that resolved as `DRIVE_REMOTE` (`Z:\` for a
    /// mapped drive letter, `\\server\share\` for a raw UNC cwd).
    pub drive: String,
}

impl std::fmt::Display for MappedDriveCwd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the sandbox cannot start with a mapped/network-drive \
             working directory ({} is DRIVE_REMOTE — per-user drive \
             mappings do not exist under the sandbox logon). Use a \
             local-drive workspace.",
            self.drive,
        )
    }
}

impl std::error::Error for MappedDriveCwd {}

/// `GetDriveTypeW` return value for a network drive. The `windows`
/// crate parks this constant under `Win32_System_WindowsProgramming`
/// (a grab-bag feature we don't otherwise need); the value is a
/// stable Win32 ABI constant.
const DRIVE_REMOTE: u32 = 4;

/// Extract the drive root of `cwd` in the form `GetDriveTypeW`
/// wants: `X:\` for a drive-letter path, `\\server\share\` for a
/// UNC path. `None` for anything else (relative, device path
/// `\\.\…` / `\\?\…`, or malformed) — the caller falls through to
/// the `CreateProcessWithLogonW` attempt and the post-check catches
/// the `ERROR_DIRECTORY` case.
fn cwd_drive_root(cwd: &str) -> Option<String> {
    let b = cwd.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
    {
        return Some(format!("{}:\\", (b[0] as char).to_ascii_uppercase()));
    }
    if let Some(rest) = cwd.strip_prefix(r"\\") {
        // `\\?\…` / `\\.\…` are extended/device prefixes, not a
        // server name — leave to the post-check.
        if rest.starts_with(['?', '.']) {
            return None;
        }
        let mut it = rest.splitn(3, ['\\', '/']);
        if let (Some(srv), Some(share)) = (it.next(), it.next())
            && !srv.is_empty()
            && !share.is_empty()
        {
            return Some(format!(r"\\{srv}\{share}\"));
        }
    }
    None
}

/// Readiness of the Secondary Logon service (`seclogon`) that every
/// `CreateProcessWithLogonW` routes through, as `srt-win status` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SeclogonState {
    /// Running, or stopped with a start type the SCM will demand-start.
    Ok,
    /// Start type is Disabled and the service is not running.
    Disabled,
    /// No `seclogon` service is registered on this machine.
    Missing,
    /// The SCM or the service could not be queried. Not proof of a problem:
    /// the launch itself is the ground truth.
    CannotRead,
}

/// A running service launches regardless of its start type (disabling does
/// not stop it), so only "Disabled and known not to run" is `Disabled`; with
/// the status unreadable, a Disabled start type is `CannotRead`.
fn classify_seclogon(
    start: SERVICE_START_TYPE,
    current: Option<SERVICE_STATUS_CURRENT_STATE>,
) -> SeclogonState {
    match (start == SERVICE_DISABLED, current) {
        (true, Some(SERVICE_RUNNING)) | (false, _) => SeclogonState::Ok,
        (true, Some(_)) => SeclogonState::Disabled,
        (true, None) => SeclogonState::CannotRead,
    }
}

/// Whether a failed logon call is the Secondary Logon service being unusable:
/// the probe says so, or the call failed with `ERROR_SERVICE_DISABLED` (which
/// any service on the logon path can cause) and the probe did not read it `Ok`.
fn logon_failure_is_seclogon(service_disabled_error: bool, state: SeclogonState) -> bool {
    match state {
        SeclogonState::Disabled | SeclogonState::Missing => true,
        SeclogonState::Ok => false,
        SeclogonState::CannotRead => service_disabled_error,
    }
}

/// `SC_HANDLE` closed on drop.
struct ScHandle(SC_HANDLE);

impl Drop for ScHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseServiceHandle(self.0);
        }
    }
}

/// Read-only probe of the Secondary Logon service, using rights the stock
/// service DACL grants every interactive user. Any failure to read is
/// [`SeclogonState::CannotRead`].
pub fn seclogon_state() -> SeclogonState {
    let Ok(scm) = (unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) })
    else {
        return SeclogonState::CannotRead;
    };
    let scm = ScHandle(scm);
    let svc = match unsafe {
        OpenServiceW(
            scm.0,
            PCWSTR(wstr("seclogon").as_ptr()),
            SERVICE_QUERY_CONFIG | SERVICE_QUERY_STATUS,
        )
    } {
        Ok(h) => ScHandle(h),
        Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => {
            return SeclogonState::Missing;
        }
        Err(_) => return SeclogonState::CannotRead,
    };
    // Variable-length struct, documented maximum 8K bytes. `u64` elements
    // keep the buffer aligned for the struct's pointers.
    let mut buf = [0u64; 1024];
    let mut needed = 0u32;
    if unsafe {
        QueryServiceConfigW(
            svc.0,
            Some(buf.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>()),
            size_of_val(&buf) as u32,
            &mut needed,
        )
    }
    .is_err()
    {
        return SeclogonState::CannotRead;
    }
    let start = unsafe { (*buf.as_ptr().cast::<QUERY_SERVICE_CONFIGW>()).dwStartType };
    // A failed status query leaves the start type alone to decide.
    let mut st = SERVICE_STATUS::default();
    let current = unsafe { QueryServiceStatus(svc.0, &mut st) }
        .ok()
        .map(|()| st.dwCurrentState);
    classify_seclogon(start, current)
}

/// Typed error for [`spawn_runner`]: the Secondary Logon service is Disabled
/// (`missing == false`) or not registered (`missing == true`).
#[derive(Debug)]
pub struct SeclogonDisabled {
    pub missing: bool,
}

impl SeclogonDisabled {
    /// The [`SeclogonState`] this error corresponds to.
    pub fn state(&self) -> SeclogonState {
        if self.missing {
            SeclogonState::Missing
        } else {
            SeclogonState::Disabled
        }
    }
}

impl std::fmt::Display for SeclogonDisabled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.missing {
            write!(
                f,
                "the sandbox cannot start: the Windows Secondary Logon \
                 service (seclogon) is not present on this machine, and \
                 every sandboxed launch goes through it.",
            )
        } else {
            write!(
                f,
                "the sandbox cannot start: the Windows Secondary Logon \
                 service (seclogon) is disabled. An administrator must \
                 set its startup type to Manual (`sc.exe config \
                 seclogon start= demand`).",
            )
        }
    }
}

impl std::error::Error for SeclogonDisabled {}

/// One pipe pair. The runner's end is inheritable; the broker's is not, or
/// the runner's copy would keep the pipe open past its exit and hang the pump.
struct PipePair {
    broker: OwnedHandle,
    runner: OwnedHandle,
}

/// An anonymous pipe the runner WRITES to (stdout / stderr). Never
/// use this shape for a pipe the runner reads: the read end is the
/// server end (see [`make_stdin_pipe`]).
fn make_output_pipe() -> Result<PipePair> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        bInheritHandle: true.into(),
        ..Default::default()
    };
    let mut read = HANDLE::default();
    let mut write = HANDLE::default();
    unsafe {
        CreatePipe(&mut read, &mut write, Some(&sa), 0).context("CreatePipe")?;
    }
    // Wrap immediately so the `?` below can't leak either end.
    let (broker, runner) = (OwnedHandle(read), OwnedHandle(write));
    // Broker end must NOT be inherited by the runner.
    unsafe {
        SetHandleInformation(broker.raw(), HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0))
            .context("SetHandleInformation(broker end)")?;
    }
    Ok(PipePair { broker, runner })
}

/// `dwOpenMode` of the stdin pipe's server end: the server only
/// writes, and the create fails unless this is the first pipe of
/// that name (so the name cannot already belong to someone else).
const STDIN_PIPE_OPEN_MODE: FILE_FLAGS_AND_ATTRIBUTES =
    FILE_FLAGS_AND_ATTRIBUTES(PIPE_ACCESS_OUTBOUND.0 | FILE_FLAG_FIRST_PIPE_INSTANCE.0);

/// `dwPipeMode` of the stdin pipe: a blocking byte stream, local
/// clients only.
const STDIN_PIPE_MODE: NAMED_PIPE_MODE = NAMED_PIPE_MODE(
    PIPE_TYPE_BYTE.0 | PIPE_READMODE_BYTE.0 | PIPE_WAIT.0 | PIPE_REJECT_REMOTE_CLIENTS.0,
);

/// One instance: once the broker's own client is connected, nobody
/// else can connect to the name or create a second server for it.
const STDIN_PIPE_MAX_INSTANCES: u32 = 1;

/// Server-side buffer; a larger write blocks until the runner reads.
const STDIN_PIPE_OUT_BUFFER: u32 = 64 * 1024;

/// Read, plus `FILE_WRITE_ATTRIBUTES`: what the read end of a `CreatePipe`
/// pair carries, so a child that sets the read mode on its stdin keeps working.
const STDIN_CLIENT_ACCESS: u32 = GENERIC_READ.0 | FILE_WRITE_ATTRIBUTES.0;

/// The client end is opened at the ANONYMOUS impersonation level, so
/// even the pipe's server end (which stays in the broker) could not
/// obtain a usable token for the broker's user through it.
const STDIN_CLIENT_FLAGS: FILE_FLAGS_AND_ATTRIBUTES =
    FILE_FLAGS_AND_ATTRIBUTES(SECURITY_SQOS_PRESENT.0 | SECURITY_ANONYMOUS.0);

/// Name of the stdin pipe: the broker's pid plus 128 random bits.
/// The name is not a secret (the DACL and the single instance keep
/// others out); it only has to be unique and hard to squat.
fn stdin_pipe_name(pid: u32, rand: &[u8; 16]) -> String {
    let hex: String = rand.iter().map(|b| format!("{b:02x}")).collect();
    format!(r"\\.\pipe\srt-win-stdin-{pid}-{hex}")
}

/// The runner's stdin pipe, with the runner holding the CLIENT end: the broker
/// keeps the server end of a named pipe and opens the client end itself. The
/// DACL grants only the broker's user; if any step fails the launch fails.
fn make_stdin_pipe() -> Result<PipePair> {
    once_more_if_pipe_busy(|| make_stdin_pipe_named(&fresh_stdin_pipe_name()?))
}

/// Run `make`, and once more if it failed with `ERROR_PIPE_BUSY`: another
/// process took the pipe's single instance before the broker's own connect.
fn once_more_if_pipe_busy<T>(mut make: impl FnMut() -> Result<T>) -> Result<T> {
    match make() {
        Err(e) if is_pipe_busy(&e) => make(),
        r => r,
    }
}

fn is_pipe_busy(e: &anyhow::Error) -> bool {
    e.downcast_ref::<windows::core::Error>()
        .is_some_and(|w| w.code() == ERROR_PIPE_BUSY.to_hresult())
}

fn fresh_stdin_pipe_name() -> Result<String> {
    let mut rand = [0u8; 16];
    unsafe { BCryptGenRandom(None, &mut rand, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }
        .ok()
        .context("BCryptGenRandom (stdin pipe name)")?;
    Ok(stdin_pipe_name(std::process::id(), &rand))
}

fn make_stdin_pipe_named(name: &str) -> Result<PipePair> {
    let name_w = wstr(name);
    // Protected DACL with a single ACE for this process's user.
    // `bInheritHandle` is false: the server end stays in the broker.
    let me = current_user_sid().context("stdin pipe: current user SID")?;
    let sa = build_allow_dacl(&[Allow(&me, Mask::FILE_ALL, NO_INHERIT)])?
        .into_security_attributes()
        .context("stdin pipe: security descriptor")?;
    let server = unsafe {
        CreateNamedPipeW(
            pcwstr(&name_w),
            STDIN_PIPE_OPEN_MODE,
            STDIN_PIPE_MODE,
            STDIN_PIPE_MAX_INSTANCES,
            STDIN_PIPE_OUT_BUFFER,
            0,
            0,
            Some(sa.as_ptr()),
        )
    };
    if server.is_invalid() {
        return Err(anyhow!(
            "CreateNamedPipeW(runner stdin): {}",
            std::io::Error::last_os_error()
        ));
    }
    let broker = OwnedHandle(server);
    // Not inheritable at open; only this one handle is flipped below.
    let client = unsafe {
        CreateFileW(
            pcwstr(&name_w),
            STDIN_CLIENT_ACCESS,
            FILE_SHARE_MODE(0),
            None,
            OPEN_EXISTING,
            STDIN_CLIENT_FLAGS,
            None,
        )
    }
    .context("CreateFileW(runner stdin client end)")?;
    let runner = OwnedHandle(client);
    unsafe {
        SetHandleInformation(runner.raw(), HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT)
            .context("SetHandleInformation(runner stdin, inheritable)")?;
    }
    Ok(PipePair { broker, runner })
}

/// Pump `src` to `dst` until `src` reaches EOF (broken pipe). Runs
/// on a dedicated thread per stream so a slow consumer on one
/// doesn't block the other.
fn pump(src: HANDLE, dst: HANDLE) {
    let mut buf = [0u8; 8192];
    loop {
        let mut read = 0u32;
        let r = unsafe { ReadFile(src, Some(&mut buf), Some(&mut read), None) };
        if r.is_err() || read == 0 {
            break;
        }
        let mut off = 0u32;
        while off < read {
            let mut wrote = 0u32;
            let chunk = &buf[off as usize..read as usize];
            if unsafe { WriteFile(dst, Some(chunk), Some(&mut wrote), None) }.is_err() || wrote == 0
            {
                return;
            }
            off += wrote;
        }
    }
}

// ─── Verified runner staging ────────────────────────────────────────

/// FIPS 180-4 SHA-256 over an in-memory slice, used to key and verify
/// staged `srt-win.exe` copies before launching them across
/// `CreateProcessWithLogonW`.
fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut state = Sha256::new();
    state.update(data);
    state.finish()
}

fn sha256_file(f: &mut std::fs::File) -> Result<[u8; 32]> {
    let mut state = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).context("read file for SHA-256")?;
        if n == 0 {
            break;
        }
        state.update(&buf[..n]);
    }
    Ok(state.finish())
}

fn hex_of(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

struct Sha256 {
    h: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c,
                0x1f83d9ab, 0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    fn update(&mut self, mut input: &[u8]) {
        self.total_bytes += input.len() as u64;
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(input.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&input[..take]);
            self.buf_len += take;
            input = &input[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while input.len() >= 64 {
            let (blk, rest) = input.split_at(64);
            let mut block = [0u8; 64];
            block.copy_from_slice(blk);
            self.compress(&block);
            input = rest;
        }
        if !input.is_empty() {
            self.buf[..input.len()].copy_from_slice(input);
            self.buf_len = input.len();
        }
    }

    fn finish(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes * 8;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);
        let mut out = [0u8; 32];
        for (i, word) in self.h.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, slot) in w.iter_mut().take(16).enumerate() {
            let j = i * 4;
            *slot = u32::from_be_bytes([block[j], block[j + 1], block[j + 2], block[j + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.h;
        for (&wi, &ki) in w.iter().zip(Self::K.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(ki)
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, delta) in self.h.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(delta);
        }
    }
}

/// Verified `srt-win.exe` staged at a machine-readable path, held open
/// with `FILE_SHARE_READ`-only so nothing can overwrite or delete it
/// across `CreateProcessWithLogonW` and child execution.
pub struct StagedRunnerExe {
    path: PathBuf,
    _lock: std::fs::File,
}

impl StagedRunnerExe {
    pub fn path_str(&self) -> Result<&str> {
        self.path
            .to_str()
            .ok_or_else(|| anyhow!("staged runner executable path is not UTF-8"))
    }
}

fn open_locked_no_reparse(path: &Path) -> Result<std::fs::File> {
    let f = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .with_context(|| format!("open staged runner {}", path.display()))?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    unsafe { GetFileInformationByHandle(HANDLE(f.as_raw_handle()), &mut info) }
        .context("GetFileInformationByHandle(staged runner)")?;
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err(anyhow!(
            "staged runner {} is a reparse point; refusing",
            path.display()
        ));
    }
    Ok(f)
}

fn stage_exe_into_root(
    root: &Path,
    exe_bytes: &[u8],
    want_hash: &[u8; 32],
    hex: &str,
) -> Result<StagedRunnerExe> {
    let root_meta = std::fs::symlink_metadata(root)
        .with_context(|| format!("stat runner store {}", root.display()))?;
    if !root_meta.is_dir() || root_meta.file_type().is_symlink() {
        return Err(anyhow!(
            "runner store {} is not a plain directory",
            root.display()
        ));
    }
    let dir = root.join(hex);
    let staged = dir.join("srt-win.exe");

    if let Ok(mut f) = open_locked_no_reparse(&staged)
        && sha256_file(&mut f).ok().as_ref() == Some(want_hash)
    {
        return Ok(StagedRunnerExe {
            path: staged,
            _lock: f,
        });
    }

    std::fs::create_dir_all(&dir)
        .with_context(|| format!("create staged runner dir {}", dir.display()))?;
    let dir_meta = std::fs::symlink_metadata(&dir)
        .with_context(|| format!("stat staged runner dir {}", dir.display()))?;
    if !dir_meta.is_dir() || dir_meta.file_type().is_symlink() {
        return Err(anyhow!(
            "staged runner dir {} is a symlink/reparse point",
            dir.display()
        ));
    }

    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!("srt-win.{}.{nonce:x}.tmp", std::process::id()));
    {
        use std::io::Write;
        let mut tf = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .open(&tmp)
            .with_context(|| format!("create temp staged runner {}", tmp.display()))?;
        tf.write_all(exe_bytes)
            .with_context(|| format!("write temp staged runner {}", tmp.display()))?;
        tf.sync_all()
            .with_context(|| format!("sync temp staged runner {}", tmp.display()))?;
    }
    if let Err(rename_err) = std::fs::rename(&tmp, &staged) {
        let _ = std::fs::remove_file(&tmp);
        if !staged.exists() {
            return Err(rename_err).with_context(|| {
                format!(
                    "rename temp staged runner {} -> {}",
                    tmp.display(),
                    staged.display()
                )
            });
        }
    }

    let mut locked = open_locked_no_reparse(&staged)?;
    let got_hash = sha256_file(&mut locked)?;
    if &got_hash != want_hash {
        drop(locked);
        let _ = std::fs::remove_file(&staged);
        return Err(anyhow!(
            "staged runner {} SHA-256 mismatch after staging",
            staged.display()
        ));
    }
    Ok(StagedRunnerExe {
        path: staged,
        _lock: locked,
    })
}

/// Ensure a SHA-256-verified copy of `current_exe()` is staged in a
/// machine-readable directory (`%ProgramData%\sandbox-runtime-runner`
/// provisioned by `install`, or `%PUBLIC%\.sandbox-runtime-runner`
/// covered by ambient `WriteDeny`) and locked with `FILE_SHARE_READ` so
/// `CreateProcessWithLogonW` as `srt-sandbox` succeeds even when the
/// caller's `srt-win.exe` lives under a private `%USERPROFILE%` folder
/// without `--grant-profile-read`.
pub fn prepare_runner_exe() -> Result<StagedRunnerExe> {
    let cur = std::env::current_exe().context("current_exe")?;
    let mut src = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0)
        .open(&cur)
        .with_context(|| format!("open current_exe {}", cur.display()))?;
    let mut exe_bytes = Vec::new();
    src.read_to_end(&mut exe_bytes)
        .with_context(|| format!("read current_exe {}", cur.display()))?;
    drop(src);
    let want_hash = sha256_bytes(&exe_bytes);
    let hex = hex_of(&want_hash);

    if let Ok(store) = crate::state_db::runner_store_dir()
        && store.exists()
        && let Ok(staged) = stage_exe_into_root(&store, &exe_bytes, &want_hash, &hex)
    {
        return Ok(staged);
    }

    if let Some(pub_dir) = std::env::var_os("PUBLIC").filter(|s| !s.is_empty()) {
        let fallback = PathBuf::from(pub_dir).join(".sandbox-runtime-runner");
        let _ = std::fs::create_dir_all(&fallback);
        if let Ok(staged) = stage_exe_into_root(&fallback, &exe_bytes, &want_hash, &hex) {
            return Ok(staged);
        }
    }

    let lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0)
        .open(&cur)
        .with_context(|| format!("lock current_exe {}", cur.display()))?;
    Ok(StagedRunnerExe {
        path: cur,
        _lock: lock,
    })
}

/// Spawn `srt-win runner` as `username`, send `cmd` over stdin, return its
/// exit code. If `holder` (a waitable process handle) ends first, the runner
/// and everything it started are terminated: [`HolderGone`].
pub fn spawn_runner(
    username: &str,
    password: &str,
    sb_sid: &str,
    cwd: Option<&str>,
    cmd: &crate::runner::RunnerCmd,
    quiet: bool,
    holder: Option<HANDLE>,
) -> Result<u32> {
    spawn_runner_with_exe(username, password, sb_sid, cwd, cmd, quiet, holder, None)
}

#[allow(clippy::too_many_arguments)]
pub fn spawn_runner_with_exe(
    username: &str,
    password: &str,
    sb_sid: &str,
    cwd: Option<&str>,
    cmd: &crate::runner::RunnerCmd,
    quiet: bool,
    holder: Option<HANDLE>,
    pre_staged: Option<&StagedRunnerExe>,
) -> Result<u32> {
    // Mapped/network-drive cwd pre-check: `DRIVE_REMOTE` on the
    // cwd's root means CPWLW would fail inside seclogon with
    // `ERROR_DIRECTORY` — fail fast with the typed error. The
    // post-CPWLW arm below maps `ERROR_DIRECTORY` to the same
    // error for shapes this pre-check doesn't recognise.
    if let Some(root) = cwd.and_then(cwd_drive_root)
        && unsafe { GetDriveTypeW(PCWSTR(wstr(&root).as_ptr())) } == DRIVE_REMOTE
    {
        return Err(MappedDriveCwd { drive: root }.into());
    }

    let cmd_bytes = crate::runner::encode_cmd(cmd)?;
    let stdin = make_stdin_pipe().context("runner stdin pipe")?;
    let stdout = make_output_pipe()?;
    let stderr = make_output_pipe()?;

    // Broker-side per-exec desktop on `WinSta0` with an explicit
    // `[broker, srt-sandbox, SY]:GA` DACL. The broker (interactive
    // user) has `WINSTA_CREATEDESKTOP` non-elevated; the runner does
    // not — so this MUST happen here, not inside the runner. Held
    // open until the runner exits so the kernel object survives the
    // whole two-hop chain. See `winsta.rs` module doc.
    let dbg = std::env::var_os("SANDBOX_RUNTIME_WIN_DEBUG").is_some();
    let mut desk = IsolatedDesk::new(sb_sid).context("broker IsolatedDesk")?;

    let owned_staged = match pre_staged {
        Some(_) => None,
        None => Some(prepare_runner_exe()?),
    };
    let staged = pre_staged.or(owned_staged.as_ref()).expect("staged runner");
    let exe_s = staged.path_str()?;
    let exe_w = wstr(exe_s);
    // `lpCommandLine` is parsed via `CommandLineToArgvW`; quote
    // argv[0] so a path with spaces survives. The
    // `SRT_WIN_DISPATCH_ARG1` sentinel at argv[1] is what a
    // multicall embedder's dispatcher routes on (`argv[0]` cannot be
    // spoofed across CPWLW); `run_from_args` strips it before clap so
    // the standalone binary accepts it harmlessly. `runner` is the
    // only real argument.
    let cmdline_str = format!(
        "{} {} runner",
        quote_arg(exe_s),
        crate::cli::SRT_WIN_DISPATCH_ARG1,
    );
    let mut cmdline_w = wstr(&cmdline_str);
    let user_w = wstr(username);
    let domain_w = wstr(".");
    let mut pw_w = wstr(password);
    let cwd_w = cwd.map(wstr);

    // Broker→runner kill-on-close Job: broker dies → runner dies →
    // runner's Job → child dies. The assign succeeds on current
    // Windows (rc=0, live-probed 2026-07-16); if a future seclogon
    // job refused nesting (ERROR_NOT_SUPPORTED), the always-armed
    // `SpawnedChild` guard below is the fallback.
    // `breakaway_ok = true`: the runner's child must break away
    // past the inherited [seclogon, broker] job stack onto the
    // runner's own Job, which requires every containing job to
    // allow it.
    let job = Job::new(true).context("broker→runner job")?;

    let mut si: STARTUPINFOW = unsafe { zeroed() };
    si.cb = size_of::<STARTUPINFOW>() as u32;
    si.dwFlags = STARTF_USESTDHANDLES;
    si.hStdInput = stdin.runner.raw();
    si.hStdOutput = stdout.runner.raw();
    si.hStdError = stderr.runner.raw();
    // `lpDesktop = "WinSta0\srt-sb-…"`. The runner never touches
    // `Default`; `run_lockdown` fail-closes if it somehow lands there.
    si.lpDesktop = PWSTR(desk.desktop_name_ptr());
    let mut pi: PROCESS_INFORMATION = unsafe { zeroed() };
    // `CreateProcessWithLogonW` has no `bInheritHandles` parameter:
    // seclogon duplicates the `STARTF_USESTDHANDLES` handles into
    // the new logon, and nothing else. So no
    // `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` is needed (or possible —
    // there's no `STARTUPINFOEX` overload).
    let mut r = unsafe {
        CreateProcessWithLogonW(
            PCWSTR(user_w.as_ptr()),
            PCWSTR(domain_w.as_ptr()),
            PCWSTR(pw_w.as_ptr()),
            LOGON_WITH_PROFILE,
            PCWSTR(exe_w.as_ptr()),
            Some(PWSTR(cmdline_w.as_mut_ptr())),
            CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW | CREATE_SUSPENDED,
            // `NULL` → seclogon builds the sandbox user's profile
            // env (with `LOGON_WITH_PROFILE`). The broker's PATH
            // and proxy vars travel via the spec's env_overlay.
            None,
            match &cwd_w {
                Some(w) => PCWSTR(w.as_ptr()),
                None => PCWSTR::null(),
            },
            &si,
            &mut pi,
        )
    };
    // When the caller's working directory is a private local directory
    // not granted to `srt-sandbox` (e.g. launching `srt.exe` from inside
    // `%USERPROFILE%` without `--grant-profile-read` while writing to an
    // external workspace), `seclogon` cannot open `lpCurrentDirectory`
    // for `SYNCHRONIZE` and fails with `ERROR_ACCESS_DENIED` or
    // `ERROR_DIRECTORY`. Retry once with `lpCurrentDirectory = NULL`
    // (skipping UNC paths, which keep the typed `MappedDriveCwd` error).
    if let Err(ref first_err) = r
        && cwd_w.is_some()
        && !cwd.is_some_and(|c| c.starts_with(r"\\"))
        && (first_err.code() == ERROR_ACCESS_DENIED.to_hresult()
            || first_err.code() == ERROR_DIRECTORY.to_hresult())
    {
        if dbg {
            eprintln!(
                "srt-win: spawn_runner: CPWLW failed on cwd={cwd:?} ({}); retrying with default cwd",
                first_err.code().0 as u32
            );
        }
        let mut retry_cmdline_w = wstr(&cmdline_str);
        r = unsafe {
            CreateProcessWithLogonW(
                PCWSTR(user_w.as_ptr()),
                PCWSTR(domain_w.as_ptr()),
                PCWSTR(pw_w.as_ptr()),
                LOGON_WITH_PROFILE,
                PCWSTR(exe_w.as_ptr()),
                Some(PWSTR(retry_cmdline_w.as_mut_ptr())),
                CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW | CREATE_SUSPENDED,
                None,
                PCWSTR::null(),
                &si,
                &mut pi,
            )
        };
    }
    // Scrub the UTF-16 password buffer now that seclogon has it.
    // (The UTF-8 source is zeroed by `SandboxCred::Drop`; this is a
    // separate heap allocation.) Before any `?` so the scrub runs
    // regardless of `r`. Volatile so DSE can't remove it in release.
    scrub_wstr(&mut pw_w);
    if let Err(e) = r {
        if e.code() == ERROR_LOGON_FAILURE.to_hresult() {
            return Err(anyhow!(
                "CreateProcessWithLogonW({username}): logon failure \
                 — the sandbox user's password is wrong or the \
                 account is disabled. Re-run `srt-win install` (one \
                 UAC prompt) to rotate the credential."
            ));
        }
        // `ERROR_DIRECTORY` = seclogon couldn't set the requested
        // cwd under the sandbox logon (mapped drive / unreachable
        // UNC share) — same typed error as the pre-check above,
        // catching shapes it didn't classify.
        if e.code() == ERROR_DIRECTORY.to_hresult() {
            let drive = cwd
                .and_then(cwd_drive_root)
                .or_else(|| cwd.map(str::to_owned))
                .unwrap_or_else(|| "<unknown>".into());
            return Err(MappedDriveCwd { drive }.into());
        }
        let state = seclogon_state();
        if logon_failure_is_seclogon(e.code() == ERROR_SERVICE_DISABLED.to_hresult(), state) {
            return Err(SeclogonDisabled {
                missing: state == SeclogonState::Missing,
            }
            .into());
        }
        return Err(anyhow!(
            "CreateProcessWithLogonW({username}): {e} — ensure the \
             Secondary Logon service (seclogon) is running."
        ));
    }
    if dbg {
        eprintln!(
            "srt-win: spawn_runner: CPWLW ok pid={} (suspended)",
            pi.dwProcessId
        );
    }
    // Runner exists, suspended. The guard is never defused: its
    // `Drop` `TerminateProcess`es the runner on every in-process
    // exit — `?`/panic reap directly; on normal return the runner
    // has already exited and the terminate is a no-op on the held
    // handle. It cannot cover an external kill of the broker —
    // that is the Job's role; if a build ever regresses the assign
    // above, elevated `taskkill /F /FI "USERNAME eq srt-sandbox"`
    // is the operator fallback (admins hold SeDebugPrivilege and
    // BA is in every sandbox process's DACL — the by-user-filter
    // denial is non-elevated-only). Declared after `job` so it
    // drops first: terminate before job-close.
    let child = SpawnedChild::new(pi);

    // Grant `srt-sandbox` on the broker's `WinSta0` (with a non-NULL
    // `lpDesktop`, seclogon skips its station auto-grant for the new
    // logon, so the runner can't attach without this) and on the
    // session `BaseNamedObjects` directory (so the lockdown child —
    // whose logon SIDs are deny-only — can still create the
    // named-object subdirectory msys2/cygwin needs). Both persist for
    // the broker's logon session: revoking on drop would race against
    // a concurrent `srt-win exec`. See `winsta.rs`.
    grant_sandbox_on_winsta(sb_sid)?;
    grant_sandbox_on_session_bno(sb_sid)?;
    if dbg {
        eprintln!("srt-win: spawn_runner: WinSta0 + BNO grants applied");
    }

    // Assign before resuming so there is no window where broker
    // death orphans it. ERROR_NOT_SUPPORTED (seclogon's job won't
    // nest) → log + continue; any OTHER error → propagate (the guard
    // terminates the suspended runner).
    if let Err(e) = job.assign(child.process()) {
        if e.root_cause()
            .downcast_ref::<windows::core::Error>()
            .map(|we| we.code() == ERROR_NOT_SUPPORTED.to_hresult())
            .unwrap_or(false)
        {
            if !quiet {
                eprintln!(
                    "srt-win: broker→runner Job assign not supported \
                     (seclogon job); relying on runner→child Job for \
                     kill-chain"
                );
            }
        } else {
            return Err(e.context("assign runner to job"));
        }
    }
    if unsafe { ResumeThread(child.thread()) } == u32::MAX {
        return Err(anyhow!(
            "ResumeThread(runner): {}",
            std::io::Error::last_os_error()
        ));
    }
    if dbg {
        eprintln!("srt-win: spawn_runner: runner resumed; writing spec");
    }
    // No `child.defuse()` — the guard stays armed (see its decl).

    // Close the runner-side pipe ends in the broker so the pumps
    // see EOF when the runner exits.
    drop(stdin.runner);
    drop(stdout.runner);
    drop(stderr.runner);

    // Write the spec, then close stdin so the runner's
    // `read_exact` doesn't block waiting for more.
    {
        let mut wrote = 0u32;
        unsafe {
            WriteFile(stdin.broker.raw(), Some(&cmd_bytes), Some(&mut wrote), None)
                .context("write RunnerCmd to runner stdin")?;
        }
        if wrote as usize != cmd_bytes.len() {
            return Err(anyhow!(
                "short write of RunnerCmd ({}/{} bytes)",
                wrote,
                cmd_bytes.len()
            ));
        }
    }

    // Pump stdout/stderr on dedicated threads (and piped/redirected
    // caller stdin on `Exec`, leaving console/probe stdin at EOF).
    let bout = std::io::stdout().as_raw().0 as isize;
    let berr = std::io::stderr().as_raw().0 as isize;
    let so = stdout.broker.into_raw().0 as isize;
    let se = stderr.broker.into_raw().0 as isize;
    let h = |v: isize| HANDLE(v as *mut c_void);
    let forward_stdin = if matches!(cmd, crate::runner::RunnerCmd::Exec(_)) {
        let bin = unsafe { GetStdHandle(STD_INPUT_HANDLE) }.unwrap_or_default();
        if !bin.0.is_null() && (bin.0 as isize) != -1 {
            let ft = unsafe { GetFileType(bin) };
            (ft == FILE_TYPE_PIPE || ft == FILE_TYPE_DISK).then_some(bin.0 as isize)
        } else {
            None
        }
    } else {
        None
    };
    let t_in = if let Some(bin_raw) = forward_stdin {
        let si_raw = stdin.broker.into_raw().0 as isize;
        Some(std::thread::spawn(move || {
            pump(h(bin_raw), h(si_raw));
            unsafe {
                let _ = CloseHandle(h(si_raw));
            }
        }))
    } else {
        drop(stdin.broker);
        None
    };
    let t_out = std::thread::spawn(move || {
        pump(h(so), h(bout));
        unsafe {
            let _ = CloseHandle(h(so));
        }
    });
    let t_err = std::thread::spawn(move || {
        pump(h(se), h(berr));
        unsafe {
            let _ = CloseHandle(h(se));
        }
    });

    if wait_for_child_or_holder(child.process(), holder) == Ended::HolderGone {
        // The whole tree, now: the runner (which takes its own job,
        // and so the command, with it) and then this job.
        if let Some(ref t) = t_in {
            unsafe {
                let _ = CancelSynchronousIo(HANDLE(t.as_raw_handle()));
            }
        }
        drop(child);
        drop(job);
        return Err(anyhow::Error::new(HolderGone));
    }
    if let Some(ref t) = t_in {
        unsafe {
            let _ = CancelSynchronousIo(HANDLE(t.as_raw_handle()));
        }
    }
    let _ = t_out.join();
    let _ = t_err.join();
    let mut code: u32 = 1;
    unsafe {
        GetExitCodeProcess(child.process(), &mut code).context("GetExitCodeProcess(runner)")?;
    }
    // Implicit drop order: `child` (armed, no-op on the exited
    // runner) then `job`. An explicit `drop(job)` here would close
    // the Job before the fallback terminate.
    Ok(code)
}

/// The process the command was started for ended while the command
/// ran; the command was terminated.
#[derive(Debug)]
pub struct HolderGone;

impl std::fmt::Display for HolderGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "the session that started this command ended; the command and everything it \
             started were terminated",
        )
    }
}

impl std::error::Error for HolderGone {}

#[derive(Debug, PartialEq, Eq)]
enum Ended {
    Child,
    HolderGone,
}

/// Wait for the runner or the holder, whichever ends first; the runner is
/// asked first. Anything else the wait can say (signalled holder, failed
/// wait, bad handle) counts as the holder gone.
fn wait_for_child_or_holder(child: HANDLE, holder: Option<HANDLE>) -> Ended {
    let Some(holder) = holder else {
        let rc = unsafe { WaitForSingleObject(child, INFINITE) };
        if rc != WAIT_OBJECT_0 {
            eprintln!("srt-win: WaitForSingleObject(runner) returned 0x{:x}", rc.0);
        }
        return Ended::Child;
    };
    let rc = unsafe { WaitForMultipleObjects(&[child, holder], false, INFINITE) };
    if rc == WAIT_OBJECT_0 {
        Ended::Child
    } else {
        Ended::HolderGone
    }
}

/// `std::io::Stdout`/`Stderr` → raw `HANDLE` for [`pump`].
trait AsRawHandle {
    fn as_raw(&self) -> HANDLE;
}
impl AsRawHandle for std::io::Stdout {
    fn as_raw(&self) -> HANDLE {
        HANDLE(std::os::windows::io::AsRawHandle::as_raw_handle(self))
    }
}
impl AsRawHandle for std::io::Stderr {
    fn as_raw(&self) -> HANDLE {
        HANDLE(std::os::windows::io::AsRawHandle::as_raw_handle(self))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::ERROR_BROKEN_PIPE;
    use windows::Win32::Security::RevertToSelf;
    use windows::Win32::System::Pipes::{
        GetNamedPipeInfo, ImpersonateNamedPipeClient, PIPE_SERVER_END,
    };
    use windows::Win32::System::Services::{
        SERVICE_AUTO_START, SERVICE_DEMAND_START, SERVICE_STOPPED,
    };

    #[test]
    fn seclogon_disabled_only_when_not_running() {
        use SeclogonState as S;
        let stopped = Some(SERVICE_STOPPED);
        let running = Some(SERVICE_RUNNING);
        assert_eq!(classify_seclogon(SERVICE_DEMAND_START, stopped), S::Ok);
        assert_eq!(classify_seclogon(SERVICE_AUTO_START, running), S::Ok);
        assert_eq!(classify_seclogon(SERVICE_DISABLED, stopped), S::Disabled);
        assert_eq!(classify_seclogon(SERVICE_DISABLED, None), S::CannotRead);
        assert_eq!(classify_seclogon(SERVICE_DEMAND_START, None), S::Ok);
        // Disabled after it was started: still launches until the service stops.
        assert_eq!(classify_seclogon(SERVICE_DISABLED, running), S::Ok);
    }

    #[test]
    fn logon_failure_is_seclogon_only_when_the_probe_agrees() {
        use SeclogonState as S;
        for service_disabled_error in [true, false] {
            assert!(logon_failure_is_seclogon(
                service_disabled_error,
                S::Disabled
            ));
            assert!(logon_failure_is_seclogon(
                service_disabled_error,
                S::Missing
            ));
            assert!(!logon_failure_is_seclogon(service_disabled_error, S::Ok));
        }
        assert!(logon_failure_is_seclogon(true, S::CannotRead));
        assert!(!logon_failure_is_seclogon(false, S::CannotRead));
    }

    #[test]
    fn seclogon_state_json_values() {
        let j = |s: SeclogonState| serde_json::to_value(s).unwrap();
        assert_eq!(j(SeclogonState::Ok), "ok");
        assert_eq!(j(SeclogonState::Disabled), "disabled");
        assert_eq!(j(SeclogonState::Missing), "missing");
        assert_eq!(j(SeclogonState::CannotRead), "cannot-read");
    }

    #[test]
    fn seclogon_disabled_error_state_and_message() {
        let d = SeclogonDisabled { missing: false };
        assert_eq!(d.state(), SeclogonState::Disabled);
        assert!(d.to_string().contains("startup type to Manual"));
        let m = SeclogonDisabled { missing: true };
        assert_eq!(m.state(), SeclogonState::Missing);
        assert!(m.to_string().contains("not present"));
    }

    /// The command ends with its session: whichever of the two ends
    /// first decides, the command when both have, and a holder that
    /// cannot be waited on is a holder that is gone.
    #[test]
    fn the_wait_ends_with_the_child_or_with_the_holder() {
        use windows::Win32::System::Threading::{CreateEventW, SetEvent};
        let event =
            || crate::util::OwnedHandle(unsafe { CreateEventW(None, true, false, None) }.unwrap());
        let (child, holder) = (event(), event());
        unsafe { SetEvent(holder.raw()) }.unwrap();
        assert_eq!(
            super::wait_for_child_or_holder(child.raw(), Some(holder.raw())),
            super::Ended::HolderGone
        );
        unsafe { SetEvent(child.raw()) }.unwrap();
        assert_eq!(
            super::wait_for_child_or_holder(child.raw(), Some(holder.raw())),
            super::Ended::Child
        );
        let holder = event();
        assert_eq!(
            super::wait_for_child_or_holder(child.raw(), Some(holder.raw())),
            super::Ended::Child
        );
        assert_eq!(
            super::wait_for_child_or_holder(child.raw(), None),
            super::Ended::Child
        );
        let running = event();
        let closed = windows::Win32::Foundation::HANDLE::default();
        assert_eq!(
            super::wait_for_child_or_holder(running.raw(), Some(closed)),
            super::Ended::HolderGone
        );
        let (child, holder) = (event(), event());
        let signal = holder.raw().0 as isize;
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            unsafe { SetEvent(windows::Win32::Foundation::HANDLE(signal as *mut _)) }.unwrap();
        });
        assert_eq!(
            super::wait_for_child_or_holder(child.raw(), Some(holder.raw())),
            super::Ended::HolderGone
        );
        t.join().unwrap();
    }

    #[test]
    fn stdin_pipe_name_shape() {
        let n = stdin_pipe_name(1234, &[0xab; 16]);
        assert_eq!(
            n,
            r"\\.\pipe\srt-win-stdin-1234-abababababababababababababababab"
        );
        let mut r = [0u8; 16];
        r[15] = 0x0f;
        assert!(stdin_pipe_name(1, &r).ends_with("-0000000000000000000000000000000f"));
        assert_ne!(stdin_pipe_name(1, &[0; 16]), stdin_pipe_name(1, &r));
    }

    #[test]
    fn stdin_pipe_flags() {
        assert_eq!(STDIN_PIPE_OPEN_MODE.0 & 0x3, 0x2);
        assert_ne!(STDIN_PIPE_OPEN_MODE.0 & 0x0008_0000, 0);
        assert_eq!(STDIN_PIPE_OPEN_MODE.0 & 0x4000_0000, 0);
        assert_eq!(STDIN_PIPE_MODE.0, 0x8);
        assert_eq!(STDIN_PIPE_MAX_INSTANCES, 1);
        // GENERIC_READ | FILE_WRITE_ATTRIBUTES; SQOS present at level ANONYMOUS.
        assert_eq!(STDIN_CLIENT_ACCESS, 0x8000_0100);
        assert_eq!(STDIN_CLIENT_FLAGS.0, 0x0010_0000);
    }

    /// The runner's end reads like an anonymous pipe and cannot impersonate.
    #[test]
    fn stdin_pipe_runner_end_is_a_client_end() {
        let name = fresh_stdin_pipe_name().unwrap();
        let pipe = make_stdin_pipe_named(&name).unwrap();

        // Read first: until data has been read through it, even a server end
        // is refused impersonation.
        let payload = b"spec-bytes";
        let mut wrote = 0u32;
        unsafe { WriteFile(pipe.broker.raw(), Some(payload), Some(&mut wrote), None) }.unwrap();
        assert_eq!(wrote as usize, payload.len());
        let mut buf = [0u8; 64];
        let mut read = 0u32;
        unsafe { ReadFile(pipe.runner.raw(), Some(&mut buf), Some(&mut read), None) }.unwrap();
        assert_eq!(&buf[..read as usize], payload);

        let imp = unsafe { ImpersonateNamedPipeClient(pipe.runner.raw()) };
        if imp.is_ok() {
            unsafe { RevertToSelf().unwrap() };
            panic!("ImpersonateNamedPipeClient succeeded on the runner's stdin end");
        }
        let server_end = |h: HANDLE| {
            let mut flags = NAMED_PIPE_MODE(0);
            unsafe { GetNamedPipeInfo(h, Some(&mut flags), None, None, None) }
                .map(|()| flags.0 & PIPE_SERVER_END.0 != 0)
        };
        assert!(
            !server_end(pipe.runner.raw()).expect("GetNamedPipeInfo(runner end)"),
            "the runner's stdin end is the pipe's SERVER end"
        );
        // The write-only server end may not be queryable; when it is, it must
        // read as the server end, or the check above proves nothing.
        if let Ok(is_server) = server_end(pipe.broker.raw()) {
            assert!(is_server, "the broker's end is not the pipe's server end");
        }

        let name_w = wstr(&name);
        let again = unsafe {
            CreateFileW(
                pcwstr(&name_w),
                STDIN_CLIENT_ACCESS,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                STDIN_CLIENT_FLAGS,
                None,
            )
        };
        let busy = again.expect_err("a second client connected to the stdin pipe");
        assert_eq!(busy.code(), ERROR_PIPE_BUSY.to_hresult());
        assert!(is_pipe_busy(
            &anyhow::Error::from(busy).context("CreateFileW(runner stdin client end)")
        ));
        assert!(
            make_stdin_pipe_named(&name).is_err(),
            "a second server was created under the stdin pipe's name"
        );

        // ERROR_BROKEN_PIPE is what a reader treats as EOF.
        drop(pipe.broker);
        let eof = unsafe { ReadFile(pipe.runner.raw(), Some(&mut buf), Some(&mut read), None) };
        assert_eq!(
            eof.unwrap_err().code(),
            ERROR_BROKEN_PIPE.to_hresult(),
            "reader must see ERROR_BROKEN_PIPE after the writer closes"
        );
    }

    #[test]
    fn a_busy_stdin_pipe_is_retried_once() {
        let busy = || anyhow::Error::from(windows::core::Error::from(ERROR_PIPE_BUSY));
        let other = || anyhow::Error::from(windows::core::Error::from(ERROR_BROKEN_PIPE));
        assert!(is_pipe_busy(&busy().context("connect")));
        assert!(!is_pipe_busy(&other().context("connect")));
        assert!(!is_pipe_busy(&anyhow!("not a system error")));

        let mut calls = 0;
        let r = once_more_if_pipe_busy(|| {
            calls += 1;
            if calls == 1 { Err(busy()) } else { Ok(calls) }
        });
        assert_eq!((r.unwrap(), calls), (2, 2));

        let mut calls = 0;
        let r: Result<()> = once_more_if_pipe_busy(|| {
            calls += 1;
            Err(busy())
        });
        assert!(r.is_err_and(|e| is_pipe_busy(&e)));
        assert_eq!(calls, 2);

        let mut calls = 0;
        let r: Result<()> = once_more_if_pipe_busy(|| {
            calls += 1;
            Err(other())
        });
        assert!(r.is_err());
        assert_eq!(calls, 1);
    }

    #[test]
    fn drive_letter_root() {
        assert_eq!(cwd_drive_root(r"Z:\work\repo"), Some(r"Z:\".into()));
        assert_eq!(cwd_drive_root("c:/work"), Some(r"C:\".into()));
        assert_eq!(cwd_drive_root("relative"), None);
    }

    #[test]
    fn unc_root() {
        assert_eq!(
            cwd_drive_root(r"\\srv\share\dir\f"),
            Some(r"\\srv\share\".into()),
        );
        assert_eq!(cwd_drive_root(r"\\srv\share"), Some(r"\\srv\share\".into()));
        // server-only (no share) is not a valid UNC root
        assert_eq!(cwd_drive_root(r"\\srv"), None);
    }

    #[test]
    fn device_and_extended_prefix_skipped() {
        // `\\?\` / `\\.\` are extended/device prefixes, not UNC —
        // left to the CPWLW post-check.
        assert_eq!(cwd_drive_root(r"\\?\C:\x"), None);
        assert_eq!(cwd_drive_root(r"\\.\pipe\x"), None);
    }

    #[test]
    fn sha256_matches_nist_vectors_and_stages_verified_binary() {
        assert_eq!(
            hex_of(&sha256_bytes(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex_of(&sha256_bytes(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex_of(&sha256_bytes(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );

        let root = std::env::temp_dir().join(format!(
            "srt-win-stage-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let payload = b"MZ-fake-srt-win-binary-payload-for-test";
        let want = sha256_bytes(payload);
        let hex = hex_of(&want);

        let staged1 = stage_exe_into_root(&root, payload, &want, &hex).unwrap();
        assert!(staged1.path.ends_with("srt-win.exe"));
        // While `staged1` holds `FILE_SHARE_READ`-only, any write open is denied.
        assert!(
            std::fs::OpenOptions::new()
                .write(true)
                .open(&staged1.path)
                .is_err(),
            "write open must fail while staged runner lock is held"
        );
        // Concurrent read/stage by another broker succeeds via fast-path.
        let staged2 = stage_exe_into_root(&root, payload, &want, &hex).unwrap();
        assert_eq!(staged1.path, staged2.path);
        drop(staged1);
        drop(staged2);
        let _ = std::fs::remove_dir_all(&root);
    }
}
