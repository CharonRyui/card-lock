use std::fs::File;
use std::io::{self, Read, Write};
use std::mem::{size_of, size_of_val};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub(crate) const SOCKET: &str = "/run/card-lock/control.sock";
pub(crate) const MAX_CARDS: usize = 64;
const FRAME_LIMIT: usize = 128 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Task {
    pub(crate) devices: Vec<u32>,
    pub(crate) name: String,
    pub(crate) estimate: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) enum Selection {
    Devices(Vec<u32>),
    Count {
        count: usize,
        visible: Option<Vec<u32>>,
    },
}

impl Selection {
    pub(crate) fn required(&self) -> usize {
        match self {
            Self::Devices(devices) => devices.len(),
            Self::Count { count, .. } => *count,
        }
    }

    pub(crate) fn permits(&self, id: u32) -> bool {
        match self {
            Self::Devices(devices)
            | Self::Count {
                visible: Some(devices),
                ..
            } => devices.binary_search(&id).is_ok(),
            Self::Count { visible: None, .. } => true,
        }
    }

    pub(crate) fn validate(&self) -> Result<()> {
        match self {
            Self::Devices(devices) => crate::validate_devices(devices),
            Self::Count { count, visible } => {
                ensure!(
                    (1..=MAX_CARDS).contains(count),
                    "--count must be between 1 and {MAX_CARDS}"
                );
                if let Some(devices) = visible {
                    crate::validate_devices(devices)?;
                }
                Ok(())
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct RunRequest {
    pub(crate) selection: Selection,
    pub(crate) name: String,
    pub(crate) estimate: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Identity {
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) unit: String,
    pub(crate) invocation: String,
    pub(crate) group: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) native: Option<NativeHandle>,
}

// Shared wire and registry format, even in builds without the native backend.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct NativeHandle {
    pub(crate) kind: i32,
    pub(crate) bytes: [u8; 8],
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Registration {
    pub(crate) identity: Identity,
    pub(crate) task: Task,
    pub(crate) started: String,
    pub(crate) phase: Phase,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum Phase {
    Starting,
    Running,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum State {
    Free,
    Busy,
    Blocked,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Card {
    pub(crate) id: u32,
    pub(crate) state: State,
    pub(crate) task: Option<Registration>,
    pub(crate) reason: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Conflict {
    Device {
        #[serde(flatten)]
        card: Box<Card>,
        // Older daemons only report the first conflict.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unavailable: Vec<u32>,
    },
    Count {
        requested: usize,
        available: usize,
    },
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Request {
    Start(RunRequest),
    Check(Selection),
    Attached,
    StopTask(String),
    Status,
    Purge(Vec<u32>),
    Confirm(bool),
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Reply {
    Challenge([u8; 32]),
    Attach,
    Granted { devices: Vec<u32>, task_id: String },
    Available,
    Unavailable(Conflict),
    Status(Vec<Card>),
    Preview(Vec<Registration>),
    Stopping,
    Error(String),
}

pub(crate) fn write(stream: &UnixStream, message: &impl Serialize) -> Result<()> {
    let data = serde_json::to_vec(message)?;
    ensure!(data.len() <= FRAME_LIMIT, "message too large");
    (&*stream).write_all(&(data.len() as u32).to_be_bytes())?;
    (&*stream).write_all(&data)?;
    Ok(())
}

pub(crate) fn read<T: DeserializeOwned>(stream: &UnixStream) -> Result<T> {
    let deadline = Instant::now() + stream.read_timeout()?.unwrap_or(Duration::from_secs(10));
    let mut size = [0; 4];
    read_until(stream, &mut size, deadline)?;
    let len = u32::from_be_bytes(size) as usize;
    ensure!(len != 0 && len <= FRAME_LIMIT, "invalid message length");
    let mut data = vec![0; len];
    read_until(stream, &mut data, deadline)?;
    Ok(serde_json::from_slice(&data)?)
}

fn read_until(stream: &UnixStream, mut bytes: &mut [u8], deadline: Instant) -> io::Result<()> {
    let mut fd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    while !bytes.is_empty() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        // SAFETY: fd is valid storage for one pollfd.
        let result = unsafe { libc::poll(&mut fd, 1, (remaining.as_millis() as i32).max(1)) };
        if result == 0 {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        match (&*stream).read(bytes) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => bytes = &mut bytes[n..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

pub(crate) fn credentials(stream: &UnixStream) -> io::Result<libc::ucred> {
    // SAFETY: getsockopt writes a ucred and its length into these buffers.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    if rc == 0 && len as usize == size_of::<libc::ucred>() {
        Ok(cred)
    } else if rc != 0 {
        Err(io::Error::last_os_error())
    } else {
        Err(io::ErrorKind::InvalidData.into())
    }
}

// The kernel associates this handle with the original socket connector,
// even if a copy of the client socket has since been passed elsewhere.
#[cfg(feature = "cgroup-v2")]
pub(crate) struct PeerProcess {
    peer: libc::ucred,
    pidfd: File,
}

#[cfg(feature = "cgroup-v2")]
impl PeerProcess {
    pub(crate) fn open(stream: &UnixStream, peer: libc::ucred) -> io::Result<Option<Self>> {
        let mut fd: RawFd = -1;
        let mut len = size_of::<RawFd>() as libc::socklen_t;
        // SAFETY: getsockopt writes a descriptor and length into these buffers.
        if unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERPIDFD,
                (&mut fd as *mut RawFd).cast(),
                &mut len,
            )
        } != 0
        {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(libc::ENOPROTOOPT) {
                Ok(None)
            } else {
                Err(error)
            };
        }
        // SAFETY: successful SO_PEERPIDFD returns a new, owned CLOEXEC descriptor.
        let pidfd = unsafe { File::from_raw_fd(fd) };
        Ok(Some(Self { peer, pidfd }))
    }

    // Older kernels: pin a candidate first, then require a fresh reply from
    // that PID/UID while the candidate is still alive. A passed socket alone
    // cannot authenticate the writer. Never accept a client-supplied PID.
    pub(crate) fn challenged(stream: &UnixStream, peer: libc::ucred) -> Result<Self> {
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, peer.pid, 0u32) };
        if fd < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let process = Self {
            peer,
            pidfd: unsafe { File::from_raw_fd(fd as RawFd) },
        };
        let enabled = 1i32;
        if unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PASSCRED,
                (&enabled as *const i32).cast(),
                size_of_val(&enabled) as _,
            )
        } != 0
        {
            return Err(io::Error::last_os_error().into());
        }
        let mut nonce = [0; 32];
        File::open("/dev/urandom")?.read_exact(&mut nonce)?;
        write(stream, &Reply::Challenge(nonce))?;
        let mut reply = [0; 32];
        let mut data = libc::iovec {
            iov_base: reply.as_mut_ptr().cast(),
            iov_len: reply.len(),
        };
        let (mut control, capacity) =
            ancillary(size_of::<libc::ucred>().div_ceil(size_of::<RawFd>()));
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut data;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = capacity as _;
        let received = unsafe {
            libc::recvmsg(
                stream.as_raw_fd(),
                &mut msg,
                libc::MSG_CMSG_CLOEXEC | libc::MSG_WAITALL,
            )
        };
        if received < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let mut sender_matches = false;
        // Close any unsolicited rights actually delivered (also on truncation).
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET {
                    match (*cmsg).cmsg_type {
                        libc::SCM_CREDENTIALS
                            if (*cmsg).cmsg_len as usize
                                == libc::CMSG_LEN(size_of::<libc::ucred>() as _) as usize =>
                        {
                            let sender =
                                libc::CMSG_DATA(cmsg).cast::<libc::ucred>().read_unaligned();
                            sender_matches = sender.pid == peer.pid && sender.uid == peer.uid;
                        }
                        libc::SCM_RIGHTS => {
                            let n = ((*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize)
                                / size_of::<RawFd>();
                            for i in 0..n {
                                drop(File::from_raw_fd(
                                    libc::CMSG_DATA(cmsg)
                                        .cast::<RawFd>()
                                        .add(i)
                                        .read_unaligned(),
                                ));
                            }
                        }
                        _ => (),
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
            }
        }
        ensure!(
            received == reply.len() as isize
                && msg.msg_flags & libc::MSG_CTRUNC == 0
                && sender_matches
                && reply == nonce,
            "task supervisor challenge failed"
        );
        process.ensure_alive()?;
        Ok(process)
    }

    pub(crate) fn pid(&self) -> libc::pid_t {
        self.peer.pid
    }

    pub(crate) fn verify(&self) -> Result<()> {
        let status = self.read("status")?;
        let uids = status.lines().find_map(|line| line.strip_prefix("Uid:"));
        let uid = self.peer.uid.to_string();
        ensure!(
            uids.is_some_and(|uids| uids.split_whitespace().eq([uid.as_str(); 4])),
            "supervisor no longer belongs to the submitting user"
        );
        Ok(())
    }

    pub(crate) fn read(&self, entry: &str) -> Result<String> {
        self.ensure_alive()?;
        let value = std::fs::read_to_string(format!("/proc/{}/{entry}", self.pid()))?;
        self.ensure_alive()?;
        Ok(value)
    }

    fn ensure_alive(&self) -> Result<()> {
        let mut poll = libc::pollfd {
            fd: self.pidfd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            // SAFETY: poll points to one initialized pollfd, and never blocks.
            match unsafe { libc::poll(&mut poll, 1, 0) } {
                0 => return Ok(()),
                n if n > 0 => anyhow::bail!("task supervisor exited"),
                _ => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error.into());
                    }
                }
            }
        }
    }
}

fn ancillary(count: usize) -> (Vec<usize>, usize) {
    // SAFETY: CMSG_SPACE computes metadata size for the bounded fd count.
    let capacity = unsafe { libc::CMSG_SPACE((count * size_of::<RawFd>()) as _) } as usize;
    (vec![0; capacity.div_ceil(size_of::<usize>())], capacity)
}

#[cfg(not(feature = "cgroup-v2"))]
pub(crate) fn send_fds(socket: &impl AsRawFd, message: &[u8], fds: &[RawFd]) -> io::Result<()> {
    let (mut control, capacity) = ancillary(fds.len());
    let mut data = libc::iovec {
        iov_base: message.as_ptr().cast_mut().cast(),
        iov_len: message.len(),
    };
    // SAFETY: the buffers are aligned, appropriately sized, and live for sendmsg.
    let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
    header.msg_iov = &mut data;
    header.msg_iovlen = 1;
    header.msg_control = control.as_mut_ptr().cast();
    header.msg_controllen = capacity as _;
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&header);
        (*cmsg).cmsg_len = libc::CMSG_LEN(size_of_val(fds) as _) as _;
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(cmsg).cast(), fds.len());
    }
    loop {
        let rc = unsafe { libc::sendmsg(socket.as_raw_fd(), &header, libc::MSG_NOSIGNAL) };
        if rc >= 0 {
            return if rc as usize == message.len() {
                Ok(())
            } else {
                Err(io::ErrorKind::WriteZero.into())
            };
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(not(feature = "cgroup-v2"))]
pub(crate) fn receive_fds(socket: &UnixStream, count: usize) -> Result<Vec<File>> {
    ensure!(
        (1..=MAX_CARDS).contains(&count),
        "invalid lock descriptor count"
    );
    let (mut control, capacity) = ancillary(count);
    let mut marker = 0u8;
    let mut data = libc::iovec {
        iov_base: (&mut marker as *mut u8).cast(),
        iov_len: 1,
    };
    // SAFETY: the buffers are aligned, appropriately sized, and live for recvmsg.
    let mut header: libc::msghdr = unsafe { std::mem::zeroed() };
    header.msg_iov = &mut data;
    header.msg_iovlen = 1;
    header.msg_control = control.as_mut_ptr().cast();
    header.msg_controllen = capacity as _;
    let received = loop {
        let rc = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut header, libc::MSG_CMSG_CLOEXEC) };
        if rc >= 0 {
            break rc;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error.into());
        }
    };
    let mut fds = Vec::new();
    // SAFETY: the kernel populates SCM_RIGHTS with newly owned, valid descriptors.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&header);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let len =
                    ((*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / size_of::<RawFd>();
                let data = libc::CMSG_DATA(cmsg).cast::<RawFd>();
                for i in 0..len {
                    fds.push(File::from_raw_fd(*data.add(i)));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&header, cmsg);
        }
    }
    ensure!(
        received == 1
            && marker == b'L'
            && header.msg_flags & libc::MSG_CTRUNC == 0
            && fds.len() == count,
        "invalid lock descriptor transfer"
    );
    Ok(fds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_conflicts_can_be_read_by_old_and_new_clients() {
        #[derive(Deserialize)]
        enum OldConflict {
            Device(Card),
        }

        let old_message = r#"{"Device":{"id":0,"state":"Blocked","task":null,"reason":null}}"#;
        let Conflict::Device { card, unavailable } = serde_json::from_str(old_message).unwrap()
        else {
            panic!("expected a device conflict");
        };
        assert_eq!(card.id, 0);
        assert!(unavailable.is_empty());

        let new_message = serde_json::to_string(&Conflict::Device {
            card,
            unavailable: vec![0, 2],
        })
        .unwrap();
        let OldConflict::Device(card) = serde_json::from_str(&new_message).unwrap();
        assert_eq!(card.id, 0);
        assert!(matches!(
            serde_json::from_str(&new_message).unwrap(),
            Conflict::Device { unavailable, .. } if unavailable == [0, 2]
        ));
    }

    #[cfg(feature = "cgroup-v2")]
    #[test]
    fn old_kernel_challenge_checks_sender_and_nonce() {
        use std::process::{Command, Stdio};
        for mode in ["connector", "wrong-nonce", "other-writer"] {
            let (server, mut client) = UnixStream::pair().unwrap();
            let peer = credentials(&server).unwrap();
            server
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let writer = std::thread::spawn(move || {
                let Reply::Challenge(mut nonce) = read(&client).unwrap() else {
                    panic!()
                };
                if mode == "wrong-nonce" {
                    nonce[0] ^= 1;
                }
                if mode == "other-writer" {
                    let mut child = Command::new("/bin/cat")
                        .stdin(Stdio::piped())
                        .stdout(Stdio::from(std::os::fd::OwnedFd::from(client)))
                        .spawn()
                        .unwrap();
                    child.stdin.take().unwrap().write_all(&nonce).unwrap();
                    assert!(child.wait().unwrap().success());
                } else {
                    client.write_all(&nonce).unwrap();
                }
            });
            assert_eq!(
                PeerProcess::challenged(&server, peer).is_ok(),
                mode == "connector",
                "{mode}"
            );
            writer.join().unwrap();
        }
    }

    #[cfg(not(feature = "cgroup-v2"))]
    #[test]
    fn a_transferred_descriptor_preserves_the_kernel_lock_until_last_close() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let probe = File::open(file.path()).unwrap();
        let holder = file.reopen().unwrap();
        let (sender, receiver) = UnixStream::pair().unwrap();
        // SAFETY: each descriptor belongs to a live File.
        let lock =
            |file: &File| unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(lock(&holder), 0);
        send_fds(&sender, b"L", &[holder.as_raw_fd()]).unwrap();
        drop(holder);
        let received = receive_fds(&receiver, 1).unwrap();
        assert_eq!(lock(&probe), -1);
        assert_eq!(io::Error::last_os_error().kind(), io::ErrorKind::WouldBlock);
        assert!(
            unsafe { libc::fcntl(received[0].as_raw_fd(), libc::F_GETFD) } & libc::FD_CLOEXEC != 0
        );
        drop(received);
        assert_eq!(lock(&probe), 0);
    }
}
