//! An icon in the system tray: a StatusNotifierItem with a menu, over D-Bus. KDE,
//! Cinnamon, XFCE and others show it, GNOME with an extension.
//!
//! Only what small apps need: the menu has no submenus, and while the icon exists only
//! its texts change. Knows nothing about the app, which gets an `Event` for each click.

use std::collections::HashMap;
use std::future::{self, Future};
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};
use zbus::connection::{Builder, Connection};
use zbus::export::ordered_stream::OrderedStreamExt as _;
use zbus::message::Type;
use zbus::object_server::SignalEmitter;
use zbus::{MatchRule, MessageStream, ObjectPath, OwnedVariant, Variant};

const ICON_PATH: &str = "/StatusNotifierItem";
const MENU_PATH: &str = "/MenuBar";
/// The part of the desktop that collects the icons of all apps.
const WATCHER: &str = "org.kde.StatusNotifierWatcher";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Event {
    Click,
    MiddleClick,
    /// The name of the chosen entry.
    Menu(&'static str),
    /// Whether the desktop shows the icon. Without it there is no way back to a
    /// hidden window. Sent at the start and after each change, and `false` at the end.
    Online(bool),
}

/// Square, with four bytes for each pixel: alpha, red, green, blue.
#[derive(Clone)]
pub struct Picture {
    pub size: usize,
    pub argb: Vec<u8>,
}

impl Picture {
    #[allow(dead_code, reason = "not every app needs it")]
    pub fn from_rgba(size: usize, mut pixels: Vec<u8>) -> Self {
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.rotate_right(1);
        }
        Self { size, argb: pixels }
    }
}

/// A line of the menu. In a label, `_` marks the letter that chooses the entry.
#[derive(Clone)]
pub struct Entry {
    name: &'static str,
    label: String,
    /// From the icon theme of the desktop, or empty.
    icon: &'static str,
    kind: Kind,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Item,
    Text,
    Separator,
}

impl Entry {
    pub fn item(name: &'static str, label: &str) -> Self {
        Self {
            name,
            label: label.into(),
            icon: "",
            kind: Kind::Item,
        }
    }

    /// Cannot be chosen.
    #[allow(dead_code, reason = "not every app has one")]
    pub fn text(name: &'static str, label: &str) -> Self {
        Self {
            kind: Kind::Text,
            ..Self::item(name, label)
        }
    }

    #[allow(dead_code, reason = "not every app has one")]
    pub fn separator() -> Self {
        Self {
            kind: Kind::Separator,
            ..Self::item("", "")
        }
    }

    #[allow(dead_code, reason = "not every app has one")]
    pub fn icon(self, icon: &'static str) -> Self {
        Self { icon, ..self }
    }

    fn properties(&self) -> Properties {
        let mut all = Properties::new();
        if self.kind == Kind::Separator {
            all.insert("type", "separator".into());
            return all;
        }
        all.insert("label", self.label.clone().into());
        if self.kind == Kind::Text {
            all.insert("enabled", false.into());
        }
        if !self.icon.is_empty() {
            all.insert("icon-name", self.icon.into());
        }
        all
    }
}

/// What the desktop shows.
pub struct Look {
    /// The same at each start: desktops remember by it where the icon goes.
    pub id: &'static str,
    pub title: String,
    /// A second line below the title, when the mouse is over the icon.
    pub detail: String,
    pub pictures: Vec<Picture>,
    pub menu: Vec<Entry>,
}

/// Removed from the tray on drop.
pub struct TrayIcon(Arc<Shared>);

struct Shared {
    state: Mutex<State>,
    tell: Box<dyn Fn(Event) + Send + Sync>,
}

struct State {
    look: Look,
    /// Not yet told to the desktop.
    changes: Vec<Change>,
    stop: bool,
    /// Wakes `serve`.
    waker: Option<Waker>,
}

#[derive(PartialEq)]
enum Change {
    Title,
    /// The index of the entry.
    Label(usize),
}

impl TrayIcon {
    /// The icon exists while the future runs, which needs a thread or task of its own.
    /// It ends when the `TrayIcon` is dropped, or with an error without a session bus.
    /// A desktop without a tray is not an error: it may still get one.
    ///
    /// `tell` is called from other threads, and must not wait for long.
    pub fn new(
        look: Look,
        tell: impl Fn(Event) + Send + Sync + 'static,
    ) -> (Self, impl Future<Output = zbus::Result<()>> + Send) {
        let (icon, shared) = Self::prepare(look, tell);
        (icon, run(shared, Builder::session()))
    }

    fn prepare(look: Look, tell: impl Fn(Event) + Send + Sync + 'static) -> (Self, Arc<Shared>) {
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                look,
                changes: Vec::new(),
                stop: false,
                waker: None,
            }),
            tell: Box::new(tell),
        });
        (Self(shared.clone()), shared)
    }

    #[allow(dead_code, reason = "not every app changes it")]
    pub fn set_title(&self, title: &str) {
        self.0.change(|look| {
            let new = look.title != title;
            look.title = title.into();
            new.then_some(Change::Title)
        });
    }

    #[allow(dead_code, reason = "not every app changes it")]
    pub fn set_detail(&self, detail: &str) {
        self.0.change(|look| {
            let new = look.detail != detail;
            look.detail = detail.into();
            new.then_some(Change::Title)
        });
    }

    #[allow(dead_code, reason = "not every app changes it")]
    pub fn set_label(&self, name: &str, label: &str) {
        self.0.change(|look| {
            let index = look.menu.iter().position(|entry| entry.name == name)?;
            let entry = &mut look.menu[index];
            let new = entry.label != label;
            entry.label = label.into();
            new.then_some(Change::Label(index))
        });
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.stop = true;
        state.wake();
    }
}

impl State {
    fn wake(&mut self) {
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change(&self, change: impl FnOnce(&mut Look) -> Option<Change>) {
        let mut state = self.lock();
        if let Some(change) = change(&mut state.look) {
            if !state.changes.contains(&change) {
                state.changes.push(change);
            }
            state.wake();
        }
    }
}

async fn run(shared: Arc<Shared>, bus: Builder<'_>) -> zbus::Result<()> {
    let result = serve(&shared, bus).await;
    (shared.tell)(Event::Online(false));
    result
}

/// What `serve` waits for.
enum Next {
    Stop,
    Changes(Vec<Change>),
    /// The watcher came or went. `None` when the connection ended.
    Watcher(Option<zbus::Result<zbus::Message>>),
}

async fn serve(shared: &Arc<Shared>, bus: Builder<'_>) -> zbus::Result<()> {
    static COUNT: AtomicU32 = AtomicU32::new(1);
    let count = COUNT.fetch_add(1, Relaxed);
    let name = format!("org.kde.StatusNotifierItem-{}-{count}", std::process::id());
    let connection = bus
        .serve_at(ICON_PATH, Item(shared.clone()))
        .serve_at(MENU_PATH, Menu(shared.clone()))
        .name(name.as_str())
        .build()
        .await?;
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender("org.freedesktop.DBus")
        .interface("org.freedesktop.DBus")
        .member("NameOwnerChanged")
        .arg(0, WATCHER)
        .build()?;
    // Listen before asking, so that no change is missed.
    let mut watchers = MessageStream::for_match_rule(rule, &connection, None).await?;
    (shared.tell)(Event::Online(register(&connection, &name).await));
    loop {
        let next = future::poll_fn(|context| {
            let mut state = shared.lock();
            if state.stop {
                return Poll::Ready(Next::Stop);
            }
            if !state.changes.is_empty() {
                return Poll::Ready(Next::Changes(std::mem::take(&mut state.changes)));
            }
            state.waker = Some(context.waker().clone());
            drop(state);
            Pin::new(&mut watchers.next())
                .poll(context)
                .map(Next::Watcher)
        });
        match next.await {
            Next::Stop => return connection.close().await,
            Next::Changes(changes) => {
                for change in changes {
                    announce(shared, &connection, change).await?;
                }
            }
            Next::Watcher(None) => return Ok(()),
            Next::Watcher(Some(message)) => {
                let message = message?;
                let body = message.body();
                let (_, _, owner) = body.deserialize::<(&str, &str, &str)>()?;
                let online = !owner.is_empty() && register(&connection, &name).await;
                (shared.tell)(Event::Online(online));
            }
        }
    }
}

/// Asks the desktop to show the icon. False if it has no tray.
async fn register(connection: &Connection, name: &str) -> bool {
    let path = "/StatusNotifierWatcher";
    let method = "RegisterStatusNotifierItem";
    connection
        .call_method(Some(WATCHER), path, Some(WATCHER), method, &(name,))
        .await
        .is_ok()
}

async fn announce(shared: &Shared, connection: &Connection, change: Change) -> zbus::Result<()> {
    match change {
        Change::Title => {
            let icon = SignalEmitter::new(connection, ICON_PATH)?;
            Item::new_title(&icon).await?;
            Item::new_tool_tip(&icon).await
        }
        Change::Label(index) => {
            let properties = shared.lock().look.menu[index].properties();
            let menu = SignalEmitter::new(connection, MENU_PATH)?;
            let changed = vec![(id(index), properties)];
            Menu::items_properties_updated(&menu, changed, Vec::new()).await
        }
    }
}

struct Item(Arc<Shared>);

/// Width, height and pixels.
type Pixmap = (i32, i32, Vec<u8>);

/// A small whole number: a size or a place in the menu.
fn number(value: usize) -> i32 {
    i32::try_from(value).unwrap_or(0)
}

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl Item {
    fn activate(&self, _x: i32, _y: i32) {
        (self.0.tell)(Event::Click);
    }

    fn secondary_activate(&self, _x: i32, _y: i32) {
        (self.0.tell)(Event::MiddleClick);
    }

    /// The desktop shows the menu itself.
    fn context_menu(&self, _x: i32, _y: i32) -> zbus::fdo::Result<()> {
        Err(zbus::fdo::Error::UnknownMethod(
            "see the property Menu".into(),
        ))
    }

    fn scroll(&self, _delta: i32, _orientation: &str) {}

    #[zbus(property)]
    fn category(&self) -> &str {
        "ApplicationStatus"
    }

    #[zbus(property)]
    fn id(&self) -> &str {
        self.0.lock().look.id
    }

    #[zbus(property)]
    fn title(&self) -> String {
        self.0.lock().look.title.clone()
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        "Active"
    }

    #[zbus(property)]
    fn window_id(&self) -> i32 {
        0
    }

    #[zbus(property)]
    fn menu(&self) -> ObjectPath<'_> {
        ObjectPath::from_static_str_unchecked(MENU_PATH)
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn icon_name(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<Pixmap> {
        let state = self.0.lock();
        let pixmap = |p: &Picture| (number(p.size), number(p.size), p.argb.clone());
        state.look.pictures.iter().map(pixmap).collect()
    }

    #[zbus(property)]
    fn overlay_icon_name(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn overlay_icon_pixmap(&self) -> Vec<Pixmap> {
        Vec::new()
    }

    #[zbus(property)]
    fn attention_icon_name(&self) -> &str {
        ""
    }

    #[zbus(property)]
    fn attention_icon_pixmap(&self) -> Vec<Pixmap> {
        Vec::new()
    }

    #[zbus(property)]
    fn attention_movie_name(&self) -> &str {
        ""
    }

    /// The name and the pixels of an icon, the title and the text.
    #[zbus(property)]
    fn tool_tip(&self) -> (String, Vec<Pixmap>, String, String) {
        let look = &self.0.lock().look;
        let (title, detail) = (look.title.clone(), look.detail.clone());
        (String::new(), Vec::new(), title, detail)
    }

    #[zbus(signal)]
    async fn new_title(icon: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn new_tool_tip(icon: &SignalEmitter<'_>) -> zbus::Result<()>;
}

struct Menu(Arc<Shared>);

type Properties = HashMap<&'static str, Variant<'static>>;
/// The id of an entry, its properties and its subentries.
type Layout = (i32, Properties, Vec<Variant<'static>>);

/// The menu itself has the id 0.
fn id(index: usize) -> i32 {
    number(index + 1)
}

impl Menu {
    /// The menu with the id 0, and then its entries.
    fn all(&self) -> Vec<(i32, Properties)> {
        let root = Properties::from([("children-display", "submenu".into())]);
        let state = self.0.lock();
        let entries = state.look.menu.iter().enumerate();
        std::iter::once((0, root))
            .chain(entries.map(|(index, entry)| (id(index), entry.properties())))
            .collect()
    }

    fn find(&self, wanted: i32) -> zbus::fdo::Result<Properties> {
        let found = self.all().into_iter().find(|(id, _)| *id == wanted);
        found.map(|(_, properties)| properties).ok_or_else(unknown)
    }

    fn act(&self, id: i32, event: &str) -> zbus::fdo::Result<()> {
        self.find(id)?;
        let index = usize::try_from(id).unwrap_or(0).checked_sub(1);
        let entry = index.and_then(|index| {
            let state = self.0.lock();
            let entry = state.look.menu.get(index)?;
            (entry.kind == Kind::Item).then_some(entry.name)
        });
        if let Some(name) = entry.filter(|_| event == "clicked") {
            (self.0.tell)(Event::Menu(name));
        }
        Ok(())
    }
}

fn unknown() -> zbus::fdo::Error {
    zbus::fdo::Error::InvalidArgs("no such entry".into())
}

#[zbus::interface(name = "com.canonical.dbusmenu")]
impl Menu {
    /// Always has all properties: `names` only lists which ones are needed.
    #[zbus(out_args("revision", "layout"))]
    fn get_layout(
        &self,
        parent: i32,
        depth: i32,
        #[allow(unused_variables, reason = "see above")] names: Vec<String>,
    ) -> zbus::fdo::Result<(u32, Layout)> {
        let mut children = Vec::new();
        if parent == 0 && depth != 0 {
            for (id, properties) in self.all().into_iter().skip(1) {
                let none = Vec::<Variant<'static>>::new();
                children.push(Variant::from((id, properties, none)));
            }
        }
        // The structure never changes, so there is only one revision.
        Ok((1, (parent, self.find(parent)?, children)))
    }

    /// No ids means all.
    fn get_group_properties(
        &self,
        ids: Vec<i32>,
        #[allow(unused_variables, reason = "all are sent")] names: Vec<String>,
    ) -> Vec<(i32, Properties)> {
        let mut all = self.all();
        all.retain(|(id, _)| ids.is_empty() || ids.contains(id));
        all
    }

    fn get_property(&self, id: i32, name: &str) -> zbus::fdo::Result<OwnedVariant> {
        let value = self.find(id)?.remove(name).ok_or_else(unknown)?;
        OwnedVariant::try_from(value).map_err(|e| zbus::fdo::Error::Failed(e.to_string()))
    }

    fn event(&self, id: i32, event: &str, _data: Variant<'_>, _time: u32) -> zbus::fdo::Result<()> {
        self.act(id, event)
    }

    /// Returns the ids that do not exist.
    fn event_group(&self, events: Vec<(i32, String, OwnedVariant, u32)>) -> Vec<i32> {
        let failed = |(id, event, ..): &(i32, String, OwnedVariant, u32)| {
            self.act(*id, event).err().map(|_| *id)
        };
        events.iter().filter_map(failed).collect()
    }

    /// Whether the menu has to be read again.
    fn about_to_show(&self, _id: i32) -> bool {
        false
    }

    fn about_to_show_group(&self, _ids: Vec<i32>) -> (Vec<i32>, Vec<i32>) {
        (Vec::new(), Vec::new())
    }

    #[zbus(property)]
    fn version(&self) -> u32 {
        3
    }

    #[zbus(property)]
    fn text_direction(&self) -> &str {
        "ltr"
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        "normal"
    }

    #[zbus(property)]
    fn icon_theme_path(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(signal)]
    async fn items_properties_updated(
        menu: &SignalEmitter<'_>,
        changed: Vec<(i32, Properties)>,
        removed: Vec<(i32, Vec<String>)>,
    ) -> zbus::Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc::channel;
    use std::sync::mpsc::{Receiver, Sender};
    use std::time::Duration;
    use zbus::block_on;

    /// A bus of its own, so that nothing appears on the desktop.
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

        fn connect(&self) -> Builder<'static> {
            Builder::address(self.1.as_str())
        }
    }

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// The desktop: gets the names of the icons.
    struct Watcher(Sender<String>);

    #[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
    impl Watcher {
        fn register_status_notifier_item(&self, name: String) {
            self.0.send(name).unwrap();
        }
    }

    fn desktop(bus: &Bus) -> (Connection, Receiver<String>) {
        let (sender, names) = channel();
        let desktop = bus
            .connect()
            .serve_at("/StatusNotifierWatcher", Watcher(sender))
            .name(WATCHER);
        (block_on(desktop.build()).unwrap(), names)
    }

    fn icon(bus: &Bus) -> (TrayIcon, Receiver<Event>) {
        let (sender, events) = channel();
        let look = Look {
            id: "test",
            title: "Title".into(),
            detail: String::new(),
            pictures: vec![Picture::from_rgba(1, vec![1, 2, 3, 4])],
            menu: vec![
                Entry::text("state", "Idle"),
                Entry::separator(),
                Entry::item("quit", "Quit").icon("application-exit"),
            ],
        };
        let (icon, shared) = TrayIcon::prepare(look, move |event| {
            let _ = sender.send(event);
        });
        let bus = bus.connect();
        std::thread::spawn(move || block_on(run(shared, bus)));
        (icon, events)
    }

    fn next<T>(from: &Receiver<T>) -> T {
        from.recv_timeout(Duration::from_secs(10)).unwrap()
    }

    /// Calls a method of the icon, or of its menu, as the desktop does.
    fn call<B>(
        desktop: &Connection,
        name: &str,
        path: &str,
        method: &str,
        body: &B,
    ) -> zbus::Message
    where
        B: zbus::export::serde::Serialize + zbus::DynamicType,
    {
        let interface = match method {
            "Get" => "org.freedesktop.DBus.Properties",
            _ if path == MENU_PATH => "com.canonical.dbusmenu",
            _ => "org.kde.StatusNotifierItem",
        };
        block_on(desktop.call_method(Some(name), path, Some(interface), method, body)).unwrap()
    }

    #[test]
    fn the_desktop_shows_the_icon_and_its_menu() {
        let bus = Bus::start();
        let (desktop, names) = desktop(&bus);
        let (icon, events) = icon(&bus);
        let name = next(&names);
        assert_eq!(next(&events), Event::Online(true));

        let get = |property: &str| {
            let body = ("org.kde.StatusNotifierItem", property);
            let reply = call(&desktop, &name, ICON_PATH, "Get", &body);
            Variant::from(reply.body().deserialize::<OwnedVariant>().unwrap())
        };
        assert_eq!(get("Title"), Variant::from("Title"));
        assert_eq!(get("IconPixmap"), vec![(1, 1, vec![4u8, 1, 2, 3])].into());

        let reply = call(
            &desktop,
            &name,
            MENU_PATH,
            "GetLayout",
            &(0, -1, Vec::<String>::new()),
        );
        type Menu = (u32, (i32, HashMap<String, OwnedVariant>, Vec<OwnedVariant>));
        let (_, (root, _, entries)) = reply.body().deserialize::<Menu>().unwrap();
        assert_eq!((root, entries.len()), (0, 3));

        call(&desktop, &name, ICON_PATH, "Activate", &(0, 0));
        assert_eq!(next(&events), Event::Click);
        call(&desktop, &name, ICON_PATH, "SecondaryActivate", &(0, 0));
        assert_eq!(next(&events), Event::MiddleClick);
        // The text and the separator do nothing.
        for id in [1, 2, 3] {
            let event = (id, "clicked", Variant::from(0), 0u32);
            call(&desktop, &name, MENU_PATH, "Event", &event);
        }
        assert_eq!(next(&events), Event::Menu("quit"));

        icon.set_title("New");
        assert_eq!(get("Title"), Variant::from("New"));

        drop(icon);
        assert_eq!(next(&events), Event::Online(false));
    }

    #[test]
    fn the_desktop_hears_about_changes() {
        let bus = Bus::start();
        let (desktop, names) = desktop(&bus);
        let (icon, _events) = icon(&bus);
        let name = next(&names);
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(name.as_str())
            .build()
            .unwrap();
        let mut signals = block_on(MessageStream::for_match_rule(rule, &desktop, None)).unwrap();
        let mut signal = || block_on(signals.next()).unwrap().unwrap();
        let member = |m: &zbus::Message| m.header().member().unwrap().to_string();

        icon.set_title("Title");
        icon.set_label("nothing", "Not there");
        icon.set_label("state", "Busy");
        let changed = signal();
        assert_eq!(member(&changed), "ItemsPropertiesUpdated");
        type Changed = (
            Vec<(i32, HashMap<String, OwnedVariant>)>,
            Vec<(i32, Vec<String>)>,
        );
        let (entries, _) = changed.body().deserialize::<Changed>().unwrap();
        assert_eq!(entries[0].0, 1);
        let label = Variant::from(entries[0].1["label"].clone());
        assert_eq!(label, Variant::from("Busy"));

        icon.set_detail("50%");
        assert_eq!(member(&signal()), "NewTitle");
        assert_eq!(member(&signal()), "NewToolTip");
    }

    #[test]
    fn the_icon_survives_a_restart_of_the_panel() {
        let bus = Bus::start();
        // Started before the desktop has a tray.
        let (_icon, events) = icon(&bus);
        assert_eq!(next(&events), Event::Online(false));
        for _ in 0..2 {
            let (desktop, names) = desktop(&bus);
            next(&names);
            assert_eq!(next(&events), Event::Online(true));
            block_on(desktop.close()).unwrap();
            assert_eq!(next(&events), Event::Online(false));
        }
    }

    #[test]
    fn dropped_at_once_it_still_ends() {
        let bus = Bus::start();
        let (_desktop, _names) = desktop(&bus);
        let (icon, events) = icon(&bus);
        drop(icon);
        while next(&events) != Event::Online(false) {}
    }
}
