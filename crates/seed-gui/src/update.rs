//! The tray's **Check for updates** entry and the background update check.
//!
//! The GUI never downloads or installs anything. It asks the daemon:
//! `CheckUpdate` to compare versions and `StartUpdate` to start the update job
//! the installer set up (see `seed-daemon/src/update.rs`). Two things trigger a
//! check — the tray entry and a daily timer — and both feed one queue, so checks
//! never overlap and the tray label has a single writer.
//!
//! The update job stops and relaunches this GUI along with the daemon, so
//! everything here starts fresh after an update.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use gtk::glib;
use seed_ipc::transport;
use seed_ipc::{IpcRequest, IpcResponse, UpdateChannel, UpdateInfo};
use tokio::runtime::Handle;

use crate::notify;

/// How long after the GUI starts before its first unprompted update check. The
/// GUI starts at login, when the network is often not up yet and nobody wants a
/// notification.
const FIRST_CHECK: Duration = Duration::from_secs(90);
/// How often the GUI checks by itself after that.
const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
/// How soon to try again after an unprompted check that failed.
const RETRY_AFTER: Duration = Duration::from_secs(60 * 60);
/// How often the GUI looks at the clock to see whether a check is due. Short
/// next to a day, because the timer doesn't advance while the machine sleeps
/// and the wall clock does.
const POLL_SECS: u32 = 15 * 60;
/// The daemon's own HTTP timeout is 15 s; past this it isn't going to answer.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// A newer version the daemon can install on request, shared with the tray.
/// `Some` is what turns "Check for updates" into "Update to <version>".
pub type UpdateReady = Arc<Mutex<Option<String>>>;

/// Read the shared version. A poisoned lock still holds a usable value.
pub fn ready_version(ready: &Mutex<Option<String>>) -> Option<String> {
    ready.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// What the tray's update entry reads.
pub fn menu_label(ready: &Mutex<Option<String>>) -> String {
    label_for(ready_version(ready).as_deref())
}

fn label_for(version: Option<&str>) -> String {
    match version {
        Some(version) => format!("Update to {version}"),
        None => "Check for updates".to_string(),
    }
}

/// Everything the update loop needs from `build_ui`.
pub struct UpdateWiring {
    /// Runtime + socket for the IPC requests.
    pub handle: Handle,
    pub socket: PathBuf,
    /// A click on the tray's update entry.
    pub clicks: async_channel::Receiver<()>,
    /// Written here, read by the tray.
    pub ready: UpdateReady,
    /// Nudges the Linux tray to re-render after `ready` changes.
    pub tray_refresh: async_channel::Sender<()>,
}

/// What asked for an update check.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Trigger {
    /// The tray entry. Always answered with a notification.
    Clicked,
    /// The GUI's own timer. Silent unless there is a new version to announce.
    Scheduled,
}

/// Start the update loop and its timers on the GTK main context.
pub fn install(wiring: UpdateWiring) {
    let UpdateWiring {
        handle,
        socket,
        clicks,
        ready,
        tray_refresh,
    } = wiring;

    let (trigger_tx, trigger_rx) = async_channel::unbounded::<Trigger>();
    {
        let trigger_tx = trigger_tx.clone();
        glib::spawn_future_local(async move {
            while clicks.recv().await.is_ok() {
                let _ = trigger_tx.send(Trigger::Clicked).await;
            }
        });
    }
    {
        // The first unprompted check, a little after start.
        let first_tx = trigger_tx.clone();
        glib::timeout_add_local_once(FIRST_CHECK, move || {
            let _ = first_tx.try_send(Trigger::Scheduled);
        });
        // Then daily. The due time is wall-clock, and the timer only decides when
        // to look at the clock: a GLib timeout doesn't count time spent suspended,
        // so a 24-hour timeout on a laptop could take a week to fire.
        let mut due = SystemTime::now() + CHECK_EVERY;
        glib::timeout_add_seconds_local(POLL_SECS, move || {
            if SystemTime::now() >= due {
                due = SystemTime::now() + CHECK_EVERY;
                let _ = trigger_tx.try_send(Trigger::Scheduled);
            }
            glib::ControlFlow::Continue
        });
    }

    glib::spawn_future_local(async move {
        // The version already announced, so the daily check says it once.
        let mut announced: Option<String> = None;
        // A failed unprompted check is retried sooner than a day later.
        let mut retry_at: Option<Instant> = None;
        loop {
            let trigger = match retry_at {
                Some(at) => {
                    let wait = at.saturating_duration_since(Instant::now());
                    match glib::future_with_timeout(wait, trigger_rx.recv()).await {
                        Ok(Ok(t)) => t,
                        Ok(Err(_)) => break,
                        Err(_) => Trigger::Scheduled,
                    }
                }
                None => match trigger_rx.recv().await {
                    Ok(t) => t,
                    Err(_) => break,
                },
            };
            let clicked = trigger == Trigger::Clicked;

            // "Update to <version>" was clicked: install what was found.
            if let (true, Some(version)) = (clicked, ready_version(&ready)) {
                match daemon_request(&handle, &socket, IpcRequest::StartUpdate).await {
                    Ok(IpcResponse::Ok) => notify::os_notify(
                        &format!("Updating SEED Sync to {version}"),
                        "The update is installing. SEED Sync will restart when it is done.",
                    ),
                    Ok(IpcResponse::Err(e)) => notify::os_notify("Couldn't start the update", &e),
                    Ok(other) => {
                        tracing::warn!("unexpected reply to StartUpdate: {other:?}");
                        notify::os_notify(
                            "Couldn't start the update",
                            "The daemon gave an unexpected answer.",
                        );
                    }
                    Err(e) => {
                        notify::os_notify("Couldn't start the update", &daemon_unreachable(&e))
                    }
                }
                continue;
            }

            let failure = match daemon_request(&handle, &socket, IpcRequest::CheckUpdate).await {
                Ok(IpcResponse::Update(info)) => {
                    retry_at = None;
                    let outcome = update_outcome(&info);
                    let changed = {
                        let mut slot = ready.lock().unwrap_or_else(|e| e.into_inner());
                        let changed = *slot != outcome.install;
                        *slot = outcome.install.clone();
                        changed
                    };
                    if changed {
                        let _ = tray_refresh.try_send(());
                    }
                    let news = outcome.version.is_some() && outcome.version != announced;
                    if clicked || news {
                        notify::os_notify(&outcome.title, &outcome.body);
                    }
                    if outcome.version.is_some() {
                        announced = outcome.version;
                    }
                    continue;
                }
                Ok(IpcResponse::Err(e)) => e,
                Ok(other) => format!("unexpected reply: {other:?}"),
                // Includes a daemon older than this request: it can't decode the
                // frame and closes the connection. That can happen for a moment
                // around an update, so it is not worth a word unless somebody
                // asked.
                Err(e) => daemon_unreachable(&e),
            };
            if clicked {
                notify::os_notify("Couldn't check for updates", &failure);
            } else {
                tracing::debug!("background update check failed: {failure}");
                retry_at = Some(Instant::now() + RETRY_AFTER);
            }
        }
    });
}

/// What a `CheckUpdate` reply means for the tray and for the user.
#[derive(Debug, PartialEq, Eq)]
struct UpdateOutcome {
    /// The newer version, if there is one.
    version: Option<String>,
    /// The version the tray should offer to install: the same, but only where
    /// the daemon can run the update itself.
    install: Option<String>,
    title: String,
    body: String,
}

fn update_outcome(info: &UpdateInfo) -> UpdateOutcome {
    let version = match (&info.latest, info.available) {
        (Some(v), true) => v.clone(),
        _ => {
            return UpdateOutcome {
                version: None,
                install: None,
                title: "SEED Sync is up to date".into(),
                body: format!("Version {} is the latest.", info.installed),
            }
        }
    };
    let title = format!("SEED Sync {version} is available");
    let (install, body) = match info.channel {
        UpdateChannel::SelfManaged => (
            Some(version.clone()),
            format!("Choose “Update to {version}” in the tray menu to install it."),
        ),
        UpdateChannel::PackageManager => (
            None,
            info.hint
                .clone()
                .unwrap_or_else(|| "Update it with your system's package manager.".into()),
        ),
        UpdateChannel::Unknown => (
            None,
            info.hint.clone().unwrap_or_else(|| {
                "This copy doesn't update itself. Install the new version the way you installed this one."
                    .into()
            }),
        ),
    };
    UpdateOutcome {
        version: Some(version),
        install,
        title,
        body,
    }
}

/// Wording for "the request never got an answer".
fn daemon_unreachable(e: &std::io::Error) -> String {
    format!("The SEED Sync daemon didn't answer ({e}). It may be restarting.")
}

/// One request to the daemon from the GTK thread: the socket IO runs on the
/// Tokio side and the answer comes back over a channel.
async fn daemon_request(
    handle: &Handle,
    socket: &Path,
    req: IpcRequest,
) -> std::io::Result<IpcResponse> {
    let (tx, rx) = async_channel::bounded(1);
    let socket = socket.to_path_buf();
    handle.spawn(async move {
        let res = tokio::time::timeout(REQUEST_TIMEOUT, transport::oneshot_request(&socket, req))
            .await
            .unwrap_or_else(|_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "timed out",
                ))
            });
        let _ = tx.send(res).await;
    });
    rx.recv().await.unwrap_or_else(|_| {
        Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "request was dropped",
        ))
    })
}

#[cfg(test)]
mod tests {
    use seed_ipc::{UpdateChannel, UpdateInfo};

    use super::{label_for, update_outcome};

    fn info(latest: Option<&str>, available: bool, channel: UpdateChannel) -> UpdateInfo {
        UpdateInfo {
            installed: "0.9.1".into(),
            latest: latest.map(str::to_string),
            available,
            channel,
            hint: None,
        }
    }

    #[test]
    fn the_tray_entry_names_the_version_it_would_install() {
        assert_eq!(label_for(None), "Check for updates");
        assert_eq!(label_for(Some("0.10.0")), "Update to 0.10.0");
    }

    #[test]
    fn up_to_date_names_the_installed_version_and_offers_nothing() {
        let o = update_outcome(&info(Some("0.9.1"), false, UpdateChannel::SelfManaged));
        assert_eq!(o.version, None);
        assert_eq!(o.install, None);
        assert_eq!(o.title, "SEED Sync is up to date");
        assert!(o.body.contains("0.9.1"));
    }

    #[test]
    fn a_self_managed_install_offers_to_install_the_update() {
        let o = update_outcome(&info(Some("0.10.0"), true, UpdateChannel::SelfManaged));
        assert_eq!(o.version.as_deref(), Some("0.10.0"));
        assert_eq!(o.install.as_deref(), Some("0.10.0"));
        assert_eq!(o.title, "SEED Sync 0.10.0 is available");
    }

    /// The tray entry must stay "Check for updates": the daemon would refuse.
    #[test]
    fn a_packaged_install_announces_but_does_not_offer_to_install() {
        let mut i = info(Some("0.10.0"), true, UpdateChannel::PackageManager);
        i.hint = Some("Update it with: sudo dnf upgrade".into());
        let o = update_outcome(&i);
        assert_eq!(o.version.as_deref(), Some("0.10.0"));
        assert_eq!(o.install, None);
        assert_eq!(o.body, "Update it with: sudo dnf upgrade");

        let o = update_outcome(&info(Some("0.10.0"), true, UpdateChannel::Unknown));
        assert_eq!(o.install, None);
    }

    /// `available` without a version to name can't be acted on.
    #[test]
    fn no_latest_version_reads_as_up_to_date() {
        let o = update_outcome(&info(None, true, UpdateChannel::SelfManaged));
        assert_eq!(o.version, None);
        assert_eq!(o.install, None);
    }
}
