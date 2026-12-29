//! The daemon's local socket, on every desktop platform: a Unix socket on
//! macOS and Linux, a named pipe on Windows (`Paths::socket_file` names
//! either). The daemon listens with [`Listener`]; the app, the CLI, the MCP
//! bridge and `agentloftd bridge` connect with [`connect`]. Both ends carry
//! the same length-prefixed frames.

use std::io;
use std::path::Path;

#[cfg(unix)]
pub use unix::*;
#[cfg(windows)]
pub use windows::*;

/// Why the program at the other end of the socket isn't talked to.
#[derive(Debug)]
pub enum Refused {
    /// It runs as another user.
    OtherUser,
    /// Whose it is couldn't be found out, which is no reason to trust it:
    /// the system call that failed, and how.
    Unverified { call: &'static str, err: io::Error },
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OtherUser => write!(f, "it is another user's program"),
            Self::Unverified { call, err } => {
                write!(f, "couldn't verify whose program it is: {call}: {err}")
            }
        }
    }
}

impl std::error::Error for Refused {}

/// Start `cmd` apart from this process, as the daemon is: its own process
/// group (signals for this one's terminal don't reach it) and, on Windows,
/// no console window. The daemon's children (git, agents, shells) share its
/// hidden console, so none of them flashes a window either.
pub fn detach(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
}

#[cfg(unix)]
mod unix {
    use super::*;

    /// The daemon's end of one connection.
    pub type ServerStream = tokio::net::UnixStream;
    /// A client's end of the connection.
    pub type ClientStream = tokio::net::UnixStream;

    pub async fn connect(socket: &Path) -> io::Result<ClientStream> {
        tokio::net::UnixStream::connect(socket).await
    }

    pub struct Listener(tokio::net::UnixListener);

    impl Listener {
        /// Listen at `socket`, replacing a stale socket file left there.
        pub async fn bind(socket: &Path) -> io::Result<Self> {
            let _ = std::fs::remove_file(socket);
            let listener = tokio::net::UnixListener::bind(socket)?;
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
            Ok(Self(listener))
        }

        pub async fn accept(&mut self) -> io::Result<ServerStream> {
            self.0.accept().await.map(|(stream, _)| stream)
        }
    }

    /// Remove what [`Listener::bind`] left behind.
    pub fn unbind(socket: &Path) {
        let _ = std::fs::remove_file(socket);
    }

    /// Only the user who owns the data home may connect.
    pub fn check_peer(stream: &ServerStream, home_dir: &Path) -> Result<(), Refused> {
        use std::os::unix::fs::MetadataExt as _;
        let unverified = |call| move |err| Refused::Unverified { call, err };
        let cred = stream.peer_cred().map_err(unverified("peer_cred"))?;
        let meta = std::fs::metadata(home_dir).map_err(unverified("stat the data home"))?;
        if cred.uid() == meta.uid() {
            Ok(())
        } else {
            Err(Refused::OtherUser)
        }
    }
}

#[cfg(windows)]
mod windows {
    use super::*;
    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
    };
    use windows_sys::Win32::Foundation::HANDLE;

    pub type ServerStream = NamedPipeServer;
    pub type ClientStream = NamedPipeClient;

    /// All of the pipe's instances are taken: wait for one to free up.
    const ERROR_PIPE_BUSY: i32 = 231;

    pub async fn connect(socket: &Path) -> io::Result<ClientStream> {
        // Before the daemon looks at who connected.
        static VERIFIABLE: std::sync::Once = std::sync::Once::new();
        VERIFIABLE.call_once(|| {
            // SAFETY: a constant that stands for this process; never closed.
            #[allow(unsafe_code)]
            let this = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcess() };
            // Most connections work without it.
            if let Err(err) = let_user_verify(this) {
                tracing::warn!("couldn't let this user's programs verify this one: {err}");
            }
        });
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match ClientOptions::new().open(socket.as_os_str()) {
                Ok(client) => {
                    // Anyone may make a pipe of a name nobody holds: another
                    // user's program could be serving ours while the daemon
                    // isn't running, and hear everything the app says.
                    return match pipe_process(&client, false).and_then(same_user) {
                        Ok(()) => Ok(client),
                        Err(refused) => Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!("not using what serves Agentloft's pipe: {refused}"),
                        )),
                    };
                }
                Err(err)
                    if err.raw_os_error() == Some(ERROR_PIPE_BUSY)
                        && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// A named pipe serves one client per instance: the listener keeps
    /// one instance waiting, and makes the next as each client arrives.
    pub struct Listener {
        name: std::ffi::OsString,
        next: NamedPipeServer,
    }

    impl Listener {
        pub async fn bind(socket: &Path) -> io::Result<Self> {
            let name = socket.as_os_str().to_owned();
            // The first instance: refused while any instance of this pipe
            // exists, so nobody else can be serving it under our name.
            // Remote (SMB) clients are refused by default; the default
            // security lets only this user (and administrators) write to it.
            // A daemon that just stopped may still be closing its instances
            // (the home's lock is already free): give them a moment.
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                match ServerOptions::new().first_pipe_instance(true).create(&name) {
                    Ok(next) => return Ok(Self { name, next }),
                    Err(err)
                        if err.kind() == io::ErrorKind::PermissionDenied
                            && tokio::time::Instant::now() < deadline =>
                    {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                    Err(err) => return Err(err),
                }
            }
        }

        pub async fn accept(&mut self) -> io::Result<ServerStream> {
            self.next.connect().await?;
            let next = ServerOptions::new().create(&self.name)?;
            Ok(std::mem::replace(&mut self.next, next))
        }
    }

    /// A pipe disappears with its last handle.
    pub fn unbind(_socket: &Path) {}

    /// Only this user's programs (the pipe's default security already lets
    /// only them, administrators and the system write to it).
    pub fn check_peer(stream: &ServerStream, _home_dir: &Path) -> Result<(), Refused> {
        pipe_process(stream, true).and_then(same_user)
    }

    /// The system call `call` just failed.
    fn unverified(call: &'static str) -> Refused {
        Refused::Unverified {
            call,
            err: io::Error::last_os_error(),
        }
    }

    /// The process at the other end of a pipe: its client (`client`) or
    /// its server.
    #[allow(unsafe_code)]
    fn pipe_process(
        pipe: &impl std::os::windows::io::AsRawHandle,
        client: bool,
    ) -> Result<u32, Refused> {
        use windows_sys::Win32::System::Pipes::{
            GetNamedPipeClientProcessId, GetNamedPipeServerProcessId,
        };
        let handle = pipe.as_raw_handle();
        let mut pid = 0u32;
        // SAFETY: a live pipe handle, and a place for the id.
        let ok = unsafe {
            if client {
                GetNamedPipeClientProcessId(handle, &mut pid)
            } else {
                GetNamedPipeServerProcessId(handle, &mut pid)
            }
        };
        if ok == 0 {
            return Err(unverified(if client {
                "GetNamedPipeClientProcessId"
            } else {
                "GetNamedPipeServerProcessId"
            }));
        }
        Ok(pid)
    }

    /// Whether process `pid` runs as the user this one does.
    fn same_user(pid: u32) -> Result<(), Refused> {
        if process_user(Some(pid))? == process_user(None)? {
            Ok(())
        } else {
            Err(Refused::OtherUser)
        }
    }

    /// The account (SID, as bytes) process `pid` runs as; `None`: this one.
    #[allow(unsafe_code)]
    fn process_user(pid: Option<u32>) -> Result<Vec<u8>, Refused> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::Security::{
            GetLengthSid, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
        };
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        // SAFETY: every handle is checked before use and closed after (a
        // failure's error is read before that); the token's user is read
        // from a buffer aligned for it, within the length the system wrote.
        unsafe {
            let process: HANDLE = match pid {
                Some(pid) => OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid),
                None => GetCurrentProcess(),
            };
            if process.is_null() {
                return Err(unverified("OpenProcess"));
            }
            let mut token: HANDLE = std::ptr::null_mut();
            let opened = if OpenProcessToken(process, TOKEN_QUERY, &mut token) != 0 {
                Ok(())
            } else {
                Err(unverified("OpenProcessToken"))
            };
            if pid.is_some() {
                CloseHandle(process);
            }
            opened?;
            // u64s: aligned for the pointers in TOKEN_USER.
            let mut buf = vec![0u64; 64];
            let mut len = 0u32;
            let read = if GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr().cast(),
                (buf.len() * 8) as u32,
                &mut len,
            ) != 0
            {
                Ok(())
            } else {
                Err(unverified("GetTokenInformation"))
            };
            CloseHandle(token);
            read?;
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            let sid = user.User.Sid;
            let n = GetLengthSid(sid) as usize;
            Ok(std::slice::from_raw_parts(sid as *const u8, n).to_vec())
        }
    }

    /// Let this user's other programs see whose `process` is, as
    /// [`process_user`] asks: nothing else about it, and nobody else.
    ///
    /// An elevated process (what SSH starts for an administrator) is open
    /// only to administrators, the system and its own logon session. The
    /// daemon the desktop app started is none of these, though its user is
    /// the same, so it couldn't verify the bridge and turned it away. The
    /// process and its token are guarded separately.
    #[allow(unsafe_code)]
    fn let_user_verify(process: HANDLE) -> Result<(), Refused> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::Security::TOKEN_QUERY;
        use windows_sys::Win32::Storage::FileSystem::{READ_CONTROL, WRITE_DAC};
        use windows_sys::Win32::System::Threading::{
            OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        let user = process_user(None)?;
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: the caller's live process handle; the token's is checked
        // before use and closed after.
        unsafe {
            allow(process, &user, PROCESS_QUERY_LIMITED_INFORMATION)?;
            if OpenProcessToken(process, READ_CONTROL | WRITE_DAC, &mut token) == 0 {
                return Err(unverified("OpenProcessToken"));
            }
            let allowed = allow(token, &user, TOKEN_QUERY);
            CloseHandle(token);
            allowed
        }
    }

    /// Add `rights` for the account `sid` to who may open `object`, keeping
    /// every entry already there.
    ///
    /// # Safety
    /// `object` is a live handle to a kernel object, open for `READ_CONTROL`
    /// and `WRITE_DAC`, and `sid` holds a valid SID.
    #[allow(unsafe_code)]
    unsafe fn allow(object: HANDLE, sid: &[u8], rights: u32) -> Result<(), Refused> {
        use windows_sys::Win32::Foundation::LocalFree;
        use windows_sys::Win32::Security::Authorization::{
            EXPLICIT_ACCESS_W, GRANT_ACCESS, GetSecurityInfo, NO_MULTIPLE_TRUSTEE,
            SE_KERNEL_OBJECT, SetEntriesInAclW, SetSecurityInfo, TRUSTEE_IS_SID, TRUSTEE_IS_USER,
            TRUSTEE_W,
        };
        use windows_sys::Win32::Security::{ACL, DACL_SECURITY_INFORMATION, NO_INHERITANCE};
        // These return their error instead of setting the thread's.
        let done = |call, code: u32| match code {
            0 => Ok(()),
            code => Err(Refused::Unverified {
                call,
                err: io::Error::from_raw_os_error(code as i32),
            }),
        };
        let entry = EXPLICIT_ACCESS_W {
            grfAccessPermissions: rights,
            grfAccessMode: GRANT_ACCESS,
            grfInheritance: NO_INHERITANCE,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: std::ptr::null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_USER,
                // By `TrusteeForm`, a SID and not a name; only read.
                ptstrName: sid.as_ptr() as *mut u16,
            },
        };
        let mut current: *mut ACL = std::ptr::null_mut();
        let mut new: *mut ACL = std::ptr::null_mut();
        let mut descriptor = std::ptr::null_mut();
        // SAFETY: the handle and SID are the caller's; `current` points into
        // `descriptor`, and both that and `new` are freed once, after use.
        unsafe {
            done(
                "GetSecurityInfo",
                GetSecurityInfo(
                    object,
                    SE_KERNEL_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut current,
                    std::ptr::null_mut(),
                    &mut descriptor,
                ),
            )?;
            // No list at all lets everyone in: one with only our entry
            // would shut the others out.
            let changed = if current.is_null() {
                Ok(())
            } else {
                done(
                    "SetEntriesInAclW",
                    SetEntriesInAclW(1, &entry, current, &mut new),
                )
                .and_then(|()| {
                    done(
                        "SetSecurityInfo",
                        SetSecurityInfo(
                            object,
                            SE_KERNEL_OBJECT,
                            DACL_SECURITY_INFORMATION,
                            std::ptr::null_mut(),
                            std::ptr::null_mut(),
                            new,
                            std::ptr::null(),
                        ),
                    )
                })
            };
            LocalFree(new.cast());
            LocalFree(descriptor);
            changed
        }
    }

    #[cfg(test)]
    #[allow(unsafe_code)]
    mod tests {
        use super::*;
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
        use windows_sys::Win32::Security::Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW,
            SDDL_REVISION_1,
        };
        use windows_sys::Win32::Security::*;
        use windows_sys::Win32::Storage::FileSystem::WRITE_DAC;
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_VM_READ,
        };

        fn wide(s: &str) -> Vec<u16> {
            s.encode_utf16().chain([0]).collect()
        }

        fn ok(result: i32) {
            assert_ne!(result, 0, "{}", io::Error::last_os_error());
        }

        /// Open `process` and its token only to the system and
        /// administrators, as an elevated process of another logon session
        /// is to the desktop's programs.
        fn close_to_the_user(process: HANDLE) {
            let sddl = wide("D:(A;;GA;;;SY)(A;;GA;;;BA)");
            let mut descriptor = std::ptr::null_mut();
            let mut token: HANDLE = std::ptr::null_mut();
            // SAFETY: a live process handle; what is made here is freed here.
            unsafe {
                ok(ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    std::ptr::null_mut(),
                ));
                ok(OpenProcessToken(process, WRITE_DAC, &mut token));
                for object in [process, token] {
                    ok(SetKernelObjectSecurity(
                        object,
                        DACL_SECURITY_INFORMATION,
                        descriptor,
                    ));
                }
                CloseHandle(token);
                LocalFree(descriptor);
            }
        }

        /// Run `f` as this user's desktop programs run: no administrator's
        /// rights, medium integrity.
        fn not_elevated<T>(f: impl FnOnce() -> T) -> T {
            let medium = wide("S-1-16-8192");
            let mut own: HANDLE = std::ptr::null_mut();
            let mut limited: HANDLE = std::ptr::null_mut();
            let mut label: PSID = std::ptr::null_mut();
            // SAFETY: handles are checked and closed here; the thread is
            // its own again before anything is asserted about `f`.
            unsafe {
                ok(OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_ALL_ACCESS,
                    &mut own,
                ));
                ok(CreateRestrictedToken(
                    own,
                    LUA_TOKEN,
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    &mut limited,
                ));
                ok(ConvertStringSidToSidW(medium.as_ptr(), &mut label));
                let integrity = TOKEN_MANDATORY_LABEL {
                    Label: SID_AND_ATTRIBUTES {
                        Sid: label,
                        Attributes: 0x20, // SE_GROUP_INTEGRITY
                    },
                };
                ok(SetTokenInformation(
                    limited,
                    TokenIntegrityLevel,
                    (&raw const integrity).cast(),
                    size_of_val(&integrity) as u32 + GetLengthSid(label),
                ));
                ok(ImpersonateLoggedOnUser(limited));
                let result = f();
                ok(RevertToSelf());
                LocalFree(label);
                CloseHandle(limited);
                CloseHandle(own);
                result
            }
        }

        #[test]
        fn an_elevated_program_can_be_verified_and_nothing_more() {
            // Waits for a key that never comes.
            let mut child = std::process::Command::new("cmd")
                .args(["/d", "/c", "pause"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let process = child.as_raw_handle();
            let pid = child.id();
            // The daemon can always ask about itself; this test, however it
            // was started, should too.
            // SAFETY: a constant that stands for this process.
            let_user_verify(unsafe { GetCurrentProcess() }).unwrap();
            close_to_the_user(process);
            let before = not_elevated(|| same_user(pid));
            let granted = let_user_verify(process);
            let after = not_elevated(|| same_user(pid));
            // SAFETY: a handle opened here is closed here.
            let readable = not_elevated(|| unsafe {
                let handle = OpenProcess(PROCESS_VM_READ, 0, pid);
                !handle.is_null() && CloseHandle(handle) != 0
            });
            let _ = child.kill();
            let _ = child.wait();

            match before {
                Err(Refused::Unverified { call, err }) => {
                    assert_eq!((call, err.raw_os_error()), ("OpenProcess", Some(5)));
                }
                other => panic!("a program that can't be verified: {other:?}"),
            }
            granted.unwrap();
            after.unwrap();
            assert!(!readable, "it may be verified, not read");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_says_whether_the_user_was_known() {
        assert_eq!(
            Refused::OtherUser.to_string(),
            "it is another user's program"
        );
        let said = Refused::Unverified {
            call: "OpenProcess",
            err: io::Error::from_raw_os_error(5),
        }
        .to_string();
        assert!(said.contains("couldn't verify"), "{said}");
        assert!(said.contains("OpenProcess"), "{said}");
        assert!(said.contains("os error 5"), "{said}");
        assert!(!said.contains("another user"), "{said}");
    }
}
