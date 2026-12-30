//! The core that keeps running on Linux and macOS (`bluecaster-core` without
//! an option), as the real program: a client over its socket, a second start,
//! `--quit`, `--resync`, SIGTERM, and a start after a core was killed.
//!
//! Each test has its own instance and folder. The settings have no device and
//! no check for updates, so the core connects to nothing and stores no key. Only processes these tests
//! start are ended.

#![cfg(not(windows))]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

use ipc::{ClientMessage, Method, PROTOCOL_VERSION, read_frame, write_frame};
use serde_json::Value;
use tokio::net::UnixStream;

const EXE: &str = env!("CARGO_BIN_EXE_bluecaster-core");
const WAIT: Duration = Duration::from_secs(40);

/// A test's instance and folder, removed at its end
struct Instance {
    name: String,
    dir: PathBuf,
}

impl Instance {
    /// In /tmp: macOS' own temporary folder has a long path
    fn new(test: &str) -> Instance {
        let name = format!("res-{test}-{}", std::process::id());
        let dir = PathBuf::from(format!("/tmp/bc-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), r#"{"check_updates_on_startup": false}"#).unwrap();
        Instance { name, dir }
    }

    fn socket(&self) -> PathBuf {
        self.dir.join("run").join(format!("core-{}.sock", self.name))
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(EXE);
        c.args(args)
            .env("BLUECASTER_INSTANCE", &self.name)
            .env("BLUECASTER_CONFIG_DIR", &self.dir)
            // The socket goes into the test's folder
            .env_remove("XDG_RUNTIME_DIR")
            // No icon in the tray of the desktop the tests run on
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent/bus")
            .stdin(Stdio::null());
        c
    }

    fn start(&self, args: &[&str]) -> Core {
        Core(self.command(args).stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("the core starts"))
    }

    /// Runs to its end
    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Whether the saved settings say that a session was running
    fn session_kept(&self) -> bool {
        let text = std::fs::read_to_string(self.dir.join("settings.json")).unwrap();
        serde_json::from_str::<Value>(&text).unwrap()["resume_session"] == true
    }

    fn save_session(&self) {
        let settings = r#"{"check_updates_on_startup": false, "resume_session": true}"#;
        std::fs::write(self.dir.join("settings.json"), settings).unwrap();
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Ended also when an assertion fails
struct Core(Child);

impl Core {
    fn ended(&mut self) -> ExitStatus {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "the core still runs");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn signal(&self, name: &str) {
        let sent = Command::new("kill").args([name, &self.0.id().to_string()]).status().unwrap();
        assert!(sent.success());
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Client(UnixStream);

impl Client {
    /// Connects once the core listens, and reads its welcome and snapshot
    async fn connect(socket: &Path) -> Client {
        let deadline = Instant::now() + WAIT;
        let stream = loop {
            match ipc::socket::connect(socket).await {
                Ok(s) => break s,
                Err(e) => assert!(Instant::now() < deadline, "the core does not listen: {e}"),
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let mut client = Client(stream);
        let hello = ClientMessage::Hello { protocol: PROTOCOL_VERSION, client: "test".into() };
        write_frame(&mut client.0, &hello).await.unwrap();
        assert_eq!(client.next().await.unwrap()["type"], "welcome");
        assert_eq!(client.next().await.unwrap()["type"], "snapshot");
        client
    }

    /// None at the end of the connection
    async fn next(&mut self) -> Option<Value> {
        tokio::time::timeout(WAIT, read_frame(&mut self.0)).await.expect("no message").unwrap()
    }

    async fn request(&mut self, id: u64, call: Method) -> Value {
        write_frame(&mut self.0, &ClientMessage::Request { id, call }).await.unwrap();
        loop {
            let m = self.next().await.expect("the connection ended");
            if m["type"] == "response" && m["id"] == id {
                return m;
            }
        }
    }

    /// Reads to the end of the connection; whether the core said bye
    async fn said_bye(mut self) -> bool {
        let mut bye = false;
        while let Some(m) = self.next().await {
            bye |= m["event"]["kind"] == "bye";
        }
        bye
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_client_a_second_start_and_quit() {
    let inst = Instance::new("quit");
    inst.save_session();
    assert_eq!(inst.run(&["--quit"]).status.code(), Some(2), "none runs");
    assert_eq!(inst.run(&["--resync"]).status.code(), Some(2), "none runs");
    let mut core = inst.start(&[]);
    let mut client = Client::connect(&inst.socket()).await;
    let r = client.request(1, Method::StateSnapshot).await;
    assert!(r["error"].is_null() && r["result"].is_object(), "{r}");

    let second = inst.run(&[]);
    assert_eq!(second.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&second.stdout).contains("already running"));
    // Nothing streams
    assert_eq!(inst.run(&["--resync"]).status.code(), Some(1));
    assert!(client.request(2, Method::StateSnapshot).await["error"].is_null());

    let quit = inst.run(&["--quit"]);
    assert_eq!((quit.status.code(), String::from_utf8_lossy(&quit.stderr).as_ref()), (Some(0), ""));
    assert!(!inst.socket().exists());
    assert_eq!(core.ended().code(), Some(0));
    assert!(client.said_bye().await);
    assert!(!inst.session_kept(), "Exit forgets the session");
}

#[tokio::test(flavor = "current_thread")]
async fn sigterm_ends_the_core_and_keeps_the_session() {
    let inst = Instance::new("term");
    inst.save_session();
    let mut core = inst.start(&["--headless"]);
    let client = Client::connect(&inst.socket()).await;
    core.signal("-TERM");
    assert_eq!(core.ended().code(), Some(0));
    assert!(client.said_bye().await);
    assert!(!inst.socket().exists());
    assert!(inst.session_kept(), "the next start connects it again");
}

#[tokio::test(flavor = "current_thread")]
async fn a_killed_core_does_not_keep_the_next_one_from_starting() {
    let inst = Instance::new("kill");
    let mut core = inst.start(&["--background"]);
    drop(Client::connect(&inst.socket()).await);
    core.signal("-KILL");
    core.ended();
    assert!(inst.socket().exists(), "left behind");
    assert_eq!(inst.run(&["--quit"]).status.code(), Some(2), "nobody answers");
    let _next = inst.start(&["--background"]);
    let mut client = Client::connect(&inst.socket()).await;
    assert!(client.request(1, Method::StateSnapshot).await["error"].is_null());
}

/// As after restored settings: the new core starts while the old one is
/// still exiting
#[tokio::test(flavor = "current_thread")]
async fn a_restarted_core_waits_for_the_one_before_it() {
    let inst = Instance::new("again");
    let mut first = inst.start(&["--background"]);
    let client = Client::connect(&inst.socket()).await;
    let mut second = inst.start(&["--background", "--restarted"]);
    std::thread::sleep(Duration::from_millis(500));
    assert!(second.0.try_wait().unwrap().is_none(), "it waits");
    first.signal("-TERM");
    assert_eq!(first.ended().code(), Some(0));
    drop(client);
    let mut client = Client::connect(&inst.socket()).await;
    assert!(client.request(1, Method::StateSnapshot).await["error"].is_null());
    assert_eq!(inst.run(&["--quit"]).status.code(), Some(0));
    assert_eq!(second.ended().code(), Some(0));
}

/// The core's balloon arrives at a desktop of the test's own, on a D-Bus of
/// its own: the real desktop shows nothing
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread")]
async fn a_balloon_is_a_notification_of_the_desktop() {
    use linux_sys::test_bus::{Bus, answer, member, service, unknown};
    use std::collections::HashMap;
    type Notify = (String, u32, String, String, String, Vec<String>, HashMap<String, zbus::OwnedVariant>, i32);

    let Some(bus) = Bus::start() else { return };
    let (tx, shown) = std::sync::mpsc::channel();
    let _desktop = service(&bus, "org.freedesktop.Notifications", move |call| {
        Some(match member(call).as_str() {
            "GetCapabilities" => answer(call, &["body"].as_slice()),
            "Notify" => {
                let (app, _, _, summary, body, ..) = call.body().deserialize::<Notify>().unwrap();
                tx.send((app, summary, body)).unwrap();
                answer(call, &1u32)
            }
            _ => unknown(call),
        })
    });
    let inst = Instance::new("notify");
    let mut command = inst.command(&["--background"]);
    command.env("DBUS_SESSION_BUS_ADDRESS", bus.address()).stdout(Stdio::null()).stderr(Stdio::null());
    let _core = Core(command.spawn().expect("the core starts"));
    let mut client = Client::connect(&inst.socket()).await;
    // The one balloon that needs no headphones
    assert!(client.request(1, Method::AppHiddenToTray).await["error"].is_null());
    let (app, summary, body) = shown.recv_timeout(WAIT).expect("a notification");
    assert_eq!((app.as_str(), body.as_str()), ("BlueCaster", ""));
    assert!(summary.contains("BlueCaster"), "{summary}");
}

/// The core's icon in a tray of the test's own: it comes with the desktop's
/// tray, the clients are told, start at sign-in depends on it, and its menu
/// ends the core
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread")]
async fn the_tray_icon_comes_with_the_desktops_tray_and_quits() {
    use linux_sys::test_bus::{Bus, answer, member, service};
    use std::collections::HashMap;
    use zbus::{OwnedVariant, Variant};
    const WATCHER: &str = "org.kde.StatusNotifierWatcher";
    const MENU: &str = "com.canonical.dbusmenu";
    type Entry = (i32, HashMap<String, OwnedVariant>, Vec<OwnedVariant>);

    async fn told(client: &mut Client) -> bool {
        loop {
            let m = client.next().await.expect("the connection ended");
            if m["event"]["kind"] == "tray" {
                return m["event"]["value"].as_bool().unwrap();
            }
        }
    }

    let Some(bus) = Bus::start() else { return };
    let inst = Instance::new("tray");
    let mut command = inst.command(&["--background"]);
    command
        .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
        .env("XDG_CONFIG_HOME", inst.dir.join("config"))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut core = Core(command.spawn().expect("the core starts"));
    let mut client = Client::connect(&inst.socket()).await;
    let r = client.request(1, Method::StateSnapshot).await;
    assert_eq!(r["result"]["tray"], false, "a desktop without a tray");
    let mut settings: ipc::Settings = serde_json::from_value(r["result"]["settings"].clone()).unwrap();

    let (tx, items) = std::sync::mpsc::channel();
    let start = || {
        let tx = tx.clone();
        service(&bus, WATCHER, move |call| {
            Some(match member(call).as_str() {
                "RegisterStatusNotifierItem" => {
                    tx.send(call.body().deserialize::<String>().unwrap()).unwrap();
                    answer(call, &())
                }
                _ => answer(call, &Variant::from(true)),
            })
        })
    };
    let panel = start();
    assert!(told(&mut client).await);
    let item = items.recv_timeout(WAIT).unwrap();

    // Start at sign-in, in the tray
    let entry = inst.dir.join("config/autostart/BlueCaster.desktop");
    (settings.start_with_windows, settings.start_minimized) = (true, true);
    let r = client.request(2, Method::SettingsSet { settings: Box::new(settings.clone()) }).await;
    assert!(r["error"].is_null(), "{r}");
    let exec = std::fs::read_to_string(&entry).unwrap();
    assert!(exec.contains("bluecaster-core\" --tray\n"), "{exec}");
    settings.start_with_windows = false;
    let r = client.request(3, Method::SettingsSet { settings: Box::new(settings.clone()) }).await;
    assert!(r["error"].is_null() && !entry.exists(), "{r}");

    zbus::block_on(panel.close()).unwrap();
    assert!(!told(&mut client).await);
    // The same without a tray: the core looks for one when it starts
    settings.start_with_windows = true;
    let r = client.request(4, Method::SettingsSet { settings: Box::new(settings) }).await;
    assert!(r["error"].is_null(), "{r}");
    assert_eq!(std::fs::read_to_string(&entry).unwrap(), exec);

    let _panel = start();
    assert!(told(&mut client).await);
    assert_eq!(items.recv_timeout(WAIT).unwrap(), item, "the same icon again");
    let desktop = bus.connect();
    let menu = |method: &'static str, body: zbus::Structure<'static>| {
        zbus::block_on(desktop.call_method(Some(item.as_str()), "/MenuBar", Some(MENU), method, &body))
    };
    let everything = zbus::Structure::from((0i32, -1i32, Vec::<String>::new()));
    let layout = menu("GetLayout", everything).unwrap();
    let (_, (_, _, entries)): (u32, Entry) = layout.body().deserialize().unwrap();
    let quit = entries.into_iter().map(|e| Entry::try_from(e).unwrap()).next_back().unwrap();
    assert_eq!(quit.1["label"], OwnedVariant::try_from(Variant::from("Quit BlueCaster")).unwrap());
    let click = zbus::Structure::from((quit.0, "clicked".to_string(), Variant::from(0i32), 0u32));
    menu("Event", click).unwrap();
    assert_eq!(core.ended().code(), Some(0));
    assert!(client.said_bye().await);
}

/// "Start in the tray": without a tray the window opens, and with one only a
/// click opens it, with the desktop's token. The window is a script beside a
/// copy of the core: it writes down the token and its arguments.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread")]
async fn the_window_opens_without_a_tray_or_by_a_click() {
    use linux_sys::test_bus::{Bus, answer, member, service};
    use std::os::unix::fs::PermissionsExt;
    use zbus::Variant;
    const ITEM: &str = "org.kde.StatusNotifierItem";

    struct Program {
        inst: Instance,
        opened: PathBuf,
    }

    impl Program {
        fn new(test: &str) -> Program {
            let inst = Instance::new(test);
            let bin = inst.dir.join("bin");
            std::fs::create_dir(&bin).unwrap();
            let core = bin.join("bluecaster-core");
            if std::fs::hard_link(EXE, &core).is_err() {
                std::fs::copy(EXE, &core).unwrap();
            }
            let opened = inst.dir.join("opened");
            let window = bin.join("bluecaster");
            let script = "#!/bin/sh\necho \"[$XDG_ACTIVATION_TOKEN][$*]\" >> \"$BLUECASTER_CONFIG_DIR/opened\"\n";
            std::fs::write(&window, script).unwrap();
            std::fs::set_permissions(&window, std::fs::Permissions::from_mode(0o755)).unwrap();
            Program { inst, opened }
        }

        fn start(&self, bus: Option<&str>) -> Core {
            let mut command = Command::new(self.inst.dir.join("bin/bluecaster-core"));
            let like = self.inst.command(&["--tray"]);
            command.args(like.get_args());
            for (name, value) in like.get_envs() {
                match value {
                    Some(value) => command.env(name, value),
                    None => command.env_remove(name),
                };
            }
            if let Some(bus) = bus {
                command.env("DBUS_SESSION_BUS_ADDRESS", bus);
            }
            // Another program's, which the window must not get
            command.env("XDG_ACTIVATION_TOKEN", "old");
            Core(command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap())
        }

        fn wait_opened(&self) -> String {
            let deadline = Instant::now() + WAIT;
            loop {
                match std::fs::read_to_string(&self.opened) {
                    Ok(text) if text.ends_with('\n') => return text,
                    _ => assert!(Instant::now() < deadline, "no window opened"),
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    // No tray, and none can come: at once
    let program = Program::new("no-tray");
    let core = program.start(None);
    assert_eq!(program.wait_opened(), "[][]\n");
    drop(core);

    let Some(bus) = Bus::start() else { return };
    let (tx, items) = std::sync::mpsc::channel();
    let _panel = service(&bus, "org.kde.StatusNotifierWatcher", move |call| {
        Some(match member(call).as_str() {
            "RegisterStatusNotifierItem" => {
                tx.send(call.body().deserialize::<String>().unwrap()).unwrap();
                answer(call, &())
            }
            _ => answer(call, &Variant::from(true)),
        })
    });
    let program = Program::new("with-tray");
    let _core = program.start(Some(bus.address()));
    let item = items.recv_timeout(WAIT).unwrap();
    let mut client = Client::connect(&program.inst.socket()).await;
    let deadline = Instant::now() + WAIT;
    while client.request(1, Method::StateSnapshot).await["result"]["tray"] != true {
        assert!(Instant::now() < deadline, "no icon");
    }
    assert!(!program.opened.exists(), "only the icon shows");
    let desktop = bus.connect();
    let call = |method: &str, body: zbus::Structure<'static>| {
        zbus::block_on(desktop.call_method(Some(item.as_str()), "/StatusNotifierItem", Some(ITEM), method, &body))
            .unwrap();
    };
    call("ProvideXdgActivationToken", zbus::Structure::from(("click-1".to_string(),)));
    call("Activate", zbus::Structure::from((0i32, 0i32)));
    assert_eq!(program.wait_opened(), "[click-1][]\n");
}
