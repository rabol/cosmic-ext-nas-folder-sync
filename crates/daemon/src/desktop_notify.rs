//! Desktop notifications (org.freedesktop.Notifications).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

use futures_util::StreamExt;
use nas_sync_core::ipc;
use zbus::Variant as Value;

#[zbus::proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
trait Notifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<&str, Value<'_>>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;

    #[zbus(signal)]
    fn action_invoked(&self, id: u32, action_key: String) -> zbus::Result<()>;
}

const APP_NAME: &str = "NAS Folder Sync";
const ICON: &str = ipc::APP_ID;
const ACTION_OPEN: &str = "open-conflicts";

#[derive(Default)]
pub struct Notifier {
    proxy: OnceLock<NotificationsProxy<'static>>,
    ours: Arc<Mutex<HashSet<u32>>>,
}

impl Notifier {
    pub async fn init(&self, conn: zbus::Connection) {
        let proxy = match NotificationsProxy::new(&conn).await {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("desktop notifications unavailable: {e}");
                return;
            }
        };
        if let Ok(mut stream) = proxy.receive_action_invoked().await {
            let ids = self.ours.clone();
            tokio::spawn(async move {
                while let Some(sig) = stream.next().await {
                    let Ok(args) = sig.args() else { continue };
                    let ours = ids.lock().unwrap().contains(&args.id);
                    if ours && (args.action_key == ACTION_OPEN || args.action_key == "default") {
                        open_app();
                    }
                }
            });
        }
        let _ = self.proxy.set(proxy);
    }

    async fn send(&self, summary: &str, body: &str, with_action: bool) {
        let Some(proxy) = self.proxy.get() else {
            return;
        };
        let actions: &[&str] = if with_action {
            &["default", "Resolve…", ACTION_OPEN, "Resolve…"]
        } else {
            &["default", "Open"]
        };
        let hints = HashMap::from([("desktop-entry", Value::from(ipc::APP_ID))]);
        match proxy
            .notify(APP_NAME, 0, ICON, summary, body, actions, hints, -1)
            .await
        {
            Ok(id) => {
                self.ours.lock().unwrap().insert(id);
            }
            Err(e) => tracing::debug!("notification failed: {e}"),
        }
    }

    pub async fn conflicts(&self, pair: &str, paths: &[String]) {
        let body = match paths {
            [one] => format!(
                "“{one}” was changed both here and on the NAS. Choose which version to keep."
            ),
            many => format!(
                "{} files were changed both here and on the NAS. Choose which versions to keep.",
                many.len()
            ),
        };
        self.send(&format!("Sync conflict in {pair}"), &body, true)
            .await;
    }

    /// Files that could not be opened because they are not downloaded and the NAS is
    /// unreachable.
    pub async fn unavailable_offline(&self, pair: &str, paths: &[String]) {
        let body = match paths {
            [one] => format!(
                "“{one}” is only on the NAS, which cannot be reached right now. \
                 It can be opened again when the NAS is back."
            ),
            many => format!(
                "{} files are only on the NAS, which cannot be reached right now. \
                 They can be opened again when the NAS is back.",
                many.len()
            ),
        };
        self.send(&format!("{pair}: NAS unreachable"), &body, false)
            .await;
    }

    pub async fn error(&self, pair: &str, message: &str) {
        self.send(&format!("{pair}: sync paused"), message, false)
            .await;
    }
}

fn open_app() {
    let r = std::process::Command::new("cosmic-ext-nas-folder-sync")
        .arg("--conflicts")
        .stdin(std::process::Stdio::null())
        .spawn();
    if let Err(e) = r {
        tracing::warn!("could not launch the app: {e}");
    }
}
