//! Desktop integration over D-Bus: an MPRIS media player, so what the
//! receiver is playing shows in GNOME's media controls (with pause and stop),
//! and desktop notifications with action buttons.

use anyhow::Result;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};
use zbus::{Connection, interface};

const BUS_NAME: &str = "org.mpris.MediaPlayer2.Airway";
const PATH: &str = "/org/mpris/MediaPlayer2";

/// What the receiver is playing.
#[derive(Debug, Clone, PartialEq)]
pub struct NowPlaying {
    pub title: String,
    pub artist: Option<String>,
    /// Who sent it ("iPad", "BubbleUPnP").
    pub source: String,
    pub paused: bool,
    /// DLNA media can be paused from here; a mirrored screen can't.
    pub can_pause: bool,
    pub length_us: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaAction {
    Play,
    Pause,
    PlayPause,
    Stop,
}

type Shared = Arc<Mutex<Option<NowPlaying>>>;

struct Root;

#[interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    fn raise(&self) {}
    fn quit(&self) {}
    #[zbus(property)]
    fn can_quit(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn can_raise(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn identity(&self) -> String {
        "Airway".into()
    }
    #[zbus(property)]
    fn desktop_entry(&self) -> String {
        "io.github.brent_holden.Airway".into()
    }
    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        vec![]
    }
    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        vec![]
    }
}

struct Player {
    now: Shared,
    actions: mpsc::UnboundedSender<MediaAction>,
    track: u64,
}

impl Player {
    fn send(&self, a: MediaAction) {
        let _ = self.actions.send(a);
    }
}

fn owned(v: Value<'_>) -> OwnedValue {
    v.try_to_owned().expect("plain value")
}

#[interface(name = "org.mpris.MediaPlayer2.Player")]
impl Player {
    fn next(&self) {}
    fn previous(&self) {}
    fn pause(&self) {
        self.send(MediaAction::Pause);
    }
    fn play_pause(&self) {
        self.send(MediaAction::PlayPause);
    }
    fn stop(&self) {
        self.send(MediaAction::Stop);
    }
    fn play(&self) {
        self.send(MediaAction::Play);
    }
    fn seek(&self, _offset: i64) {}
    fn set_position(&self, _track: ObjectPath<'_>, _position: i64) {}
    fn open_uri(&self, _uri: String) {}

    #[zbus(property)]
    fn playback_status(&self) -> String {
        match &*self.now.lock().unwrap() {
            Some(n) if n.paused => "Paused",
            Some(_) => "Playing",
            None => "Stopped",
        }
        .into()
    }
    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn set_rate(&self, _rate: f64) {}
    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        let mut m = HashMap::new();
        let path = format!("/io/github/brent_holden/Airway/track/{}", self.track);
        m.insert("mpris:trackid".into(), owned(Value::from(ObjectPath::try_from(path).unwrap())));
        if let Some(n) = &*self.now.lock().unwrap() {
            m.insert("xesam:title".into(), owned(Value::from(n.title.clone())));
            let artist = n.artist.clone().unwrap_or_else(|| n.source.clone());
            m.insert("xesam:artist".into(), owned(Value::from(vec![artist])));
            m.insert("xesam:album".into(), owned(Value::from(format!("from {}", n.source))));
            if let Some(l) = n.length_us {
                m.insert("mpris:length".into(), owned(Value::from(l)));
            }
        }
        m
    }
    #[zbus(property)]
    fn volume(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn set_volume(&self, _v: f64) {}
    #[zbus(property)]
    fn position(&self) -> i64 {
        0
    }
    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn can_play(&self) -> bool {
        self.now.lock().unwrap().as_ref().is_some_and(|n| n.can_pause)
    }
    #[zbus(property)]
    fn can_pause(&self) -> bool {
        self.now.lock().unwrap().as_ref().is_some_and(|n| n.can_pause)
    }
    #[zbus(property)]
    fn can_seek(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }
}

/// The MPRIS player. Its bus name is only owned while something plays, so
/// GNOME shows the media controls exactly then.
pub struct Mpris {
    conn: Connection,
    now: Shared,
    owned: bool,
    track: u64,
}

impl Mpris {
    pub async fn start(actions: mpsc::UnboundedSender<MediaAction>) -> Result<Self> {
        let conn = Connection::session().await?;
        let now: Shared = Default::default();
        conn.object_server().at(PATH, Root).await?;
        conn.object_server().at(PATH, Player { now: now.clone(), actions, track: 0 }).await?;
        Ok(Self { conn, now, owned: false, track: 0 })
    }

    pub async fn update(&mut self, np: Option<NowPlaying>) {
        if *self.now.lock().unwrap() == np {
            return;
        }
        let new_track = {
            let cur = self.now.lock().unwrap();
            match (&*cur, &np) {
                (Some(a), Some(b)) => a.title != b.title || a.source != b.source,
                _ => true,
            }
        };
        *self.now.lock().unwrap() = np.clone();
        if new_track {
            self.track += 1;
        }
        if let Ok(iface) = self.conn.object_server().interface::<_, Player>(PATH).await {
            iface.get_mut().await.track = self.track;
            let p = iface.get().await;
            let e = iface.signal_emitter();
            let _ = p.playback_status_changed(e).await;
            let _ = p.metadata_changed(e).await;
            let _ = p.can_pause_changed(e).await;
            let _ = p.can_play_changed(e).await;
        }
        match (np.is_some(), self.owned) {
            (true, false) => match self.conn.request_name(BUS_NAME).await {
                Ok(()) => self.owned = true,
                Err(e) => log::debug!("MPRIS: can't own {BUS_NAME}: {e}"),
            },
            (false, true) => {
                let _ = self.conn.release_name(BUS_NAME).await;
                self.owned = false;
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------- notifications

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

    fn close_notification(&self, id: u32) -> zbus::Result<()>;

    #[zbus(signal)]
    fn action_invoked(&self, id: u32, action_key: String) -> zbus::Result<()>;
}

/// Desktop notifications. Clicking an action button sends its key, with the
/// notification's id, to the channel given to `start`.
pub struct Notifier {
    proxy: NotificationsProxy<'static>,
}

impl Notifier {
    pub async fn start(actions: mpsc::UnboundedSender<(u32, String)>) -> Result<Self> {
        let conn = Connection::session().await?;
        let proxy = NotificationsProxy::new(&conn).await?;
        let mut stream = proxy.receive_action_invoked().await?;
        tokio::spawn(async move {
            use futures_util::StreamExt;
            while let Some(sig) = stream.next().await {
                if let Ok(a) = sig.args() {
                    if actions.send((a.id, a.action_key)).is_err() {
                        return;
                    }
                }
            }
        });
        Ok(Self { proxy })
    }

    /// Shows a notification (replacing `replaces` if non-zero); `actions` are
    /// (key, button label). Returns its id, 0 if it couldn't be shown.
    pub async fn notify(&self, summary: &str, body: &str, actions: &[(&str, &str)], replaces: u32) -> u32 {
        self.show(summary, body, actions, replaces, false).await
    }

    /// A question that stays on screen until answered (critical urgency).
    pub async fn ask(&self, summary: &str, body: &str, actions: &[(&str, &str)]) -> u32 {
        self.show(summary, body, actions, 0, true).await
    }

    async fn show(&self, summary: &str, body: &str, actions: &[(&str, &str)], replaces: u32, urgent: bool) -> u32 {
        let flat: Vec<&str> = actions.iter().flat_map(|(k, l)| [*k, *l]).collect();
        let mut hints = HashMap::new();
        hints.insert("desktop-entry", Value::from("io.github.brent_holden.Airway"));
        if urgent {
            hints.insert("urgency", Value::from(2u8));
        }
        match self
            .proxy
            .notify("Airway", replaces, "io.github.brent_holden.Airway", summary, body, &flat, hints, -1)
            .await
        {
            Ok(id) => id,
            Err(e) => {
                log::debug!("notification failed: {e}");
                0
            }
        }
    }

    pub async fn close(&self, id: u32) {
        if id != 0 {
            let _ = self.proxy.close_notification(id).await;
        }
    }
}
