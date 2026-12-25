//! The light or dark setting of the desktop. winit does not report it on Linux,
//! so this asks the desktop portal, and follows changes.

use egui::{Context, Theme};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
use std::sync::mpsc::channel;
use std::time::Duration;
use zbus::export::ordered_stream::OrderedStreamExt as _;
use zbus::message::Type;
use zbus::{Connection, MatchRule, MessageStream, OwnedVariant, Variant};

const SERVICE: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const INTERFACE: &str = "org.freedesktop.portal.Settings";
const APPEARANCE: (&str, &str) = ("org.freedesktop.appearance", "color-scheme");
const GTK_THEME: (&str, &str) = ("org.gnome.desktop.interface", "gtk-theme");

const UNKNOWN: u8 = 0;
const LIGHT: u8 = 1;
const DARK: u8 = 2;

/// How long the window may wait for the first answer, which normally takes a few
/// milliseconds. Without it, a dark desktop would see a white window first.
const PATIENCE: Duration = Duration::from_millis(200);

pub struct System(Arc<AtomicU8>);

impl System {
    /// Starts asking, on a thread. Make only one: the thread runs until the app ends.
    pub fn follow(ctx: &Context) -> Self {
        let seen = Arc::new(AtomicU8::new(UNKNOWN));
        let (store, ctx) = (seen.clone(), ctx.clone());
        let (answered, answer) = channel();
        std::thread::spawn(move || {
            // Without a session bus or portal, the theme just stays unknown.
            let _ = zbus::block_on(async {
                let bus = Connection::session().await?;
                watch(&bus, |theme| {
                    let theme = match theme {
                        None => UNKNOWN,
                        Some(Theme::Light) => LIGHT,
                        Some(Theme::Dark) => DARK,
                    };
                    if store.swap(theme, Relaxed) != theme {
                        ctx.request_repaint();
                    }
                    let _ = answered.send(());
                })
                .await
            });
        });
        // Also ends when the thread gives up.
        let _ = answer.recv_timeout(PATIENCE);
        Self(seen)
    }

    /// `None` if it is not known (yet).
    pub fn theme(&self) -> Option<Theme> {
        match self.0.load(Relaxed) {
            LIGHT => Some(Theme::Light),
            DARK => Some(Theme::Dark),
            _ => None,
        }
    }
}

/// Reports the theme now and after each change, until the connection ends.
async fn watch(bus: &Connection, mut report: impl FnMut(Option<Theme>)) -> zbus::Result<()> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(SERVICE)
        .interface(INTERFACE)
        .member("SettingChanged")
        .build()?;
    // Listen before asking, so that no change is missed.
    let mut changes = MessageStream::for_match_rule(rule, bus, None).await?;
    report(ask(bus).await);
    while let Some(change) = changes.next().await {
        let change = change?;
        let body = change.body();
        if let Ok((space, key, _)) = body.deserialize::<(String, String, OwnedVariant)>()
            && [APPEARANCE, GTK_THEME].contains(&(space.as_str(), key.as_str()))
        {
            report(ask(bus).await);
        }
    }
    Ok(())
}

async fn ask(bus: &Connection) -> Option<Theme> {
    let scheme = match read(bus, APPEARANCE).await {
        Some(Variant::U32(scheme)) => Some(scheme),
        _ => None,
    };
    let gtk = match read(bus, GTK_THEME).await {
        Some(Variant::Str(name)) => Some(name.to_string()),
        _ => None,
    };
    resolve(scheme, gtk.as_deref())
}

async fn read(bus: &Connection, setting: (&str, &str)) -> Option<Variant<'static>> {
    let reply = bus
        .call_method(Some(SERVICE), PATH, Some(INTERFACE), "Read", &setting)
        .await
        .ok()?;
    let mut value = Variant::from(reply.body().deserialize::<OwnedVariant>().ok()?);
    // `Read` wraps its answer in one variant more than needed.
    while let Variant::Variant(inner) = value {
        value = *inner;
    }
    Some(value)
}

/// 1 is dark, 2 is light, 0 is "no preference". Desktops that only have a dark
/// GTK theme, such as Cinnamon, can report 0: then the name of the theme decides.
fn resolve(scheme: Option<u32>, gtk: Option<&str>) -> Option<Theme> {
    match scheme {
        Some(1) => Some(Theme::Dark),
        Some(2) => Some(Theme::Light),
        _ => gtk.map(|name| Theme::from_dark_mode(name.to_lowercase().contains("dark"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use zbus::connection::Builder;

    /// A bus of its own, so that the test does not depend on the desktop.
    struct Bus(Child, String);

    impl Bus {
        fn start() -> Self {
            let mut child = Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address"])
                .stdout(Stdio::piped())
                .spawn()
                .expect("dbus-daemon is needed for this test");
            let mut address = String::new();
            let out = child.stdout.take().unwrap();
            BufReader::new(out).read_line(&mut address).unwrap();
            Self(child, address.trim().into())
        }
    }

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    struct Portal(u32);

    #[zbus::interface(name = "org.freedesktop.portal.Settings")]
    impl Portal {
        fn read(&self, space: &str, key: &str) -> zbus::fdo::Result<Variant<'static>> {
            if (space, key) == APPEARANCE {
                Ok(Variant::Variant(Box::new(Variant::U32(self.0))))
            } else {
                Err(zbus::fdo::Error::Failed("unknown".into()))
            }
        }
    }

    #[test]
    fn follows_the_desktop() {
        let bus = Bus::start();
        let connect = || Builder::address(bus.1.as_str());
        let portal = connect().name(SERVICE).serve_at(PATH, Portal(1));
        let portal = zbus::block_on(portal.build()).unwrap();
        let ours = zbus::block_on(connect().build()).unwrap();
        let (sender, themes) = channel();
        std::thread::spawn(move || {
            zbus::block_on(watch(&ours, |theme| sender.send(theme).unwrap()))
        });
        let next = || themes.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(next(), Some(Theme::Dark));

        zbus::block_on(async {
            let settings = portal.object_server().interface::<_, Portal>(PATH).await;
            settings.unwrap().get_mut().await.0 = 2;
            let change = (APPEARANCE.0, APPEARANCE.1, Variant::U32(2));
            portal
                .emit_signal(None::<&str>, PATH, INTERFACE, "SettingChanged", &change)
                .await
                .unwrap();
        });
        assert_eq!(next(), Some(Theme::Light));
    }

    #[test]
    fn the_gtk_theme_decides_without_a_preference() {
        assert_eq!(resolve(Some(1), Some("Adwaita")), Some(Theme::Dark));
        assert_eq!(resolve(Some(2), Some("Adwaita-dark")), Some(Theme::Light));
        assert_eq!(resolve(Some(0), Some("Mint-Y-Dark")), Some(Theme::Dark));
        assert_eq!(resolve(None, Some("Adwaita")), Some(Theme::Light));
        assert_eq!(resolve(None, None), None);
    }
}
