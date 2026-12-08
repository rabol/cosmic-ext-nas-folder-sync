//! Application state and update logic.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use cosmic::app::{Core, Task, context_drawer};
use cosmic::iced::{Length, Subscription};
use cosmic::widget::{self, about::About, icon, nav_bar};
use cosmic::{Application, ApplicationExt, Element, executor};
use nas_sync_core::config::{Config, Share, SyncMode};
use nas_sync_core::ipc::{self, ConflictInfo, PairStatus};
use nas_sync_core::remote;
use nas_sync_core::secrets;
use nas_sync_core::state::Resolution;
use uuid::Uuid;

use crate::daemon::{self, Snapshot};
use crate::forms::{Browse, PairForm, PairMsg, ShareForm, ShareMsg};
use crate::{pages, sidebar};

#[derive(Debug, Clone, Default)]
pub struct Flags {
    pub open_conflicts: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Pairs,
    Shares,
    Conflicts,
    Settings,
}

impl Page {
    fn title(self) -> &'static str {
        match self {
            Page::Pairs => "Sync folders",
            Page::Shares => "NAS shares",
            Page::Conflicts => "Conflicts",
            Page::Settings => "Settings",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Page::Pairs => "folder-remote-symbolic",
            Page::Shares => "network-server-symbolic",
            Page::Conflicts => "dialog-warning-symbolic",
            Page::Settings => "preferences-system-symbolic",
        }
    }
}

pub enum Drawer {
    Share(ShareForm),
    Pair(PairForm),
    About,
}

#[derive(Debug, Clone)]
pub enum Confirm {
    RemovePair(Uuid),
    RemoveShare(Uuid),
    MassDelete(Uuid),
}

#[derive(Debug, Clone)]
pub enum Message {
    Tick,
    BusConnected(Result<zbus::Connection, String>),
    Snapshot(Option<Snapshot>),
    DaemonChanged,
    StartDaemon,
    DaemonCall(Result<(), String>),

    SyncNow(Uuid),
    FreeUpSpace(Uuid),
    SyncAll,
    Resolve(Uuid, String, Resolution),
    OpenFolder(PathBuf),
    OpenConflictFolder(Uuid, String),
    TogglePair(Uuid, bool),
    GoTo(Page),

    AddPair,
    EditPair(Uuid),
    AddShare,
    EditShare(Uuid),
    Ask(Confirm),
    Confirmed,
    CancelDialog,
    CloseDrawer,

    ShareForm(ShareMsg),
    PairForm(PairMsg),
    TestConnection,
    TestResult(Result<String, String>),
    SaveShare,
    ShareSaved(Result<Share, String>),
    SavePair,
    Browse(String),
    CloseBrowse,
    Browsed(Result<(String, Vec<String>), String>),
    ChooseLocal,
    LocalChosen(Option<PathBuf>),

    SetPollMinutes(u32),
    SetNotifications(bool),
    DismissError,
    About,
    OpenUrl(String),
}

pub struct App {
    core: Core,
    nav: nav_bar::Model,
    pub(crate) config: Config,
    pub(crate) config_error: Option<String>,
    bus: Option<zbus::Connection>,
    fetching: bool,
    /// We already tried starting the service once on our own.
    auto_started: bool,
    pub(crate) daemon_up: Option<bool>,
    pub(crate) daemon_version: String,
    pub(crate) statuses: HashMap<Uuid, PairStatus>,
    pub(crate) conflicts: Vec<ConflictInfo>,
    pub(crate) drawer: Option<Drawer>,
    pub(crate) confirm: Option<Confirm>,
    pub(crate) error: Option<String>,
    about: About,
}

impl App {
    fn page(&self) -> Page {
        self.nav
            .active_data::<Page>()
            .copied()
            .unwrap_or(Page::Pairs)
    }

    fn go_to(&mut self, page: Page) {
        let id = self
            .nav
            .iter()
            .find(|id| self.nav.data::<Page>(*id) == Some(&page));
        if let Some(id) = id {
            self.nav.activate(id);
        }
    }

    fn refresh_nav_labels(&mut self) {
        let n = self.conflicts.len();
        let ids: Vec<_> = self.nav.iter().collect();
        for id in ids {
            if self.nav.data::<Page>(id) == Some(&Page::Conflicts) {
                let label = if n == 0 {
                    "Conflicts".to_string()
                } else {
                    format!("Conflicts ({n})")
                };
                self.nav.text_set(id, label);
            }
        }
    }

    fn fetch(&mut self) -> Task<Message> {
        let Some(bus) = self.bus.clone() else {
            return Task::none();
        };
        if self.fetching {
            return Task::none();
        }
        self.fetching = true;
        cosmic::task::future(async move { Message::Snapshot(daemon::snapshot(bus).await) })
    }

    fn call<F>(&self, f: impl FnOnce(zbus::Connection) -> F) -> Task<Message>
    where
        F: Future<Output = Result<(), String>> + Send + 'static,
    {
        match self.bus.clone() {
            Some(bus) => {
                let fut = f(bus);
                cosmic::task::future(async move { Message::DaemonCall(fut.await) })
            }
            None => Task::none(),
        }
    }

    /// Persist the config and tell the daemon.
    fn save_config(&mut self) -> Task<Message> {
        if let Err(e) = self.config.save() {
            self.error = Some(format!("Could not save settings: {e:#}"));
            return Task::none();
        }
        let reload = self.call(daemon::reload);
        Task::batch([reload, self.fetch()])
    }

    fn pair_form(&mut self) -> Option<&mut PairForm> {
        match &mut self.drawer {
            Some(Drawer::Pair(f)) => Some(f),
            _ => None,
        }
    }

    fn share_form(&mut self) -> Option<&mut ShareForm> {
        match &mut self.drawer {
            Some(Drawer::Share(f)) => Some(f),
            _ => None,
        }
    }

    fn open_drawer(&mut self, d: Drawer) {
        self.drawer = Some(d);
        self.set_show_context(true);
    }

    fn close_drawer(&mut self) {
        self.drawer = None;
        self.set_show_context(false);
    }

    fn browse_task(&self, share_idx: Option<usize>, path: String) -> Task<Message> {
        let Some(share) = share_idx.and_then(|i| self.config.shares.get(i)).cloned() else {
            return Task::none();
        };
        cosmic::task::future(async move {
            let result = async {
                let pw = password_for(&share, None).await?;
                tokio::task::spawn_blocking(move || {
                    let mut fs =
                        remote::connect(&share, pw.as_deref()).map_err(|e| format!("{e:#}"))?;
                    let mut dirs: Vec<String> = fs
                        .list_dir(&path)
                        .map_err(|e| e.to_string())?
                        .into_iter()
                        .filter(|e| e.meta.is_dir() && !e.name.starts_with('.'))
                        .map(|e| e.name)
                        .collect();
                    dirs.sort_by_key(|d| d.to_lowercase());
                    Ok((path, dirs))
                })
                .await
                .map_err(|e| e.to_string())?
            }
            .await;
            Message::Browsed(result)
        })
    }

    fn apply_confirm(&mut self, c: Confirm) -> Task<Message> {
        match c {
            Confirm::RemovePair(id) => {
                if let Some(p) = self.config.pair(id) {
                    let _ = sidebar::set(&p.local_path, &p.name, false);
                }
                self.config.pairs.retain(|p| p.id != id);
                self.save_config()
            }
            Confirm::RemoveShare(id) => {
                for p in self.config.pairs.iter().filter(|p| p.share_id == id) {
                    let _ = sidebar::set(&p.local_path, &p.name, false);
                }
                self.config.pairs.retain(|p| p.share_id != id);
                self.config.shares.retain(|s| s.id != id);
                let forget = cosmic::task::future(async move {
                    let _ = secrets::delete_password(&id).await;
                    Message::Tick
                });
                Task::batch([self.save_config(), forget])
            }
            Confirm::MassDelete(id) => {
                let pair = id.to_string();
                self.call(move |bus| daemon::allow_mass_delete(bus, pair))
            }
        }
    }
}

/// The password to use for `share`: the one typed in the form, else the keyring's.
async fn password_for(share: &Share, typed: Option<String>) -> Result<Option<String>, String> {
    if let Some(p) = typed.filter(|p| !p.is_empty()) {
        return Ok(Some(p));
    }
    if !share.protocol.needs_password() {
        return Ok(None);
    }
    secrets::get_password(&share.id)
        .await
        .map_err(|e| format!("{e:#}"))
}

fn open_path(path: &std::path::Path) {
    if let Err(e) = std::process::Command::new("xdg-open").arg(path).spawn() {
        tracing::warn!("could not open {}: {e}", path.display());
    }
}

impl Application for App {
    type Executor = executor::Default;
    type Flags = Flags;
    type Message = Message;
    const APP_ID: &'static str = ipc::APP_ID;

    fn core(&self) -> &Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut Core {
        &mut self.core
    }

    fn init(core: Core, flags: Flags) -> (Self, Task<Message>) {
        let mut nav = nav_bar::Model::default();
        for page in [Page::Pairs, Page::Shares, Page::Conflicts, Page::Settings] {
            nav.insert()
                .text(page.title())
                .icon(icon::from_name(page.icon()))
                .data(page);
        }
        nav.activate_position(0);

        let (config, config_error) = match Config::load() {
            Ok(c) => (c, None),
            Err(e) => (Config::default(), Some(format!("{e:#}"))),
        };

        let about = About::default()
            .name("NAS Folder Sync")
            .icon(icon::from_name(ipc::APP_ID))
            .version(env!("CARGO_PKG_VERSION"))
            .license("GPL-3.0-only")
            .comments("Keep folders in sync with SMB and NFS shares on your NAS.");

        let mut app = App {
            core,
            nav,
            config,
            config_error,
            bus: None,
            fetching: false,
            auto_started: false,
            daemon_up: None,
            daemon_version: String::new(),
            statuses: HashMap::new(),
            conflicts: Vec::new(),
            drawer: None,
            confirm: None,
            error: None,
            about,
        };
        if flags.open_conflicts {
            app.go_to(Page::Conflicts);
        }
        let title = match app.core.main_window_id() {
            Some(id) => app.set_window_title("NAS Folder Sync".into(), id),
            None => Task::none(),
        };
        let connect =
            cosmic::task::future(async { Message::BusConnected(daemon::connect().await) });
        (app, Task::batch([title, connect]))
    }

    fn nav_model(&self) -> Option<&nav_bar::Model> {
        Some(&self.nav)
    }

    fn on_nav_select(&mut self, id: nav_bar::Id) -> Task<Message> {
        self.nav.activate(id);
        Task::none()
    }

    fn header_end(&self) -> Vec<Element<'_, Message>> {
        vec![
            widget::button::icon(icon::from_name("help-about-symbolic"))
                .on_press(Message::About)
                .into(),
        ]
    }

    fn subscription(&self) -> Subscription<Message> {
        Subscription::batch([
            cosmic::iced::time::every(Duration::from_secs(5)).map(|_| Message::Tick),
            Subscription::run(daemon::signals),
        ])
    }

    fn context_drawer(&self) -> Option<context_drawer::ContextDrawer<'_, Message>> {
        if !self.core.window.show_context {
            return None;
        }
        Some(match self.drawer.as_ref()? {
            Drawer::Share(f) => {
                context_drawer::context_drawer(pages::share_form(self, f), Message::CloseDrawer)
                    .title(if f.id.is_some() {
                        "Edit NAS share"
                    } else {
                        "Add NAS share"
                    })
                    .footer(pages::form_footer(f.error.as_deref(), Message::SaveShare))
            }
            Drawer::Pair(f) => {
                context_drawer::context_drawer(pages::pair_form(self, f), Message::CloseDrawer)
                    .title(if f.id.is_some() {
                        "Edit sync folder"
                    } else {
                        "Add sync folder"
                    })
                    .footer(pages::form_footer(f.error.as_deref(), Message::SavePair))
            }
            Drawer::About => context_drawer::about(
                &self.about,
                |u| Message::OpenUrl(u.to_string()),
                Message::CloseDrawer,
            ),
        })
    }

    fn dialog(&self) -> Option<Element<'_, Message>> {
        let c = self.confirm.as_ref()?;
        let (title, body, action) = match c {
            Confirm::RemovePair(id) => {
                let name = self
                    .config
                    .pair(*id)
                    .map_or("this folder", |p| p.name.as_str());
                (
                    format!("Stop syncing “{name}”?"),
                    "Files are not deleted: the local copy and the NAS copy both stay where they are.".to_string(),
                    widget::button::destructive("Stop syncing"),
                )
            }
            Confirm::RemoveShare(id) => {
                let n = self
                    .config
                    .pairs
                    .iter()
                    .filter(|p| p.share_id == *id)
                    .count();
                let name = self
                    .config
                    .share(*id)
                    .map_or("this share", |s| s.name.as_str());
                (
                    format!("Remove “{name}”?"),
                    if n == 0 {
                        "The saved password is removed from the keyring.".to_string()
                    } else {
                        format!(
                            "{n} sync folder(s) using this share stop syncing. No files are deleted."
                        )
                    },
                    widget::button::destructive("Remove"),
                )
            }
            Confirm::MassDelete(id) => {
                let st = self.statuses.get(id);
                (
                    "Delete these files?".to_string(),
                    format!(
                        "{}\n\nIf files disappeared because a drive was unplugged or a share was \
                         emptied by mistake, choose Cancel and fix that first. Local deletions go to the trash.",
                        st.map_or("", |s| s.message.as_str())
                    ),
                    widget::button::destructive("Delete files"),
                )
            }
        };
        Some(
            widget::dialog()
                .title(title)
                .body(body)
                .primary_action(action.on_press(Message::Confirmed))
                .secondary_action(
                    widget::button::standard("Cancel").on_press(Message::CancelDialog),
                )
                .into(),
        )
    }

    fn view(&self) -> Element<'_, Message> {
        let content = match self.page() {
            Page::Pairs => pages::pairs(self),
            Page::Shares => pages::shares(self),
            Page::Conflicts => pages::conflicts(self),
            Page::Settings => pages::settings(self),
        };
        widget::scrollable(
            widget::container(content)
                .max_width(900)
                .padding(cosmic::theme::spacing().space_m),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Tick | Message::DaemonChanged => return self.fetch(),
            Message::BusConnected(Ok(bus)) => {
                self.bus = Some(bus);
                return self.fetch();
            }
            Message::BusConnected(Err(e)) => {
                self.error = Some(format!("Could not connect to the session bus: {e}"));
            }
            Message::Snapshot(snap) => {
                self.fetching = false;
                self.daemon_up = Some(snap.is_some());
                if snap.is_none() && !self.auto_started {
                    // Not running: start it once automatically. If that fails the banner
                    // with a Start button stays visible.
                    self.auto_started = true;
                    return cosmic::task::future(async {
                        Message::DaemonCall(daemon::start().await)
                    });
                }
                if let Some(s) = snap {
                    self.statuses = s
                        .statuses
                        .into_iter()
                        .filter_map(|st| Some((Uuid::parse_str(&st.pair_id).ok()?, st)))
                        .collect();
                    self.conflicts = s.conflicts;
                    self.daemon_version = s.version;
                }
                self.refresh_nav_labels();
            }
            Message::StartDaemon => {
                return cosmic::task::future(async { Message::DaemonCall(daemon::start().await) });
            }
            Message::DaemonCall(r) => {
                match r {
                    // The service is simply not running; the banner already says so.
                    Err(e) if daemon::is_not_running(&e) => self.daemon_up = Some(false),
                    Err(e) => self.error = Some(e),
                    Ok(()) => {}
                }
                return self.fetch();
            }
            Message::SyncNow(id) => {
                let id = id.to_string();
                return self.call(move |bus| daemon::sync_now(bus, id));
            }
            Message::FreeUpSpace(id) => {
                let id = id.to_string();
                return self.call(move |bus| daemon::free_up_space(bus, id));
            }
            Message::SyncAll => return self.call(|bus| daemon::sync_now(bus, String::new())),
            Message::Resolve(pair, path, res) => {
                let (pair, res) = (pair.to_string(), res.as_str().to_string());
                return self.call(move |bus| daemon::resolve(bus, pair, path, res));
            }
            Message::OpenFolder(p) => open_path(&p),
            Message::OpenConflictFolder(pair, path) => {
                if let Some(p) = self.config.pair(pair) {
                    let full = p.local_path.join(&path);
                    let dir = full.parent().map(PathBuf::from).unwrap_or(full);
                    open_path(&dir);
                }
            }
            Message::TogglePair(id, enabled) => {
                if let Some(p) = self.config.pairs.iter_mut().find(|p| p.id == id) {
                    p.enabled = enabled;
                    return self.save_config();
                }
            }
            Message::GoTo(page) => self.go_to(page),

            Message::AddPair => {
                let share = (!self.config.shares.is_empty()).then_some(0);
                self.open_drawer(Drawer::Pair(PairForm::new(share)));
            }
            Message::EditPair(id) => {
                if let Some(p) = self.config.pair(id) {
                    let form =
                        PairForm::edit(p, &self.config.shares, sidebar::contains(&p.local_path));
                    self.open_drawer(Drawer::Pair(form));
                }
            }
            Message::AddShare => self.open_drawer(Drawer::Share(ShareForm::new())),
            Message::EditShare(id) => {
                if let Some(s) = self.config.share(id) {
                    self.open_drawer(Drawer::Share(ShareForm::edit(s)));
                }
            }
            Message::Ask(c) => self.confirm = Some(c),
            Message::CancelDialog => self.confirm = None,
            Message::Confirmed => {
                if let Some(c) = self.confirm.take() {
                    return self.apply_confirm(c);
                }
            }
            Message::CloseDrawer => self.close_drawer(),
            Message::About => self.open_drawer(Drawer::About),
            Message::OpenUrl(url) => {
                let _ = std::process::Command::new("xdg-open").arg(url).spawn();
            }

            Message::ShareForm(m) => {
                if let Some(f) = self.share_form() {
                    f.update(m);
                }
            }
            Message::PairForm(m) => {
                if let Some(f) = self.pair_form() {
                    f.update(m);
                }
            }
            Message::TestConnection => {
                let Some(f) = self.share_form() else {
                    return Task::none();
                };
                let share = match f.to_share() {
                    Ok(s) => s,
                    Err(e) => {
                        f.test_result = Some(Err(e));
                        return Task::none();
                    }
                };
                f.testing = true;
                f.test_result = None;
                let typed = Some(f.password.clone());
                return cosmic::task::future(async move {
                    let result = async {
                        let pw = password_for(&share, typed).await?;
                        tokio::task::spawn_blocking(move || {
                            let mut fs = remote::connect(&share, pw.as_deref())
                                .map_err(|e| format!("{e:#}"))?;
                            let n = fs.list_dir("/").map_err(|e| e.to_string())?.len();
                            Ok(format!(
                                "Connected. The share has {n} item(s) at the top level."
                            ))
                        })
                        .await
                        .map_err(|e| e.to_string())?
                    }
                    .await;
                    Message::TestResult(result)
                });
            }
            Message::TestResult(r) => {
                if let Some(f) = self.share_form() {
                    f.testing = false;
                    f.test_result = Some(r);
                }
            }
            Message::SaveShare => {
                let Some(f) = self.share_form() else {
                    return Task::none();
                };
                let share = match f.to_share() {
                    Ok(s) => s,
                    Err(e) => {
                        f.error = Some(e);
                        return Task::none();
                    }
                };
                let password = f.password.clone();
                let needs = share.protocol.needs_password();
                return cosmic::task::future(async move {
                    let r = if needs && !password.is_empty() {
                        secrets::store_password(&share.id, &share.name, &password)
                            .await
                            .map(|_| share)
                            .map_err(|e| format!("{e:#}"))
                    } else {
                        Ok(share)
                    };
                    Message::ShareSaved(r)
                });
            }
            Message::ShareSaved(Ok(share)) => {
                match self.config.shares.iter_mut().find(|s| s.id == share.id) {
                    Some(s) => *s = share,
                    None => self.config.shares.push(share),
                }
                self.close_drawer();
                return self.save_config();
            }
            Message::ShareSaved(Err(e)) => {
                if let Some(f) = self.share_form() {
                    f.error = Some(format!("Could not save the password: {e}"));
                }
            }
            Message::SavePair => {
                let shares = self.config.shares.clone();
                let Some(f) = self.pair_form() else {
                    return Task::none();
                };
                let pair = match f.to_pair(&shares) {
                    Ok(p) => p,
                    Err(e) => {
                        tracing::warn!("sync folder not saved: {e}");
                        f.error = Some(e);
                        return Task::none();
                    }
                };
                let pin = f.sidebar;
                let mut next = self.config.clone();
                let old = next.pairs.iter().position(|p| p.id == pair.id);
                let old_pair = old.map(|i| next.pairs[i].clone());
                match old {
                    Some(i) => next.pairs[i] = pair.clone(),
                    None => next.pairs.push(pair.clone()),
                }
                if let Err(e) = next.validate() {
                    tracing::warn!("sync folder not saved: {e:#}");
                    if let Some(f) = self.pair_form() {
                        f.error = Some(format!("{e:#}"));
                    }
                    return Task::none();
                }
                if old_pair.is_none()
                    && let Err(e) = std::fs::create_dir_all(&pair.local_path)
                {
                    tracing::warn!("sync folder not saved: {e}");
                    if let Some(f) = self.pair_form() {
                        f.error = Some(format!(
                            "Could not create {}: {e}",
                            pair.local_path.display()
                        ));
                    }
                    return Task::none();
                }
                // An on-demand folder shows the NAS in place of the folder's own contents,
                // so it must start out empty (unless it already is this pair's view).
                let newly_on_demand = matches!(pair.mode, SyncMode::OnDemand { .. })
                    && old_pair.as_ref().is_none_or(|o| {
                        o.local_path != pair.local_path || matches!(o.mode, SyncMode::Offline)
                    });
                if newly_on_demand
                    && std::fs::read_dir(&pair.local_path).is_ok_and(|mut d| d.next().is_some())
                {
                    if let Some(f) = self.pair_form() {
                        f.error = Some(format!(
                            "{} is not empty. On demand shows the NAS folder in place of this \
                             folder, so choose an empty or new folder.",
                            pair.local_path.display()
                        ));
                    }
                    return Task::none();
                }
                if let Some(old) = &old_pair
                    && old.local_path != pair.local_path
                {
                    let _ = sidebar::set(&old.local_path, &old.name, false);
                }
                if let Err(e) = sidebar::set(&pair.local_path, &pair.name, pin) {
                    self.error = Some(e);
                }
                self.config = next;
                self.close_drawer();
                return self.save_config();
            }
            Message::CloseBrowse => {
                if let Some(f) = self.pair_form() {
                    f.browse = None;
                }
            }
            Message::Browse(path) => {
                let Some(f) = self.pair_form() else {
                    return Task::none();
                };
                let share = f.share;
                let b = f.browse.get_or_insert_with(Browse::default);
                b.loading = true;
                b.error = None;
                return self.browse_task(share, path);
            }
            Message::Browsed(r) => {
                if let Some(f) = self.pair_form() {
                    let b = f.browse.get_or_insert_with(Browse::default);
                    b.loading = false;
                    match r {
                        Ok((path, dirs)) => {
                            f.remote_path = if path.is_empty() {
                                "/".into()
                            } else {
                                path.clone()
                            };
                            let b = f.browse.get_or_insert_with(Browse::default);
                            b.path = path;
                            b.dirs = dirs;
                        }
                        Err(e) => b.error = Some(e),
                    }
                }
            }
            Message::ChooseLocal => {
                return cosmic::task::future(async {
                    let dialog = cosmic::dialog::file_chooser::open::Dialog::new()
                        .title("Choose the local folder");
                    let path = match dialog.open_folder().await {
                        Ok(resp) => resp.url().to_file_path().ok(),
                        Err(_) => None,
                    };
                    Message::LocalChosen(path)
                });
            }
            Message::LocalChosen(Some(path)) => {
                if let Some(f) = self.pair_form() {
                    f.set_local(path);
                }
            }
            Message::LocalChosen(None) => {}

            Message::SetPollMinutes(m) => {
                self.config.general.poll_interval_secs = u64::from(m.clamp(1, 24 * 60)) * 60;
                return self.save_config();
            }
            Message::SetNotifications(on) => {
                self.config.general.notifications = on;
                return self.save_config();
            }
            Message::DismissError => {
                self.error = None;
                self.config_error = None;
            }
        }
        Task::none()
    }
}
