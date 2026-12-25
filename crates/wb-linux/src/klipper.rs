//! KDE Klipper over the D-Bus session bus (shared clipboard, text only).
//!
//! Service `org.kde.klipper`, path `/klipper`, interface `org.kde.klipper.klipper`
//! (introspected on the target machine): methods `getClipboardContents() -> s` and
//! `setClipboardContents(s)`, signal `clipboardHistoryUpdated`. Nothing here logs clipboard
//! content.

use anyhow::{Context, Result, bail};

const SERVICE: &str = "org.kde.klipper";
const PATH: &str = "/klipper";
const IFACE: &str = "org.kde.klipper.klipper";

/// Clipboard-change signals.
pub struct Changes(zbus::MessageStream);

impl Changes {
    /// Wait for the next change; `false` when the bus connection ended. Cancel-safe.
    pub async fn next(&mut self) -> bool {
        use futures_util::StreamExt;
        self.0.next().await.is_some()
    }
}

pub struct Klipper {
    conn: zbus::Connection,
}

impl Klipper {
    /// Connect; fails when no Klipper owns its name (the caller warns once and goes without).
    pub async fn connect(conn: &zbus::Connection) -> Result<Klipper> {
        let reply = conn
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "NameHasOwner",
                &SERVICE,
            )
            .await
            .context("D-Bus NameHasOwner")?;
        let has: bool = reply.body().deserialize()?;
        if !has {
            bail!("Klipper ({SERVICE}) is not running");
        }
        Ok(Klipper { conn: conn.clone() })
    }

    /// A stream of `clipboardHistoryUpdated` signals (one item per change).
    pub async fn changes(&self) -> Result<Changes> {
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface(IFACE)
            .member("clipboardHistoryUpdated")
            .path(PATH)
            .build()?;
        Ok(Changes(
            zbus::MessageStream::for_match_rule(rule, &self.conn, std::num::NonZeroUsize::new(8))
                .await?,
        ))
    }

    pub async fn get(&self) -> Result<String> {
        let reply = self
            .conn
            .call_method(
                Some(SERVICE),
                PATH,
                Some(IFACE),
                "getClipboardContents",
                &(),
            )
            .await
            .context("Klipper getClipboardContents")?;
        Ok(reply.body().deserialize()?)
    }

    pub async fn set(&self, text: &str) -> Result<()> {
        self.conn
            .call_method(
                Some(SERVICE),
                PATH,
                Some(IFACE),
                "setClipboardContents",
                &text,
            )
            .await
            .context("Klipper setClipboardContents")?;
        Ok(())
    }
}
