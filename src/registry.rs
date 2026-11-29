use std::path::Path;

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params};

#[cfg(feature = "cgroup-v2")]
use crate::protocol::Identity;
#[cfg(not(feature = "cgroup-v2"))]
use crate::protocol::Phase;
use crate::{protocol::Registration, validate_task};

pub(crate) struct Registry(Connection);

impl Registry {
    pub(crate) fn open(path: &Path, existing_locks: bool) -> Result<Self> {
        ensure!(
            !existing_locks || path.is_file(),
            "registration database is missing but card lock files already exist"
        );
        let flags = if existing_locks {
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
        } else {
            rusqlite::OpenFlags::default()
        };
        let connection =
            Connection::open_with_flags(path, flags | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
        if !existing_locks {
            connection.execute_batch("BEGIN; CREATE TABLE IF NOT EXISTS jobs (invocation TEXT PRIMARY KEY NOT NULL, payload TEXT NOT NULL); COMMIT;")?;
        }
        connection.execute_batch("PRAGMA synchronous=FULL; PRAGMA trusted_schema=OFF;")?;
        let check: String = connection.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
        ensure!(
            check == "ok",
            "registration database integrity check failed"
        );
        let registry = Self(connection);
        registry.read()?;
        #[cfg(feature = "cgroup-v2")]
        registry.0.execute_batch("CREATE TABLE IF NOT EXISTS cleanup (invocation TEXT PRIMARY KEY NOT NULL, identity TEXT NOT NULL)")?;
        Ok(registry)
    }

    pub(crate) fn read(&self) -> Result<Vec<Registration>> {
        let mut query = self
            .0
            .prepare("SELECT invocation, payload FROM jobs ORDER BY invocation LIMIT 65")?;
        let mut rows = query.query([])?;
        let mut tasks = Vec::new();
        let mut cards = std::collections::BTreeSet::new();
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let payload: String = row.get(1)?;
            let task: Registration =
                serde_json::from_str(&payload).context("reading registration")?;
            validate_task(&task.task)?;
            ensure!(
                id == task.identity.invocation
                    && task.task.devices.iter().all(|card| cards.insert(*card)),
                "registration database has inconsistent card ownership"
            );
            tasks.push(task);
        }
        ensure!(tasks.len() <= crate::MAX_CARDS, "too many registrations");
        Ok(tasks)
    }

    // A cleanup record grants no card ownership and is never a purge target.
    // Record it before migration so a crash before Granted cannot orphan a
    // populated subgroup or permanently reserve a card.
    #[cfg(feature = "cgroup-v2")]
    pub(crate) fn track_group(&self, identity: &Identity) -> Result<()> {
        self.0.execute(
            "INSERT INTO cleanup VALUES (?1, ?2)",
            params![identity.invocation, serde_json::to_string(identity)?],
        )?;
        Ok(())
    }

    #[cfg(feature = "cgroup-v2")]
    pub(crate) fn cleanup(&self) -> Result<Vec<Identity>> {
        let mut query = self.0.prepare("SELECT identity FROM cleanup")?;
        let mut rows = query.query([])?;
        let mut groups = Vec::new();
        while let Some(row) = rows.next()? {
            groups.push(serde_json::from_str(&row.get::<_, String>(0)?)?);
        }
        Ok(groups)
    }

    #[cfg(feature = "cgroup-v2")]
    pub(crate) fn forget_group(&self, identity: &Identity) -> Result<()> {
        self.0.execute(
            "DELETE FROM cleanup WHERE invocation=?1",
            [&identity.invocation],
        )?;
        Ok(())
    }

    pub(crate) fn insert(&self, task: &Registration) -> Result<()> {
        self.0.execute(
            "INSERT INTO jobs VALUES (?1, ?2)",
            params![task.identity.invocation, serde_json::to_string(task)?],
        )?;
        Ok(())
    }

    #[cfg(not(feature = "cgroup-v2"))]
    pub(crate) fn set_phase(&mut self, tasks: &[Registration], phase: Phase) -> Result<()> {
        let tx = self.0.transaction()?;
        for task in tasks {
            let mut updated = task.clone();
            updated.phase = phase;
            ensure!(
                tx.execute(
                    "UPDATE jobs SET payload=?2 WHERE invocation=?1",
                    params![
                        updated.identity.invocation,
                        serde_json::to_string(&updated)?
                    ]
                )? == 1,
                "registration disappeared"
            );
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn remove(&self, task: &Registration) -> Result<()> {
        self.0.execute(
            "DELETE FROM jobs WHERE invocation=?1",
            [&task.identity.invocation],
        )?;
        Ok(())
    }
}
