//! Views for each page and the drawer forms.

use cosmic::iced::{Alignment, Length};
use cosmic::widget::{self, icon, settings, text};
use cosmic::{Element, theme};
use nas_sync_core::config::{Protocol, SyncMode, SyncPair};
use nas_sync_core::ipc::{self, ConflictInfo, PairStatus};
use nas_sync_core::state::Resolution;
use uuid::Uuid;

use crate::app::{App, Confirm, Message, Page};
use crate::forms::{NFS_VERSIONS, PROTOCOLS, PairForm, PairMsg, ShareForm, ShareMsg};

fn spacing() -> cosmic::cosmic_theme::Spacing {
    theme::spacing()
}

fn page<'a>(
    title: &'a str,
    actions: Vec<Element<'a, Message>>,
    body: Vec<Element<'a, Message>>,
) -> Element<'a, Message> {
    let header = widget::Row::new()
        .push(text::title3(title).width(Length::Fill))
        .extend(actions)
        .spacing(spacing().space_xs)
        .align_y(Alignment::Center);
    widget::Column::new()
        .push(header)
        .extend(body)
        .spacing(spacing().space_m)
        .into()
}

fn banners(app: &App) -> Vec<Element<'_, Message>> {
    let mut out = Vec::new();
    if let Some(e) = app.config_error.as_ref().or(app.error.as_ref()) {
        out.push(
            widget::warning(e.as_str())
                .on_close(Message::DismissError)
                .into(),
        );
    }
    if app.daemon_up == Some(false) {
        out.push(
            widget::container(
                widget::Row::new()
                    .push(icon::from_name("dialog-warning-symbolic").size(20))
                    .push(
                        text::body("The sync service is not running, so nothing is being synced.")
                            .width(Length::Fill),
                    )
                    .push(
                        widget::button::suggested("Start sync service")
                            .on_press(Message::StartDaemon),
                    )
                    .spacing(spacing().space_s)
                    .align_y(Alignment::Center),
            )
            .padding(spacing().space_s)
            .class(theme::Container::Card)
            .into(),
        );
    }
    out
}

fn empty_state<'a>(
    icon_name: &'a str,
    title: &'a str,
    body: &'a str,
    action: Element<'a, Message>,
) -> Element<'a, Message> {
    widget::container(
        widget::Column::new()
            .push(icon::from_name(icon_name).size(64))
            .push(text::title4(title))
            .push(text::body(body))
            .push(action)
            .spacing(spacing().space_s)
            .align_x(Alignment::Center),
    )
    .width(Length::Fill)
    .padding(spacing().space_xl)
    .align_x(Alignment::Center)
    .into()
}

pub fn ago(ts: i64) -> String {
    if ts <= 0 {
        return "never".into();
    }
    let secs = chrono::Utc::now().timestamp() - ts;
    match secs {
        s if s < 60 => "just now".into(),
        s if s < 3600 => format!("{} min ago", s / 60),
        s if s < 86_400 => format!("{} h ago", s / 3600),
        _ => chrono::DateTime::from_timestamp(ts, 0)
            .map(|d| {
                d.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            })
            .unwrap_or_default(),
    }
}

fn when(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|d| {
            d.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_default()
}

pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

fn home_relative(p: &std::path::Path) -> String {
    match dirs::home_dir().and_then(|h| p.strip_prefix(h).ok().map(|r| r.to_path_buf())) {
        Some(r) => format!("~/{}", r.display()),
        None => p.display().to_string(),
    }
}

/// (icon, headline) for a pair's state.
fn state_line(
    pair: &SyncPair,
    st: Option<&PairStatus>,
    daemon_up: Option<bool>,
) -> (&'static str, String) {
    if !pair.enabled {
        return ("media-playback-pause-symbolic", "Paused".into());
    }
    if daemon_up == Some(false) {
        return (
            "dialog-warning-symbolic",
            "Not syncing: the sync service is stopped".into(),
        );
    }
    let Some(st) = st else {
        return ("content-loading-symbolic", "Starting…".into());
    };
    if let SyncMode::OnDemand { .. } = pair.mode {
        return match st.state.as_str() {
            ipc::STATE_IDLE => (
                "emblem-ok-symbolic",
                format!("Connected · {}", downloaded(st)),
            ),
            ipc::STATE_OFFLINE => ("network-offline-symbolic", st.message.clone()),
            ipc::STATE_ERROR => ("dialog-error-symbolic", st.message.clone()),
            ipc::STATE_DISABLED => ("media-playback-pause-symbolic", "Paused".into()),
            _ => ("content-loading-symbolic", "Connecting…".into()),
        };
    }
    match st.state.as_str() {
        ipc::STATE_IDLE if st.file_errors > 0 => ("dialog-warning-symbolic", st.message.clone()),
        ipc::STATE_IDLE => (
            "emblem-ok-symbolic",
            format!("Up to date · synced {}", ago(st.last_sync)),
        ),
        ipc::STATE_SCANNING => ("emblem-synchronizing-symbolic", st.message.clone()),
        ipc::STATE_SYNCING => (
            "emblem-synchronizing-symbolic",
            format!("Syncing {} of {}", st.done, st.total),
        ),
        ipc::STATE_OFFLINE => (
            "network-offline-symbolic",
            format!(
                "NAS not reachable, will keep trying · last synced {}",
                ago(st.last_sync)
            ),
        ),
        ipc::STATE_ERROR => ("dialog-error-symbolic", st.message.clone()),
        ipc::STATE_DISABLED => ("media-playback-pause-symbolic", "Paused".into()),
        ipc::STATE_UNSUPPORTED => ("dialog-information-symbolic", st.message.clone()),
        _ => ("content-loading-symbolic", "Starting…".into()),
    }
}

fn downloaded(st: &PairStatus) -> String {
    match st.cached_files {
        0 => "nothing downloaded".into(),
        1 => format!("1 file downloaded ({})", size(st.cached_bytes)),
        n => format!("{n} files downloaded ({})", size(st.cached_bytes)),
    }
}

// ---- Sync folders ---------------------------------------------------------------------

pub fn pairs(app: &App) -> Element<'_, Message> {
    let mut body = banners(app);
    let mut actions: Vec<Element<Message>> = Vec::new();
    if !app.config.pairs.is_empty() {
        actions.push(
            widget::button::standard("Sync all")
                .leading_icon(icon::from_name("emblem-synchronizing-symbolic"))
                .on_press_maybe((app.daemon_up == Some(true)).then_some(Message::SyncAll))
                .into(),
        );
    }
    if !app.config.shares.is_empty() {
        actions.push(
            widget::button::suggested("Add sync folder")
                .leading_icon(icon::from_name("list-add-symbolic"))
                .on_press(Message::AddPair)
                .into(),
        );
    }

    if app.config.shares.is_empty() {
        body.push(empty_state(
            "network-server-symbolic",
            "Connect a NAS share first",
            "Add an SMB or NFS share, then choose which of its folders to sync.",
            widget::button::suggested("Add NAS share")
                .on_press(Message::AddShare)
                .into(),
        ));
    } else if app.config.pairs.is_empty() {
        body.push(empty_state(
            "folder-remote-symbolic",
            "No folders are synced yet",
            "Pick a folder on your NAS and where to keep it on this computer.",
            widget::button::suggested("Add sync folder")
                .on_press(Message::AddPair)
                .into(),
        ));
    }

    for pair in &app.config.pairs {
        body.push(pair_card(app, pair));
    }
    page("Sync folders", actions, body)
}

fn pair_card<'a>(app: &'a App, pair: &'a SyncPair) -> Element<'a, Message> {
    let st = app.statuses.get(&pair.id);
    let (icon_name, headline) = state_line(pair, st, app.daemon_up);
    let share = app.config.share(pair.share_id);
    let remote = format!(
        "{}{}",
        share.map_or("?".to_string(), |s| s.protocol.display_url()),
        pair.remote_root()
    );
    let mode = match pair.mode {
        SyncMode::Offline => "Offline: every file kept on this computer".to_string(),
        SyncMode::OnDemand { retention_days } => {
            format!("On demand: downloaded when opened, kept {retention_days} days")
        }
    };

    let title_row = widget::Row::new()
        .push(icon::from_name(icon_name).size(24))
        .push(
            widget::Column::new()
                .push(text::heading(pair.name.as_str()))
                .push(text::caption(headline))
                .width(Length::Fill),
        )
        .push(
            widget::button::icon(icon::from_name("emblem-synchronizing-symbolic"))
                .tooltip("Sync now")
                .on_press_maybe(
                    (pair.enabled && app.daemon_up == Some(true))
                        .then_some(Message::SyncNow(pair.id)),
                ),
        )
        .push(
            widget::button::icon(icon::from_name("folder-open-symbolic"))
                .tooltip("Open folder")
                .on_press(Message::OpenFolder(pair.local_path.clone())),
        )
        .push(
            widget::button::icon(icon::from_name("document-edit-symbolic"))
                .tooltip("Edit")
                .on_press(Message::EditPair(pair.id)),
        )
        .push(
            widget::button::icon(icon::from_name("user-trash-symbolic"))
                .tooltip("Stop syncing")
                .on_press(Message::Ask(Confirm::RemovePair(pair.id))),
        )
        .push(widget::toggler(pair.enabled).on_toggle(move |on| Message::TogglePair(pair.id, on)))
        .spacing(spacing().space_xs)
        .align_y(Alignment::Center);

    let mut col = widget::Column::new()
        .push(title_row)
        .push(text::caption(format!(
            "{remote}  ⇄  {}",
            home_relative(&pair.local_path)
        )))
        .push(text::caption(mode))
        .spacing(spacing().space_xxs);

    if let Some(st) = st {
        if st.state == ipc::STATE_SYNCING && st.total > 0 {
            col = col
                .push(
                    widget::progress_bar::linear::Linear::new()
                        .progress(st.done as f32 / st.total as f32)
                        .width(Length::Fill),
                )
                .push(text::caption(st.message.as_str()));
        }
        if matches!(pair.mode, SyncMode::OnDemand { .. }) && st.cached_files > 0 {
            col = col.push(
                widget::Row::new()
                    .push(
                        text::caption(format!(
                            "{} on this computer; free up space to keep them only on the NAS",
                            downloaded(st)
                        ))
                        .width(Length::Fill),
                    )
                    .push(widget::button::standard("Free up space").on_press_maybe(
                        (app.daemon_up == Some(true)).then_some(Message::FreeUpSpace(pair.id)),
                    ))
                    .spacing(spacing().space_s)
                    .align_y(Alignment::Center),
            );
        }
        if st.needs_delete_confirmation {
            col = col.push(
                widget::Row::new()
                    .push(text::body(st.message.as_str()).width(Length::Fill))
                    .push(
                        widget::button::destructive("Review…")
                            .on_press(Message::Ask(Confirm::MassDelete(pair.id))),
                    )
                    .spacing(spacing().space_s)
                    .align_y(Alignment::Center),
            );
        }
        if st.conflicts > 0 {
            col = col.push(
                widget::Row::new()
                    .push(icon::from_name("dialog-warning-symbolic").size(16))
                    .push(
                        text::body(format!(
                            "{} file(s) changed in both places need your decision",
                            st.conflicts
                        ))
                        .width(Length::Fill),
                    )
                    .push(
                        widget::button::standard("Resolve…")
                            .on_press(Message::GoTo(Page::Conflicts)),
                    )
                    .spacing(spacing().space_s)
                    .align_y(Alignment::Center),
            );
        }
    }

    widget::container(col)
        .padding(spacing().space_s)
        .width(Length::Fill)
        .class(theme::Container::Card)
        .into()
}

// ---- Shares ---------------------------------------------------------------------------

pub fn shares(app: &App) -> Element<'_, Message> {
    let mut body = banners(app);
    if app.config.shares.is_empty() {
        body.push(empty_state(
            "network-server-symbolic",
            "No NAS shares",
            "Add the SMB or NFS share on your NAS that holds the folders you want to sync.",
            widget::button::suggested("Add NAS share")
                .on_press(Message::AddShare)
                .into(),
        ));
    } else {
        let mut section = settings::section();
        for s in &app.config.shares {
            let used = app
                .config
                .pairs
                .iter()
                .filter(|p| p.share_id == s.id)
                .count();
            let detail = match &s.protocol {
                Protocol::Smb { username, .. } if !username.is_empty() => {
                    format!("{} · signed in as {username}", s.protocol.display_url())
                }
                Protocol::Smb { .. } => format!("{} · guest", s.protocol.display_url()),
                Protocol::Nfs { version, .. } => {
                    format!("{} · NFS v{version}", s.protocol.display_url())
                }
            };
            section = section.add(
                settings::item_row(vec![
                    icon::from_name("network-server-symbolic").size(24).into(),
                    widget::Column::new()
                        .push(text::body(s.name.as_str()))
                        .push(text::caption(format!(
                            "{detail} · used by {used} sync folder(s)"
                        )))
                        .width(Length::Fill)
                        .into(),
                    widget::button::icon(icon::from_name("document-edit-symbolic"))
                        .tooltip("Edit")
                        .on_press(Message::EditShare(s.id))
                        .into(),
                    widget::button::icon(icon::from_name("user-trash-symbolic"))
                        .tooltip("Remove")
                        .on_press(Message::Ask(Confirm::RemoveShare(s.id)))
                        .into(),
                ])
                .align_y(Alignment::Center),
            );
        }
        body.push(section.into());
    }
    page(
        "NAS shares",
        vec![
            widget::button::suggested("Add NAS share")
                .leading_icon(icon::from_name("list-add-symbolic"))
                .on_press(Message::AddShare)
                .into(),
        ],
        body,
    )
}

// ---- Conflicts ------------------------------------------------------------------------

pub fn conflicts(app: &App) -> Element<'_, Message> {
    let mut body = banners(app);
    if app.conflicts.is_empty() {
        body.push(empty_state(
            "emblem-ok-symbolic",
            "No conflicts",
            "When a file is changed both on this computer and on the NAS before they could sync, \
             it is listed here so you can choose which version to keep.",
            widget::Space::new().into(),
        ));
    }
    for c in &app.conflicts {
        body.push(conflict_card(app, c));
    }
    page("Conflicts", Vec::new(), body)
}

fn side(
    label: &str,
    exists: bool,
    is_dir: bool,
    size_b: u64,
    mtime: i64,
) -> Element<'static, Message> {
    let detail = match (exists, is_dir) {
        (false, _) => "missing".to_string(),
        (true, true) => "a folder".to_string(),
        (true, false) => format!("{} · modified {}", size(size_b), when(mtime)),
    };
    widget::Column::new()
        .push(text::caption_heading(label.to_string()))
        .push(text::caption(detail))
        .width(Length::Fill)
        .into()
}

fn conflict_card<'a>(app: &'a App, c: &'a ConflictInfo) -> Element<'a, Message> {
    let pair_id = Uuid::parse_str(&c.pair_id).unwrap_or_default();
    let pair_name = app.config.pair(pair_id).map_or("?", |p| p.name.as_str());
    let pending = Resolution::parse(&c.resolution);
    let choose = |label: &'static str, res: Resolution| {
        let b = if pending == Some(res) {
            widget::button::suggested(label)
        } else {
            widget::button::standard(label)
        };
        b.on_press_maybe(
            (pending.is_none() && app.daemon_up == Some(true))
                .then(|| Message::Resolve(pair_id, c.path.clone(), res)),
        )
    };
    let status: Element<Message> = match pending {
        Some(r) => text::caption(format!(
            "Applying “{}” at the next sync…",
            match r {
                Resolution::KeepLocal => "keep this computer's version",
                Resolution::KeepRemote => "keep the NAS version",
                Resolution::KeepBoth => "keep both",
            }
        ))
        .into(),
        None => text::caption(format!("{} · found {}", c.description, ago(c.detected_at))).into(),
    };

    let col = widget::Column::new()
        .push(
            widget::Row::new()
                .push(icon::from_name("dialog-warning-symbolic").size(24))
                .push(
                    widget::Column::new()
                        .push(text::heading(c.path.as_str()))
                        .push(text::caption(format!("in {pair_name}")))
                        .width(Length::Fill),
                )
                .push(
                    widget::button::icon(icon::from_name("folder-open-symbolic"))
                        .tooltip("Show in folder")
                        .on_press(Message::OpenConflictFolder(pair_id, c.path.clone())),
                )
                .spacing(spacing().space_xs)
                .align_y(Alignment::Center),
        )
        .push(status)
        .push(
            widget::Row::new()
                .push(side(
                    "On this computer",
                    c.local_exists,
                    c.local_is_dir,
                    c.local_size,
                    c.local_mtime,
                ))
                .push(side(
                    "On the NAS",
                    c.remote_exists,
                    c.remote_is_dir,
                    c.remote_size,
                    c.remote_mtime,
                ))
                .spacing(spacing().space_m),
        )
        .push(
            widget::Row::new()
                .push(choose("Keep this computer's", Resolution::KeepLocal))
                .push(choose("Keep the NAS version", Resolution::KeepRemote))
                .push(choose("Keep both", Resolution::KeepBoth))
                .spacing(spacing().space_xs),
        )
        .spacing(spacing().space_xs);

    widget::container(col)
        .padding(spacing().space_s)
        .width(Length::Fill)
        .class(theme::Container::Card)
        .into()
}

// ---- Settings -------------------------------------------------------------------------

pub fn settings(app: &App) -> Element<'_, Message> {
    let general = &app.config.general;
    let minutes = (general.poll_interval_secs / 60).max(1) as u32;
    let service = match app.daemon_up {
        Some(true) => format!("Running (version {})", app.daemon_version),
        Some(false) => "Not running".to_string(),
        None => "Checking…".to_string(),
    };
    let mut service_row = widget::Row::new()
        .push(text::body(service).width(Length::Fill))
        .align_y(Alignment::Center);
    if app.daemon_up == Some(false) {
        service_row =
            service_row.push(widget::button::suggested("Start").on_press(Message::StartDaemon));
    }

    let sync = settings::section()
        .title("Syncing")
        .add(settings::item(
            "Check the NAS for changes every (minutes)",
            widget::spin_button(
                format!("{minutes}"),
                "minutes",
                minutes,
                1,
                1,
                24 * 60,
                Message::SetPollMinutes,
            ),
        ))
        .add(
            settings::item::builder("Notifications")
                .description("Tell me about conflicts and paused syncs")
                .toggler(general.notifications, Message::SetNotifications),
        );
    let svc = settings::section()
        .title("Sync service")
        .add(settings::item("Status", service_row))
        .add(settings::item(
            "Settings file",
            text::caption(
                nas_sync_core::Config::path()
                    .map(|p| home_relative(&p))
                    .unwrap_or_default(),
            ),
        ));

    let mut body = banners(app);
    body.push(sync.into());
    body.push(svc.into());
    page("Settings", Vec::new(), body)
}

// ---- Drawer forms ---------------------------------------------------------------------

fn field<'a>(label: &'a str, control: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    widget::Column::new()
        .push(text::caption_heading(label))
        .push(control)
        .spacing(spacing().space_xxs)
        .into()
}

pub fn share_form<'a>(_app: &'a App, f: &'a ShareForm) -> Element<'a, Message> {
    let m = Message::ShareForm;
    let mut col = widget::Column::new()
        .push(field(
            "Name",
            widget::text_input("e.g. Home NAS", &f.name).on_input(move |v| m(ShareMsg::Name(v))),
        ))
        .push(field(
            "Protocol",
            widget::dropdown(&PROTOCOLS, Some(f.protocol), move |i| {
                m(ShareMsg::Protocol(i))
            }),
        ))
        .push(field(
            "Server",
            widget::text_input("nas.local or 192.168.1.10", &f.server)
                .on_input(move |v| m(ShareMsg::Server(v))),
        ));

    if f.is_smb() {
        col = col
            .push(field(
                "Share name",
                widget::text_input("e.g. documents", &f.share)
                    .on_input(move |v| m(ShareMsg::Share(v))),
            ))
            .push(field(
                "User name (leave empty for guest access)",
                widget::text_input("", &f.username).on_input(move |v| m(ShareMsg::Username(v))),
            ))
            .push(field(
                if f.id.is_some() {
                    "Password (leave empty to keep the saved one)"
                } else {
                    "Password"
                },
                widget::secure_input(
                    "",
                    &f.password,
                    Some(m(ShareMsg::TogglePassword)),
                    f.password_hidden,
                )
                .on_input(move |v| m(ShareMsg::Password(v))),
            ))
            .push(field(
                "Workgroup or domain (optional)",
                widget::text_input("WORKGROUP", &f.workgroup)
                    .on_input(move |v| m(ShareMsg::Workgroup(v))),
            ))
            .push(text::caption(
                "The password is stored in your desktop keyring, not in a file.",
            ));
    } else {
        col = col
            .push(field(
                "Export path",
                widget::text_input("/volume1/data", &f.export).on_input(move |v| m(ShareMsg::Export(v))),
            ))
            .push(field(
                "Version",
                widget::dropdown(&NFS_VERSIONS, Some(f.nfs_version), move |i| m(ShareMsg::NfsVersion(i))),
            ))
            .push(text::caption(
                "NFS identifies you by your user id. The NAS must export this path to this computer.",
            ));
    }

    let test_label = if f.testing {
        "Testing…"
    } else {
        "Test connection"
    };
    col = col.push(
        widget::button::standard(test_label)
            .on_press_maybe((!f.testing).then_some(Message::TestConnection)),
    );
    match &f.test_result {
        Some(Ok(msg)) => {
            col = col.push(
                widget::Row::new()
                    .push(icon::from_name("emblem-ok-symbolic").size(16))
                    .push(text::body(msg.as_str()))
                    .spacing(spacing().space_xs),
            )
        }
        Some(Err(e)) => col = col.push(widget::warning(e.as_str())),
        None => {}
    }
    col.spacing(spacing().space_s).into()
}

pub fn pair_form<'a>(app: &'a App, f: &'a PairForm) -> Element<'a, Message> {
    let m = Message::PairForm;
    let share_names: Vec<String> = app.config.shares.iter().map(|s| s.name.clone()).collect();

    let mut remote = widget::Column::new()
        .push(
            widget::Row::new()
                .push(
                    widget::text_input("/", &f.remote_path)
                        .on_input(move |v| m(PairMsg::Remote(v)))
                        .width(Length::Fill),
                )
                .push(if f.browse.is_some() {
                    widget::button::standard("Done").on_press(Message::CloseBrowse)
                } else {
                    widget::button::standard("Browse…")
                        .on_press_maybe(f.share.map(|_| Message::Browse("/".into())))
                })
                .spacing(spacing().space_xs)
                .align_y(Alignment::Center),
        )
        .spacing(spacing().space_xxs);
    if let Some(b) = &f.browse {
        let mut list = widget::Column::new().spacing(spacing().space_xxxs);
        if b.loading {
            list = list.push(text::caption("Loading…"));
        } else if let Some(e) = &b.error {
            list = list.push(widget::warning(e.as_str()));
        } else {
            let cur = nas_sync_core::config::normalize_remote(&b.path);
            if !cur.is_empty() {
                let parent = cur
                    .rsplit_once('/')
                    .map(|(p, _)| p.to_string())
                    .unwrap_or_default();
                list = list.push(
                    widget::button::text("↑ Up one folder")
                        .leading_icon(icon::from_name("go-up-symbolic"))
                        .on_press(Message::Browse(if parent.is_empty() {
                            "/".into()
                        } else {
                            parent
                        })),
                );
            }
            if b.dirs.is_empty() {
                list = list.push(text::caption("No sub-folders"));
            }
            for d in &b.dirs {
                list = list.push(
                    widget::button::text(d.as_str())
                        .leading_icon(icon::from_name("folder-symbolic"))
                        .on_press(Message::Browse(format!("{cur}/{d}"))),
                );
            }
        }
        remote = remote.push(
            widget::container(widget::scrollable(list).height(Length::Fixed(200.0)))
                .padding(spacing().space_xxs)
                .class(theme::Container::Card),
        );
    }

    let mut col = widget::Column::new()
        .push(field(
            "Name",
            widget::text_input("e.g. Documents", &f.name).on_input(move |v| m(PairMsg::Name(v))),
        ))
        .push(field(
            "NAS share",
            widget::dropdown(share_names, f.share, move |i| m(PairMsg::Share(i))),
        ))
        .push(field("Folder on the NAS (sub-folders included)", remote))
        .push(field(
            "Folder on this computer",
            widget::Row::new()
                .push(
                    widget::text_input("~/NAS/Documents", &f.local_path)
                        .on_input(move |v| m(PairMsg::Local(v)))
                        .width(Length::Fill),
                )
                .push(widget::button::standard("Choose…").on_press(Message::ChooseLocal))
                .spacing(spacing().space_xs)
                .align_y(Alignment::Center),
        ))
        .push(text::caption_heading("How to sync"))
        .push(widget::radio(
            text::body("Offline: keep every file on this computer and sync changes both ways"),
            false,
            Some(f.on_demand),
            move |v| m(PairMsg::OnDemand(v)),
        ))
        .push(widget::radio(
            text::body("On demand: show all files, download only when opened (read-only for now)"),
            true,
            Some(f.on_demand),
            move |v| m(PairMsg::OnDemand(v)),
        ));
    if f.on_demand {
        col = col
            .push(text::caption(
                "The folder on this computer must be empty: it shows the NAS folder. \
                 Files can be opened but not changed yet.",
            ))
            .push(settings::item(
                "Keep downloaded files for (days)",
                widget::spin_button(
                    format!("{}", f.retention_days),
                    "days",
                    f.retention_days,
                    1,
                    1,
                    3650,
                    move |v| m(PairMsg::Retention(v)),
                ),
            ));
    }
    if !f.on_demand {
        col = col.push(settings::item(
            "Check the NAS every (minutes, 0 = default)",
            widget::spin_button(
                format!("{}", f.poll_minutes),
                "minutes",
                f.poll_minutes,
                1,
                0,
                24 * 60,
                move |v| m(PairMsg::Poll(v)),
            ),
        ));
    }
    col = col.push(field(
        if f.on_demand {
            "Hide files matching (comma separated, e.g. *.tmp, build/*)"
        } else {
            "Don't sync files matching (comma separated, e.g. *.tmp, build/*)"
        },
        widget::text_input("", &f.ignore).on_input(move |v| m(PairMsg::Ignore(v))),
    ));
    let mut section = settings::section();
    if !f.on_demand {
        section = section.add(
            settings::item::builder("Move files deleted on the NAS to the trash")
                .toggler(f.to_trash, move |v| m(PairMsg::Trash(v))),
        );
    }
    col = col.push(
        section.add(
            settings::item::builder("Show in the COSMIC Files sidebar")
                .toggler(f.sidebar, move |v| m(PairMsg::Sidebar(v))),
        ),
    );
    col.spacing(spacing().space_s).into()
}

/// Always-visible drawer footer: the form's error (if any) and Cancel / Save.
pub fn form_footer<'a>(error: Option<&'a str>, save: Message) -> Element<'a, Message> {
    let buttons = widget::Row::new()
        .push(widget::Space::new().width(Length::Fill))
        .push(widget::button::standard("Cancel").on_press(Message::CloseDrawer))
        .push(widget::button::suggested("Save").on_press(save))
        .spacing(spacing().space_xs);
    let mut col = widget::Column::new().spacing(spacing().space_xs);
    if let Some(e) = error {
        col = col.push(widget::warning(e));
    }
    col.push(buttons).into()
}
