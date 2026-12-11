//! Avahi over D-Bus (system bus): publish services and browse/resolve them.
//! Replaces the avahi-publish / avahi-browse CLI tools, which aren't
//! available inside a Flatpak sandbox (it needs
//! --system-talk-name=org.freedesktop.Avahi).

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use std::net::IpAddr;
use std::time::Duration;
use zbus::zvariant::OwnedObjectPath;
use zbus::{Connection, MatchRule, MessageStream, Proxy};

const DEST: &str = "org.freedesktop.Avahi";
const IF_UNSPEC: i32 = -1;
const PROTO_UNSPEC: i32 = -1;

/// Publish and browse on the chosen interface only (Settings → Network).
fn chosen_index() -> i32 {
    crate::net::chosen_iface().and_then(|i| crate::net::if_index(&i)).unwrap_or(IF_UNSPEC)
}

async fn server(conn: &Connection) -> Result<Proxy<'static>> {
    Ok(Proxy::new(conn, DEST, "/", "org.freedesktop.Avahi.Server").await?)
}

/// A published service group; unpublished when dropped (Avahi frees a
/// client's groups when its bus connection closes).
pub struct Published {
    conn: Connection,
    group: OwnedObjectPath,
}

/// A service to publish: (name, type such as "_airplay._tcp", port, TXT).
pub type Service<'a> = (&'a str, &'a str, u16, Vec<(String, String)>);

/// Publishes one or more services in a single entry group.
pub async fn publish(services: &[Service<'_>]) -> Result<Published> {
    let conn = Connection::system().await.context("connecting to the system bus for Avahi")?;
    let srv = server(&conn).await?;
    let group: OwnedObjectPath = srv.call("EntryGroupNew", &()).await.context("Avahi isn't running (avahi-daemon)")?;
    let g = Proxy::new(&conn, DEST, group.clone(), "org.freedesktop.Avahi.EntryGroup").await?;
    for (name, kind, port, txt) in services {
        let txt: Vec<Vec<u8>> = txt.iter().map(|(k, v)| format!("{k}={v}").into_bytes()).collect();
        g.call::<_, _, ()>("AddService", &(chosen_index(), PROTO_UNSPEC, 0u32, *name, *kind, "", "", *port, txt))
            .await
            .with_context(|| format!("publishing {kind} \"{name}\""))?;
    }
    g.call::<_, _, ()>("Commit", &()).await?;
    Ok(Published { conn, group })
}

impl Published {
    /// Resolves with an error message if the group hits a name collision or
    /// failure (states 3 and 4), e.g. another device already uses the name.
    pub async fn failed(&self) -> String {
        let rule = match MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender(DEST)
            .and_then(|b| b.interface("org.freedesktop.Avahi.EntryGroup"))
            .and_then(|b| b.member("StateChanged"))
            .and_then(|b| b.path(self.group.as_ref()))
        {
            Ok(b) => b.build(),
            Err(e) => return format!("Bonjour: {e}"),
        };
        let Ok(mut stream) = MessageStream::for_match_rule(rule, &self.conn, Some(8)).await else {
            return std::future::pending().await;
        };
        while let Some(Ok(msg)) = stream.next().await {
            if let Ok((state, err)) = msg.body().deserialize::<(i32, String)>() {
                match state {
                    3 => return "Bonjour name collision: another device on the network uses this receiver name".into(),
                    4 => return format!("Bonjour advertisement failed: {err}"),
                    _ => {}
                }
            }
        }
        std::future::pending().await
    }
}

#[derive(Debug, Clone)]
pub struct Resolved {
    pub iface: String,
    pub name: String,
    pub host: String,
    pub addr: IpAddr,
    pub port: u16,
    pub txt: Vec<(String, String)>,
}

fn iface_name(index: i32) -> String {
    let mut buf = [0 as libc::c_char; libc::IF_NAMESIZE];
    let p = unsafe { libc::if_indextoname(index as u32, buf.as_mut_ptr()) };
    if p.is_null() {
        return String::new();
    }
    unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }.to_string_lossy().into_owned()
}

/// Browses `kind` (e.g. "_googlecast._tcp") until Avahi reports it has
/// everything cached ("AllForNow") or `timeout`, then resolves each result.
pub async fn browse(kind: &str, timeout: Duration) -> Result<Vec<Resolved>> {
    let conn = Connection::system().await.context("connecting to the system bus for Avahi")?;
    let srv = server(&conn).await?;
    // Subscribe before creating the browser, or early signals are lost.
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(DEST)?
        .interface("org.freedesktop.Avahi.ServiceBrowser")?
        .build();
    let mut stream = MessageStream::for_match_rule(rule, &conn, Some(256)).await?;
    let browser: OwnedObjectPath = srv
        .call("ServiceBrowserNew", &(chosen_index(), PROTO_UNSPEC, kind, "", 0u32))
        .await
        .context("Avahi isn't running (avahi-daemon)")?;

    let mut found: Vec<(i32, i32, String, String)> = vec![];
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let msg = match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(Ok(m))) => m,
            _ => break,
        };
        let header = msg.header();
        if header.path().map(|p| p.as_str()) != Some(browser.as_str()) {
            continue;
        }
        match header.member().map(|m| m.as_str()) {
            Some("ItemNew") => {
                if let Ok((iface, proto, name, _ty, domain, _flags)) =
                    msg.body().deserialize::<(i32, i32, String, String, String, u32)>()
                {
                    found.push((iface, proto, name, domain));
                }
            }
            Some("AllForNow") => break,
            Some("Failure") => bail!("Avahi browse failed"),
            _ => {}
        }
    }
    let b = Proxy::new(&conn, DEST, browser, "org.freedesktop.Avahi.ServiceBrowser").await?;
    let _ = b.call::<_, _, ()>("Free", &()).await;

    let mut out = vec![];
    for (iface, proto, name, domain) in found {
        let r = tokio::time::timeout(
            Duration::from_secs(3),
            srv.call::<_, _, (i32, i32, String, String, String, String, i32, String, u16, Vec<Vec<u8>>, u32)>(
                "ResolveService",
                &(iface, proto, name.as_str(), kind, domain.as_str(), PROTO_UNSPEC, 0u32),
            ),
        )
        .await;
        let Ok(Ok((iface, _proto, name, _ty, _domain, host, _aproto, address, port, txt, _flags))) = r else {
            continue;
        };
        let Ok(addr) = address.parse::<IpAddr>() else { continue };
        let txt = txt
            .iter()
            .filter_map(|t| {
                let s = String::from_utf8_lossy(t);
                s.split_once('=').map(|(k, v)| (k.to_string(), v.to_string()))
            })
            .collect();
        out.push(Resolved { iface: iface_name(iface), name, host, addr, port, txt });
    }
    Ok(out)
}
