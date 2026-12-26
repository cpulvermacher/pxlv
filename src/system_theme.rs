//! Light / dark setting of the Linux desktop, which winit doesn't report:
//! `color-scheme` of the XDG settings portal, read and then watched on a
//! background thread. Without a portal it stays unknown.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use egui::Theme;
use futures_util::StreamExt as _;
use zbus::Variant;

const NAMESPACE: &str = "org.freedesktop.appearance";
const KEY: &str = "color-scheme";

const UNKNOWN: u8 = 0;
const DARK: u8 = 1;
const LIGHT: u8 = 2;

pub struct SystemTheme {
    theme: AtomicU8,
    ctx: egui::Context,
}

impl SystemTheme {
    pub fn watch(ctx: egui::Context) -> Arc<Self> {
        let this = Arc::new(SystemTheme {
            theme: AtomicU8::new(UNKNOWN),
            ctx,
        });
        let t = this.clone();
        let _ = std::thread::Builder::new()
            .name("system-theme".into())
            .spawn(move || {
                if let Err(e) = zbus::block_on(t.run())
                    && std::env::var_os("PXLV_DEBUG").is_some()
                {
                    eprintln!("system theme unavailable: {e}");
                }
            });
        this
    }

    pub fn get(&self) -> Option<Theme> {
        match self.theme.load(Ordering::Relaxed) {
            DARK => Some(Theme::Dark),
            LIGHT => Some(Theme::Light),
            _ => None,
        }
    }

    fn set(&self, value: &Variant<'_>) {
        if let Some(t) = parse(value) {
            self.theme.store(t, Ordering::Relaxed);
            self.ctx.request_repaint();
        }
    }

    async fn run(&self) -> zbus::Result<()> {
        let conn = zbus::Connection::session().await?;
        let portal = zbus::Proxy::new(
            &conn,
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.Settings",
        )
        .await?;
        // Subscribed before reading, so no change is missed.
        let mut changes = portal
            .receive_signal_with_args("SettingChanged", &[(0, NAMESPACE), (1, KEY)])
            .await?;
        // `Read` is deprecated for `ReadOne`, which older portals lack.
        let reply = portal.call_method("Read", &(NAMESPACE, KEY)).await?;
        self.set(&reply.body().deserialize()?);
        while let Some(msg) = changes.next().await {
            let body = msg.body();
            let (_, _, value): (&str, &str, Variant<'_>) = body.deserialize()?;
            self.set(&value);
        }
        Ok(())
    }
}

/// 1 = prefer dark, 2 = prefer light, anything else = no preference, which
/// GNOME reports for its light style.
fn parse(value: &Variant<'_>) -> Option<u8> {
    match value {
        // `Read` wraps the value twice.
        Variant::Variant(v) => parse(v),
        Variant::U32(1) => Some(DARK),
        Variant::U32(_) => Some(LIGHT),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_scheme_values() {
        assert_eq!(parse(&Variant::U32(0)), Some(LIGHT));
        assert_eq!(parse(&Variant::U32(1)), Some(DARK));
        assert_eq!(parse(&Variant::U32(2)), Some(LIGHT));
        let nested = Variant::Variant(Box::new(Variant::U32(1)));
        assert_eq!(parse(&nested), Some(DARK));
        assert_eq!(parse(&Variant::Bool(true)), None);
    }
}
