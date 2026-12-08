//! Talking to `nas-folder-syncd` over the session bus.

use std::time::Duration;

use cosmic::iced::futures::{SinkExt, Stream};
use futures_util::StreamExt;
use nas_sync_core::ipc::{ConflictInfo, DaemonProxy, PairStatus};

use crate::app::Message;

pub const DAEMON_BIN: &str = "nas-folder-syncd";
pub const SYSTEMD_UNIT: &str = "nas-folder-syncd.service";

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub statuses: Vec<PairStatus>,
    pub conflicts: Vec<ConflictInfo>,
    pub version: String,
}

/// D-Bus errors that only mean "the service is not running".
pub fn is_not_running(err: &str) -> bool {
    [
        "ServiceUnknown",
        "NameHasNoOwner",
        "not activatable",
        "was not provided by any",
    ]
    .iter()
    .any(|m| err.contains(m))
}

pub async fn connect() -> Result<zbus::Connection, String> {
    zbus::Connection::session().await.map_err(|e| e.to_string())
}

async fn proxy(conn: &zbus::Connection) -> Result<DaemonProxy<'static>, String> {
    DaemonProxy::new(conn).await.map_err(|e| e.to_string())
}

/// `None` when the daemon is not running.
pub async fn snapshot(conn: zbus::Connection) -> Option<Snapshot> {
    let p = proxy(&conn).await.ok()?;
    let statuses = p.status().await.ok()?;
    let conflicts = p.conflicts().await.unwrap_or_default();
    let version = p.version().await.unwrap_or_default();
    Some(Snapshot {
        statuses,
        conflicts,
        version,
    })
}

pub async fn sync_now(conn: zbus::Connection, pair: String) -> Result<(), String> {
    proxy(&conn)
        .await?
        .sync_now(&pair)
        .await
        .map_err(|e| e.to_string())
}

pub async fn resolve(
    conn: zbus::Connection,
    pair: String,
    path: String,
    res: String,
) -> Result<(), String> {
    proxy(&conn)
        .await?
        .resolve_conflict(&pair, &path, &res)
        .await
        .map_err(|e| e.to_string())
}

pub async fn allow_mass_delete(conn: zbus::Connection, pair: String) -> Result<(), String> {
    proxy(&conn)
        .await?
        .allow_mass_delete(&pair)
        .await
        .map_err(|e| e.to_string())
}

pub async fn free_up_space(conn: zbus::Connection, pair: String) -> Result<(), String> {
    proxy(&conn)
        .await?
        .free_up_space(&pair)
        .await
        .map_err(|e| e.to_string())
}

pub async fn reload(conn: zbus::Connection) -> Result<(), String> {
    proxy(&conn)
        .await?
        .reload()
        .await
        .map_err(|e| e.to_string())
}

/// Start the daemon: through systemd when the unit is installed, otherwise by running the
/// binary that sits next to this one (development builds) or on `$PATH`.
pub async fn start() -> Result<(), String> {
    let systemd = tokio::process::Command::new("systemctl")
        .args(["--user", "start", SYSTEMD_UNIT])
        .status()
        .await;
    if matches!(systemd, Ok(s) if s.success()) {
        return Ok(());
    }
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(DAEMON_BIN)))
        .filter(|p| p.exists());
    let bin = sibling.unwrap_or_else(|| DAEMON_BIN.into());
    std::process::Command::new(&bin)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("could not start {}: {e}", bin.display()))?;
    tokio::time::sleep(Duration::from_millis(700)).await;
    Ok(())
}

/// Turn the daemon's `Changed` signal into app messages. Reconnects if the daemon restarts.
pub fn signals() -> impl Stream<Item = Message> {
    cosmic::iced::stream::channel(16, async |mut out| {
        loop {
            let result: Result<(), String> = async {
                let conn = connect().await?;
                let p = proxy(&conn).await?;
                let mut changes = p.receive_changed().await.map_err(|e| e.to_string())?;
                while changes.next().await.is_some() {
                    let _ = out.send(Message::DaemonChanged).await;
                }
                Ok(())
            }
            .await;
            if let Err(e) = result {
                tracing::debug!("daemon signal stream: {e}");
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    })
}
