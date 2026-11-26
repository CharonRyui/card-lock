use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, SecondsFormat, Utc};

use crate::locks;
use crate::manager::{Manager, Observation};
use crate::protocol::{
    self, Card, Conflict, Phase, Registration, Reply, Request, RunRequest, Selection, State, Task,
};
use crate::registry::Registry;
use crate::{parse_devices, validate_devices, validate_request};

const DIRECTORY: &str = "/run/card-lock";
const MAX_CONNECTIONS: usize = 32;
const REVIEW_INTERVAL: Duration = Duration::from_secs(2);

struct Broker {
    manager: Manager,
    state: Mutex<Book>,
}

struct Book {
    directory: PathBuf,
    devices: Vec<u32>,
    registry: Option<Registry>,
    tasks: Vec<Registration>,
    observations: BTreeMap<String, Observation>,
    held: BTreeMap<String, Vec<File>>,
}

impl Book {
    fn open(directory: PathBuf, devices: Vec<u32>) -> Result<Self> {
        locks::check_directory(&directory)?;
        let existing_locks = fs::read_dir(&directory)?
            .filter_map(|entry| entry.ok())
            .any(|entry| {
                let name = entry.file_name();
                name.to_str()
                    .is_some_and(|name| name.starts_with("card-") && name.ends_with(".lock"))
            });
        let (registry, tasks) = match Registry::open(
            &directory.join("registry.sqlite3"),
            existing_locks,
        )
        .and_then(|registry| {
            let tasks = registry.read()?;
            Ok((registry, tasks))
        }) {
            Ok((registry, tasks)) => (Some(registry), tasks),
            Err(error) => {
                eprintln!(
                    "card-lock daemon: registry unavailable; all configured cards blocked: {error:#}"
                );
                (None, Vec::new())
            }
        };
        if registry.is_some() {
            for card in &devices {
                locks::lock(&card_path(&directory, *card), true)?;
            }
        }
        Ok(Self {
            directory,
            devices,
            registry,
            tasks,
            observations: BTreeMap::new(),
            held: BTreeMap::new(),
        })
    }

    fn ensure_devices(&self, devices: &[u32]) -> Result<()> {
        validate_devices(devices)?;
        for card in devices {
            ensure!(
                self.devices.binary_search(card).is_ok(),
                "card {card} is not managed by this daemon"
            );
        }
        Ok(())
    }

    fn try_cards(&self, selection: &Selection) -> Result<Result<Vec<(u32, File)>, Conflict>> {
        let candidates = match selection {
            Selection::Devices(devices) => {
                self.ensure_devices(devices)?;
                devices.clone()
            }
            Selection::Count { .. } => {
                let mut candidates = self
                    .devices
                    .iter()
                    .copied()
                    .filter(|&id| selection.permits(id))
                    .collect::<Vec<_>>();
                ensure!(
                    candidates.len() >= selection.required(),
                    "--count {} exceeds the {} visible, managed cards",
                    selection.required(),
                    candidates.len()
                );
                fastrand::shuffle(&mut candidates);
                candidates
            }
        };
        let mut files = Vec::new();
        for id in candidates {
            if let Some(file) = self.try_card(id)? {
                files.push((id, file));
                if files.len() == selection.required() {
                    files.sort_unstable_by_key(|&(id, _)| id);
                    return Ok(Ok(files));
                }
                continue;
            }
            if matches!(selection, Selection::Devices(_)) {
                return Ok(Err(Conflict::Device {
                    card: Box::new(self.card(id)),
                    unavailable: Vec::new(),
                }));
            }
        }
        Ok(Err(Conflict::Count {
            requested: selection.required(),
            available: files.len(),
        }))
    }

    fn try_card(&self, id: u32) -> Result<Option<File>> {
        ensure!(
            self.registry.is_some(),
            "registration database unavailable; see daemon journal"
        );
        // A registered task may still own its cgroup even if the kernel lock is free.
        if self
            .tasks
            .iter()
            .any(|task| task.task.devices.contains(&id))
        {
            return Ok(None);
        }
        locks::lock(&card_path(&self.directory, id), false)
    }

    fn check(&self, selection: &Selection) -> Result<Option<Conflict>> {
        selection.validate()?;
        match selection {
            Selection::Devices(devices) => {
                self.ensure_devices(devices)?;
                let mut unavailable = Vec::new();
                for &id in devices {
                    if self.try_card(id)?.is_none() {
                        unavailable.push(id);
                    }
                }
                Ok(unavailable.first().copied().map(|id| Conflict::Device {
                    card: Box::new(self.card(id)),
                    unavailable,
                }))
            }
            Selection::Count { .. } => Ok(self.try_cards(selection)?.err()),
        }
    }

    fn card(&self, id: u32) -> Card {
        let mut row = Card {
            id,
            state: State::Blocked,
            task: None,
            reason: None,
        };
        if self.registry.is_none() {
            row.reason = Some("registration database unavailable; see daemon journal".into());
            return row;
        }
        if let Some(task) = self
            .tasks
            .iter()
            .find(|task| task.task.devices.contains(&id))
        {
            row.task = Some(task.clone());
            let observation = self.observations.get(&task.identity.invocation);
            row.reason = Some(
                match (task.phase, observation) {
                    (Phase::Starting, Some(Observation::Unknown(reason))) => reason,
                    (Phase::Starting, _) => "startup handoff pending or being recovered",
                    (_, Some(Observation::Unknown(reason))) => reason,
                    (_, Some(Observation::Matching { stopping: false }))
                        if self.held.contains_key(&task.identity.invocation) =>
                    {
                        row.state = State::Busy;
                        "occupied"
                    }
                    (_, Some(Observation::Matching { stopping: true })) => {
                        "task is stopping; waiting for worker exit"
                    }
                    (_, Some(Observation::Matching { .. })) => "waiting to recover kernel locks",
                    (_, Some(Observation::Ended)) => {
                        "task ended; waiting for all kernel locks to be released"
                    }
                    _ => "awaiting systemd reconciliation",
                }
                .into(),
            );
            return row;
        }
        match locks::lock(&card_path(&self.directory, id), false) {
            Ok(Some(_)) => row.state = State::Free,
            Ok(None) => row.reason = Some("kernel lock has no matching registration".into()),
            Err(_) => row.reason = Some("could not check kernel lock".into()),
        }
        row
    }

    fn transact<T>(&mut self, change: impl FnOnce(&mut Registry) -> Result<T>) -> Result<T> {
        let result = change(
            self.registry
                .as_mut()
                .context("registration database unavailable")?,
        );
        if let Err(error) = &result {
            eprintln!("card-lock daemon: storage operation failed; blocking all cards: {error:#}");
            self.registry = None;
        }
        result.context("registry operation failed; see daemon journal")
    }
}

fn card_path(directory: &Path, card: u32) -> PathBuf {
    directory.join(format!("card-{card}.lock"))
}

impl Broker {
    fn reconcile(&self) {
        let tasks = self.state.lock().unwrap().tasks.clone();
        for task in tasks {
            let observation = self.manager.observe(&task.identity);
            let mut state = self.state.lock().unwrap();
            let id = &task.identity.invocation;
            if state.registry.is_none()
                || !state
                    .tasks
                    .iter()
                    .any(|current| current.identity == task.identity && current.phase == task.phase)
            {
                continue;
            }
            // Registrations reserve cards even while the daemon is down. On
            // recovery, reacquire all files before reporting a healthy task.
            if !state.held.contains_key(id) {
                let locks = task
                    .task
                    .devices
                    .iter()
                    .map(|&card| locks::lock(&card_path(&state.directory, card), false))
                    .collect::<Result<Option<Vec<File>>>>();
                if let Ok(Some(files)) = locks {
                    state.held.insert(id.clone(), files);
                }
            }
            if observation == Observation::Ended
                && state.held.contains_key(id)
                && state.transact(|registry| registry.remove(&task)).is_ok()
            {
                state
                    .tasks
                    .retain(|current| &current.identity.invocation != id);
                state.observations.remove(id);
                state.held.remove(id);
                continue;
            }
            state.observations.insert(id.to_owned(), observation);
        }
    }

    fn start(&self, socket: &UnixStream, peer: libc::ucred, request: RunRequest) -> Result<()> {
        validate_request(&request)?;
        // Avoid creating a scope for a known conflict. Check again under the
        // book lock once the scope is ready; another task can win meanwhile.
        let conflict = self
            .state
            .lock()
            .unwrap()
            .try_cards(&request.selection)?
            .err();
        if let Some(conflict) = conflict {
            return protocol::write(socket, &Reply::Unavailable(conflict));
        }
        let name: String = (0..24).map(|_| fastrand::alphanumeric()).collect();
        let scope = self.manager.prepare(peer, socket, &name)?;
        let registration = {
            let mut state = self.state.lock().unwrap();
            let (devices, files): (Vec<_>, Vec<_>) = match state.try_cards(&request.selection)? {
                Ok(locked) => locked.into_iter().unzip(),
                Err(conflict) => {
                    drop(state);
                    return protocol::write(socket, &Reply::Unavailable(conflict));
                }
            };
            let registration = Registration {
                identity: scope.identity.clone(),
                task: Task {
                    devices,
                    name: request.name,
                    estimate: request.estimate,
                },
                started: DateTime::<Utc>::from(std::time::SystemTime::now())
                    .to_rfc3339_opts(SecondsFormat::Secs, true),
                phase: Phase::Starting,
            };
            state.transact(|registry| registry.insert(&registration))?;
            state
                .held
                .insert(registration.identity.invocation.clone(), files);
            state.tasks.push(registration.clone());
            registration
        };
        if let Some(attachment) = scope.attachment() {
            protocol::write(socket, &Reply::Attach)?;
            protocol::send_fds(socket, b"L", &[attachment.as_raw_fd()])?;
            ensure!(
                matches!(protocol::read(socket)?, Request::Attached),
                "expected task scope attachment"
            );
        }
        self.manager.verify_member(&scope)?;
        let mut state = self.state.lock().unwrap();
        let index = state
            .tasks
            .iter()
            .position(|task| {
                task.identity == registration.identity && task.phase == Phase::Starting
            })
            .context("registration changed before launch")?;
        state.transact(|registry| {
            registry.set_phase(std::slice::from_ref(&registration), Phase::Running)
        })?;
        state.tasks[index].phase = Phase::Running;
        let task_id = registration.identity.invocation;
        state
            .observations
            .insert(task_id.clone(), Observation::Matching { stopping: false });
        drop(state);
        protocol::write(
            socket,
            &Reply::Granted {
                devices: registration.task.devices,
                task_id,
            },
        )
    }

    fn stop_task(&self, peer: libc::ucred, task_id: &str) -> Result<()> {
        let identity = self
            .state
            .lock()
            .unwrap()
            .tasks
            .iter()
            .find(|task| {
                task.identity.invocation == task_id
                    && task.identity.uid == peer.uid
                    && task.phase == Phase::Running
            })
            .context("no running task with that ID for this account")?
            .identity
            .clone();
        self.manager.stop(&identity)
    }

    fn selection(state: &Book, devices: &[u32]) -> Result<Vec<Registration>> {
        state.ensure_devices(devices)?;
        ensure!(
            state.registry.is_some(),
            "registry unavailable; cannot safely purge"
        );
        let mut selected = BTreeSet::new();
        let mut tasks = Vec::new();
        for &card in devices {
            let row = state.card(card);
            let Some(task) = row.task else {
                ensure!(
                    row.state == State::Free,
                    "card {card} has no verifiable registered task; see status"
                );
                continue;
            };
            ensure!(
                task.phase == Phase::Running,
                "task is still starting; retry purge after startup"
            );
            if selected.insert(task.identity.invocation.clone()) {
                tasks.push(task);
            }
        }
        Ok(tasks)
    }

    fn purge(&self, socket: &UnixStream, peer: libc::ucred, devices: Vec<u32>) -> Result<()> {
        ensure!(peer.uid == 0, "purge requires root");
        let tasks = Self::selection(&self.state.lock().unwrap(), &devices)?;
        for task in &tasks {
            ensure!(
                matches!(
                    self.manager.observe(&task.identity),
                    Observation::Matching { .. }
                ),
                "cannot verify {}; no tasks were stopped",
                task.identity.unit
            );
        }
        protocol::write(socket, &Reply::Preview(tasks.clone()))?;
        if tasks.is_empty() {
            return Ok(());
        }
        socket.set_read_timeout(Some(Duration::from_secs(60)))?;
        if !matches!(protocol::read(socket)?, Request::Confirm(true)) {
            return Ok(());
        }
        for task in &tasks {
            ensure!(
                matches!(
                    self.manager.observe(&task.identity),
                    Observation::Matching { .. }
                ),
                "purge preview is stale; no tasks were stopped"
            );
        }
        {
            let state = self.state.lock().unwrap();
            let current = Self::selection(&state, &devices)?;
            ensure!(
                current
                    .iter()
                    .map(|task| &task.identity)
                    .eq(tasks.iter().map(|task| &task.identity)),
                "purge preview is stale; no tasks were stopped"
            );
            // Registered tasks continue to block grants until confirmed ended.
            // No durable 'stop pending' flag can get stuck if this daemon dies
            // between confirming the preview and submitting the stop request.
        }
        // Stop requests are intentionally scoped to the original assignments.
        // If one request fails after others succeed, report the partial result.
        let mut failures = Vec::new();
        for task in &tasks {
            if let Err(error) = self.manager.stop(&task.identity) {
                failures.push(format!("{}: {error}", task.identity.unit));
            }
        }
        ensure!(
            failures.is_empty(),
            "some stop requests failed (others may have been sent): {}",
            failures.join("; ")
        );
        protocol::write(socket, &Reply::Stopping)
    }

    fn serve(&self, socket: &UnixStream) -> Result<()> {
        socket.set_read_timeout(Some(Duration::from_secs(10)))?;
        socket.set_write_timeout(Some(Duration::from_secs(1)))?;
        let peer = protocol::credentials(socket)?;
        match protocol::read(socket)? {
            Request::Start(request) => self.start(socket, peer, request),
            Request::StopTask(task_id) => {
                self.stop_task(peer, &task_id)?;
                protocol::write(socket, &Reply::Stopping)
            }
            Request::Check(selection) => {
                let reply = match self.state.lock().unwrap().check(&selection)? {
                    None => Reply::Available,
                    Some(conflict) => Reply::Unavailable(conflict),
                };
                protocol::write(socket, &reply)
            }
            Request::Purge(devices) => self.purge(socket, peer, devices),
            Request::Status => {
                let state = self.state.lock().unwrap();
                let cards = state.devices.iter().map(|&card| state.card(card)).collect();
                drop(state);
                protocol::write(socket, &Reply::Status(cards))
            }
            _ => bail!("unexpected initial request"),
        }
    }
}

struct ConnectionSlot(Arc<AtomicUsize>);
impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) fn run() -> Result<()> {
    // SAFETY: these calls only read the daemon's IDs.
    ensure!(
        unsafe { libc::geteuid() } == 0,
        "daemon requires the system card-lock.socket (root only)"
    );
    ensure!(
        std::env::var("LISTEN_PID")
            .ok()
            .and_then(|pid| pid.parse::<u32>().ok())
            == Some(std::process::id())
            && std::env::var("LISTEN_FDS").as_deref() == Ok("1")
            && std::env::var("LISTEN_FDNAMES").as_deref() == Ok("control"),
        "start the daemon using card-lock.socket, not directly"
    );
    // SAFETY: fcntl checks descriptor validity before it is adopted.
    ensure!(
        unsafe { libc::fcntl(3, libc::F_GETFD) } >= 0,
        "missing inherited listener"
    );
    // SAFETY: socket activation hands ownership of this descriptor to the daemon.
    let listener = unsafe { UnixListener::from_raw_fd(3) };
    ensure!(
        listener.local_addr()?.as_pathname() == Some(Path::new(protocol::SOCKET))
            && is_listening(&listener)?,
        "unexpected inherited socket"
    );
    // SAFETY: the descriptor is live, and F_SETFD takes an integer flag.
    ensure!(
        unsafe { libc::fcntl(listener.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } >= 0,
        "could not mark listener close-on-exec"
    );
    let directory = PathBuf::from(DIRECTORY);
    locks::check_directory(&directory)?;
    let _singleton = locks::lock(&directory.join("daemon.lock"), true)?
        .context("another card-lock daemon is running")?;
    let devices = parse_devices(
        &std::env::var("CARD_LOCK_DEVICES")
            .context("set CARD_LOCK_DEVICES in /etc/card-lock.conf")?,
    )?;
    let broker = Arc::new(Broker {
        manager: Manager::new()?,
        state: Mutex::new(Book::open(directory, devices)?),
    });
    if broker.manager.uses_unified_hierarchy() {
        // systemd interprets the <4> prefix as journal priority WARNING.
        eprintln!(
            "<4>card-lock daemon: warning: on cgroup v2, moving tasks into a task scope may bypass the original container or cgroup resource limits (CPU, memory, and process count). Do not use card-lock run where those limits must be enforced."
        );
    }
    // Journal entries block grants until the background pass verifies them.
    let recovery = Arc::clone(&broker);
    thread::spawn(move || {
        loop {
            recovery.reconcile();
            thread::sleep(REVIEW_INTERVAL);
        }
    });
    let connections = Arc::new(AtomicUsize::new(0));
    for socket in listener.incoming() {
        let socket = match socket {
            Ok(socket) => socket,
            Err(error) => {
                eprintln!("card-lock daemon: accept: {error}");
                continue;
            }
        };
        if connections.fetch_add(1, Ordering::Relaxed) >= MAX_CONNECTIONS {
            connections.fetch_sub(1, Ordering::Relaxed);
            let _ = socket.set_write_timeout(Some(Duration::from_millis(50)));
            let _ = protocol::write(
                &socket,
                &Reply::Error("daemon connection limit reached; retry".into()),
            );
            continue;
        }
        let slot = ConnectionSlot(Arc::clone(&connections));
        let broker = Arc::clone(&broker);
        thread::Builder::new()
            .spawn(move || {
                let _slot = slot;
                if let Err(error) = broker.serve(&socket) {
                    let _ = protocol::write(&socket, &Reply::Error(format!("{error:#}")));
                }
            })
            .context("spawning connection handler")?;
    }
    Ok(())
}

fn is_listening(listener: &UnixListener) -> std::io::Result<bool> {
    let mut value = 0i32;
    let mut len = std::mem::size_of_val(&value) as libc::socklen_t;
    // SAFETY: getsockopt writes the option value to the supplied buffer.
    let rc = unsafe {
        libc::getsockopt(
            listener.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_ACCEPTCONN,
            (&mut value as *mut i32).cast(),
            &mut len,
        )
    };
    if rc == 0 {
        Ok(value != 0)
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_reports_all_unavailable_requested_devices() {
        let directory = tempfile::tempdir().unwrap();
        let book = Book::open(directory.path().to_owned(), vec![0, 2, 4]).unwrap();
        let hold = |id| {
            locks::lock(&card_path(directory.path(), id), false)
                .unwrap()
                .unwrap()
        };
        let (first, second) = (hold(0), hold(4));
        let requested = Selection::Devices(vec![0, 2, 4]);
        assert!(
            matches!(book.check(&requested).unwrap(), Some(Conflict::Device { unavailable, .. }) if unavailable == [0, 4])
        );
        drop(first);
        assert!(
            matches!(book.check(&requested).unwrap(), Some(Conflict::Device { unavailable, .. }) if unavailable == [4])
        );
        drop(second);
        assert!(book.check(&requested).unwrap().is_none());
        // A successful check does not reserve any of the cards.
        let _locks = [hold(0), hold(2), hold(4)];
    }
}
