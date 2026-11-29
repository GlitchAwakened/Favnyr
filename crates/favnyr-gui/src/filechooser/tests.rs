use std::collections::BTreeSet;
use std::ffi::OsString;
use std::future::Future;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use zbus::zvariant::{OwnedObjectPath, Value};

use super::{
    protocol::{ChooserOptions, Completion, Options, Reply},
    selection::{Glob, Selection, native_path},
    service::{BUS_NAME, Hub, OBJECT_PATH, Request, Service},
};

#[test]
fn all_methods_preserve_parent_and_explicit_non_modal_requests() {
    for parse in [
        ChooserOptions::parse,
        ChooserOptions::parse_save,
        ChooserOptions::parse_many,
    ] {
        let mut options = Options::from([("modal".into(), false.into())]);
        options.insert(
            "files".into(),
            Value::from(vec![b"file01.txt\0".to_vec()])
                .try_to_owned()
                .unwrap(),
        );
        let parsed = parse(String::new(), "x11:12", options).unwrap();
        assert_eq!(parsed.parent, super::parent::Parent::X11(0x12));
        assert!(!parsed.modal);
        assert!(
            parse(
                String::new(),
                "x11:12",
                Options::from([("modal".into(), 1u32.into())])
            )
            .is_err()
        );
    }
}

#[test]
fn native_paths_and_globs_keep_filename_bytes() {
    let path = native_path(b"/folder01/my file\xff.txt\0".to_vec()).unwrap();
    assert_eq!(path.as_os_str().as_bytes(), b"/folder01/my file\xff.txt");
    assert!(Glob::new("*.txt").unwrap().matches(&path));
    assert!(!Glob::new("*.png").unwrap().matches(&path));
    assert!(
        Glob::new("file[0-9].?")
            .unwrap()
            .matches(Path::new("/folder01/file2.a"))
    );
    for bytes in [
        b"relative\0".as_slice(),
        b"/folder01",
        b"/folder01\0extra\0",
        b"\0",
    ] {
        assert!(native_path(bytes.to_vec()).is_err());
    }
    assert!(Glob::new("a\0b").is_err());
}

pub(super) fn choice_options() -> Options {
    let choices: Vec<super::choices::WireChoice> = vec![
        (
            "mode".into(),
            "Mode".into(),
            vec![
                ("first".into(), "First".into()),
                ("second".into(), "Second".into()),
            ],
            "second".into(),
        ),
        ("enabled".into(), "Enabled".into(), vec![], "".into()),
    ];
    Options::from([(
        "choices".into(),
        Value::from(choices).try_to_owned().unwrap(),
    )])
}

fn assert_choices(results: &mut Options) {
    assert_eq!(
        Vec::<(String, String)>::try_from(results.remove("choices").unwrap()).unwrap(),
        vec![
            ("mode".into(), "first".into()),
            ("enabled".into(), "true".into())
        ]
    );
}

#[test]
fn choices_validate_ids_defaults_and_results_for_all_methods() {
    let parsers = [
        ChooserOptions::parse,
        ChooserOptions::parse_save,
        ChooserOptions::parse_many,
    ];
    for parse in parsers {
        let mut options = choice_options();
        options.insert(
            "files".into(),
            Value::from(vec![b"file01.txt\0".to_vec()])
                .try_to_owned()
                .unwrap(),
        );
        let parsed = parse(String::new(), "", options).unwrap();
        assert_eq!(
            parsed.choices.iter().map(|c| c.initial).collect::<Vec<_>>(),
            vec![1, 0]
        );
        let (_, mut reply) = parsed.result(vec![], 0, &[0, 1]).unwrap();
        assert_choices(&mut reply);
        assert!(parsed.result(vec![], 0, &[]).is_err());
        assert!(parsed.result(vec![], 0, &[2, 0]).is_err());
        assert!(parsed.result(vec![], 0, &[0, 2]).is_err());
    }
    use super::choices::{WireChoice, parse};
    let base: WireChoice = ("id".into(), "Label".into(), vec![], "true".into());
    assert_eq!(parse(vec![base.clone()]).unwrap()[0].initial, 1);
    assert!(parse(vec![base.clone(), base.clone()]).is_err());
    assert!(parse(vec![base.clone(); 33]).is_err());
    for invalid in [
        ("".into(), "Label".into(), vec![], "".into()),
        ("id".into(), "".into(), vec![], "".into()),
        ("id".into(), "Label".into(), vec![], "other".into()),
        (
            "id".into(),
            "Label".into(),
            vec![("a".into(), "A".into()), ("a".into(), "B".into())],
            "".into(),
        ),
        (
            "id".into(),
            "Label".into(),
            vec![("a".into(), "".into())],
            "".into(),
        ),
        (
            "id".into(),
            "Label".into(),
            vec![("a".into(), "A".into())],
            "missing".into(),
        ),
        ("id".into(), "x".repeat(1025), vec![], "".into()),
    ] {
        assert!(parse(vec![invalid]).is_err());
    }
    let choice = parse(vec![(
        "id".into(),
        "Label".into(),
        vec![("a".into(), "A".into())],
        "".into(),
    )])
    .unwrap();
    assert_eq!(choice[0].value(choice[0].initial), Some("a"));
}

#[test]
fn options_reject_wrong_types_and_unsupported_features_without_weakening_filters() {
    let mut options = Options::new();
    options.insert("multiple".into(), true.into());
    options.insert(
        "current_folder".into(),
        Value::from(b"/folder01\0".to_vec()).try_to_owned().unwrap(),
    );
    let filter = ("Documents".to_owned(), vec![(0u32, "*.txt".to_owned())]);
    options.insert(
        "current_filter".into(),
        Value::from(filter.clone()).try_to_owned().unwrap(),
    );
    let parsed = ChooserOptions::parse("Choose".into(), "", options).unwrap();
    assert!(parsed.multiple);
    assert_eq!(parsed.folder.as_deref(), Some(Path::new("/folder01")));
    assert_eq!(parsed.filters, vec![filter.clone()]);
    let (status, mut results) = parsed
        .result(vec!["file:///folder01/file.txt".into()], 0, &[])
        .unwrap();
    assert_eq!(status, 0);
    assert_eq!(
        <(String, Vec<(u32, String)>)>::try_from(results.remove("current_filter").unwrap())
            .unwrap(),
        filter
    );
    assert_eq!(
        Vec::<String>::try_from(results.remove("uris").unwrap()).unwrap(),
        vec!["file:///folder01/file.txt"]
    );
    let invalid = Options::from([("multiple".into(), 1u32.into())]);
    assert!(ChooserOptions::parse(String::new(), "", invalid).is_err());
    let mime = ("Images".to_owned(), vec![(1u32, "image/png".to_owned())]);
    let supported = Options::from([(
        "filters".into(),
        Value::from(vec![mime]).try_to_owned().unwrap(),
    )]);
    assert!(ChooserOptions::parse(String::new(), "", supported).is_ok());
    let attached =
        ChooserOptions::parse(String::new(), "wayland:handle01", Options::new()).unwrap();
    assert!(attached.modal);
    assert_eq!(
        attached.parent,
        super::parent::Parent::Wayland("handle01".into())
    );
    assert!(ChooserOptions::parse(String::new(), "unknown:parent", Options::new()).is_err());
}

#[test]
fn selection_ranges_modes_and_refresh_never_reconstruct_lossy_labels() {
    let folder = crate::test_support::TestFolder::new();
    std::fs::create_dir(folder.0.join("folder01")).unwrap();
    for name in [b"file01.txt".as_slice(), b"file02\xff.txt", b"file03.txt"] {
        std::fs::write(folder.0.join(OsString::from_vec(name.to_vec())), []).unwrap();
    }
    let mut entries = favnyr_core::fs::list_dir(&folder.0, false).unwrap();
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    let native = entries[1].path.clone();
    let mut selection = Selection::default();
    selection.replace(entries.clone());
    selection.select(0, true, false, false);
    selection.select(2, true, false, true);
    assert_eq!(selection.chosen, BTreeSet::from([0, 1, 2]));
    selection.select(1, true, true, false);
    assert_eq!(selection.chosen, BTreeSet::from([0, 2]));
    selection.select(1, false, true, true);
    assert_eq!(selection.paths(&folder.0, false), vec![native]);
    selection.all(false, true);
    assert_eq!(selection.paths(&folder.0, false).len(), 3);
    selection.select(3, false, false, false);
    assert!(selection.paths(&folder.0, false).is_empty());
    assert_eq!(
        selection.paths(&folder.0, true),
        vec![folder.0.join("folder01")]
    );
    selection.replace(entries);
    assert!(selection.paths(&folder.0, false).is_empty());
    assert_eq!(selection.paths(&folder.0, true), vec![folder.0.clone()]);
}

#[test]
fn completion_is_terminal_and_wakes_the_waiter() {
    struct Counter(std::sync::atomic::AtomicUsize);
    impl Wake for Counter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let counter = Arc::new(Counter(Default::default()));
    let waker = Waker::from(counter.clone());
    let mut context = Context::from_waker(&waker);
    let completion = Completion::default();
    let mut future = Box::pin(completion.wait());
    assert!(future.as_mut().poll(&mut context).is_pending());
    completion.cancel();
    completion.finish((0, Options::new()));
    assert!(completion.finished());
    assert_eq!(counter.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(matches!(
        future.as_mut().poll(&mut context),
        Poll::Ready((1, _))
    ));
}

fn await_request(hub: &Hub) -> Arc<Request> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(request) = hub.pop() {
            return request;
        }
        assert!(
            Instant::now() < deadline,
            "backend did not deliver a request"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn open(connection: &zbus::blocking::Connection, handle: &str) -> zbus::Result<Reply> {
    call(connection, handle, "OpenFile")
}

fn mixed_filter() -> super::protocol::Filter {
    (
        "Images and text".into(),
        vec![(1, "image/*".into()), (0, "*.txt".into())],
    )
}

fn call(
    connection: &zbus::blocking::Connection,
    handle: &str,
    method: &str,
) -> zbus::Result<Reply> {
    let mut options = if method == "SaveFiles" {
        Options::from([(
            "files".into(),
            Value::from(vec![b"file02.txt\0".to_vec(), b"file01.txt\0".to_vec()])
                .try_to_owned()
                .unwrap(),
        )])
    } else {
        Options::new()
    };
    options.extend(choice_options());
    if method != "SaveFiles" {
        options.insert(
            "current_filter".into(),
            Value::from(mixed_filter()).try_to_owned().unwrap(),
        );
    }
    connection
        .call_method(
            Some(BUS_NAME),
            OBJECT_PATH,
            Some("org.freedesktop.impl.portal.FileChooser"),
            method,
            &(
                OwnedObjectPath::try_from(handle).unwrap(),
                "",
                "",
                "Choose",
                options,
            ),
        )?
        .body()
        .deserialize()
}

#[test]
#[ignore = "requires an explicitly supplied private FAVNYR_TEST_BUS_ADDRESS"]
fn private_bus_checks_authorization_concurrency_cancellation_and_restart() {
    // Never connect this test to the ambient desktop session bus.
    let address = std::env::var("FAVNYR_TEST_BUS_ADDRESS").expect("Run on an isolated test bus");
    let connect = || {
        zbus::blocking::connection::Builder::address(address.as_str())
            .unwrap()
            .method_timeout(Duration::from_secs(8))
            .build()
            .unwrap()
    };
    let frontend = connect();
    frontend
        .request_name("org.freedesktop.portal.Desktop")
        .unwrap();
    let hub = Arc::new(Hub::default());
    let service = Service::start(hub.clone(), &address).unwrap();
    const FIRST: &str = "/org/freedesktop/portal/desktop/request/1_1/first";
    const SECOND: &str = "/org/freedesktop/portal/desktop/request/1_1/second";
    assert!(open(&connect(), FIRST).is_err());
    assert!(call(&connect(), FIRST, "SaveFile").is_err());
    assert!(call(&connect(), FIRST, "SaveFiles").is_err());
    assert!(hub.pop().is_none());
    // Close as soon as the object exists, without consuming the UI queue.
    for method in ["OpenFile", "SaveFile", "SaveFiles"] {
        let caller = frontend.clone();
        let pending = std::thread::spawn(move || call(&caller, FIRST, method));
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            match frontend.call_method(
                Some(BUS_NAME),
                FIRST,
                Some("org.freedesktop.impl.portal.Request"),
                "Close",
                &(),
            ) {
                Ok(_) => break,
                Err(zbus::Error::MethodError(name, _, _))
                    if matches!(
                        name.as_str(),
                        "org.freedesktop.DBus.Error.UnknownObject"
                            | "org.freedesktop.DBus.Error.UnknownInterface"
                    ) => {}
                Err(error) => panic!("Unexpected early Close failure: {error}"),
            }
            assert!(
                Instant::now() < deadline,
                "Request object was not registered"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let (status, reply) = pending.join().unwrap().unwrap();
        assert_eq!(status, 1);
        assert!(reply.is_empty());
        assert!(hub.pop().is_none());
    }
    let caller = frontend.clone();
    let first = std::thread::spawn(move || open(&caller, FIRST));
    let request = await_request(&hub);
    assert!(!hub.close_if_idle());
    assert!(open(&frontend, FIRST).is_err());
    let caller = frontend.clone();
    let second = std::thread::spawn(move || open(&caller, SECOND));
    let other = await_request(&hub);
    assert!(
        connect()
            .call_method(
                Some(BUS_NAME),
                SECOND,
                Some("org.freedesktop.impl.portal.Request"),
                "Close",
                &()
            )
            .is_err()
    );
    assert!(!other.completion.finished());
    frontend
        .call_method(
            Some(BUS_NAME),
            SECOND,
            Some("org.freedesktop.impl.portal.Request"),
            "Close",
            &(),
        )
        .unwrap();
    assert_eq!(second.join().unwrap().unwrap().0, 1);
    assert!(!request.completion.finished());
    request.completion.finish(
        request
            .options
            .result(vec!["file:///folder01/file.txt".into()], 0, &[0, 1])
            .unwrap(),
    );
    let (status, mut results) = first.join().unwrap().unwrap();
    assert_eq!(status, 0);
    assert_choices(&mut results);
    assert_eq!(
        super::protocol::Filter::try_from(results.remove("current_filter").unwrap()).unwrap(),
        mixed_filter()
    );
    let caller = frontend.clone();
    let save = std::thread::spawn(move || call(&caller, FIRST, "SaveFile"));
    let request = await_request(&hub);
    assert!(request.options.save_name.is_some());
    let uri = "file:///folder01/file02.txt";
    request.completion.finish(
        request
            .options
            .result(vec![uri.into()], 0, &[0, 1])
            .unwrap(),
    );
    let (status, mut results) = save.join().unwrap().unwrap();
    assert_eq!(status, 0);
    assert_choices(&mut results);
    assert_eq!(
        super::protocol::Filter::try_from(results.remove("current_filter").unwrap()).unwrap(),
        mixed_filter()
    );
    assert_eq!(
        Vec::<String>::try_from(results.remove("uris").unwrap()).unwrap(),
        vec![uri]
    );
    assert!(!results.contains_key("writable"));
    let caller = frontend.clone();
    let batch = std::thread::spawn(move || call(&caller, FIRST, "SaveFiles"));
    let request = await_request(&hub);
    assert_eq!(request.options.save_names.as_ref().unwrap().len(), 2);
    assert!(request.options.directory && !request.options.multiple);
    let uris = vec![
        "file:///folder01/file02.txt".to_owned(),
        "file:///folder01/file01.txt".to_owned(),
    ];
    request
        .completion
        .finish(request.options.result(uris.clone(), 0, &[0, 1]).unwrap());
    let (status, mut results) = batch.join().unwrap().unwrap();
    assert_eq!(status, 0);
    assert_choices(&mut results);
    assert_eq!(
        Vec::<String>::try_from(results.remove("uris").unwrap()).unwrap(),
        uris
    );
    assert!(!results.contains_key("writable"));
    let caller = frontend.clone();
    let pending = std::thread::spawn(move || open(&caller, FIRST));
    let request = await_request(&hub);
    frontend
        .release_name("org.freedesktop.portal.Desktop")
        .unwrap();
    assert_eq!(pending.join().unwrap().unwrap().0, 1);
    assert!(request.completion.finished());
    assert!(hub.close_if_idle());
    drop(service);
    let restarted = Service::start(Arc::new(Hub::default()), &address).unwrap();
    drop(restarted);
}

#[test]
#[ignore = "requires private FAVNYR_TEST_BUS_ADDRESS and native FAVNYR_TEST_DIALOG_EXE"]
fn coordinator_survives_dialog_startup_failure_and_restarts() {
    use std::process::{Child, Command, Stdio};
    struct Process(Child);
    impl Drop for Process {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let address = std::env::var("FAVNYR_TEST_BUS_ADDRESS").expect("Use a private test bus");
    let executable =
        std::env::var_os("FAVNYR_TEST_DIALOG_EXE").expect("Supply the native test executable");
    let root = crate::test_support::TestFolder::new();
    let frontend = zbus::blocking::connection::Builder::address(address.as_str())
        .unwrap()
        .method_timeout(Duration::from_secs(15))
        .build()
        .unwrap();
    frontend
        .request_name("org.freedesktop.portal.Desktop")
        .unwrap();
    let bus = zbus::blocking::fdo::DBusProxy::new(&frontend).unwrap();
    for _ in 0..2 {
        let mut process = Process(
            Command::new(&executable)
                .arg("--portal-filechooser")
                .env("DBUS_SESSION_BUS_ADDRESS", &address)
                .env("XDG_CONFIG_HOME", root.0.join("config"))
                .env("XDG_DATA_HOME", root.0.join("data"))
                .env("XDG_CACHE_HOME", root.0.join("cache"))
                .env("XDG_RUNTIME_DIR", root.0.join("runtime"))
                .env_remove("DISPLAY")
                .env_remove("WAYLAND_DISPLAY")
                .env_remove("WAYLAND_SOCKET")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !bus.name_has_owner(BUS_NAME.try_into().unwrap()).unwrap() {
            assert!(
                process.0.try_wait().unwrap().is_none(),
                "Coordinator exited during startup"
            );
            assert!(
                Instant::now() < deadline,
                "Coordinator did not acquire its name"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        for method in ["OpenFile", "SaveFile", "SaveFiles"] {
            // The coordinator needs no display. Its dialog fails cleanly without one.
            let (status, reply) = call(
                &frontend,
                "/org/freedesktop/portal/desktop/request/1_1/startup",
                method,
            )
            .unwrap();
            assert_eq!(status, 2);
            assert!(reply.is_empty());
            assert!(process.0.try_wait().unwrap().is_none());
        }
        drop(process);
        let deadline = Instant::now() + Duration::from_secs(3);
        while bus.name_has_owner(BUS_NAME.try_into().unwrap()).unwrap() {
            assert!(
                Instant::now() < deadline,
                "Coordinator name was not released"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
#[ignore = "requires a private bus configured by the activation test runner"]
fn private_bus_activates_coordinator_again_after_idle_exit() {
    assert_eq!(std::env::var("FAVNYR_TEST_ACTIVATION").as_deref(), Ok("1"));
    let address = std::env::var("FAVNYR_TEST_BUS_ADDRESS").expect("Use a private test bus");
    let frontend = zbus::blocking::connection::Builder::address(address.as_str())
        .unwrap()
        .method_timeout(Duration::from_secs(15))
        .build()
        .unwrap();
    frontend
        .request_name("org.freedesktop.portal.Desktop")
        .unwrap();
    let bus = zbus::blocking::fdo::DBusProxy::new(&frontend).unwrap();
    let mut previous_owner = None;
    for _ in 0..2 {
        assert!(!bus.name_has_owner(BUS_NAME.try_into().unwrap()).unwrap());
        for method in ["OpenFile", "SaveFile", "SaveFiles"] {
            // Sending the method, rather than spawning a process, activates the service.
            // The isolated runner supplies no display, so each dialog returns an error.
            let (status, reply) = call(
                &frontend,
                "/org/freedesktop/portal/desktop/request/1_1/activation",
                method,
            )
            .unwrap();
            assert_eq!(status, 2);
            assert!(reply.is_empty());
        }
        let owner = bus.get_name_owner(BUS_NAME.try_into().unwrap()).unwrap();
        assert_ne!(previous_owner.as_ref(), Some(&owner));
        previous_owner = Some(owner);
        let deadline = Instant::now() + Duration::from_secs(40);
        while bus.name_has_owner(BUS_NAME.try_into().unwrap()).unwrap() {
            assert!(
                Instant::now() < deadline,
                "Coordinator did not exit when idle"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

#[test]
#[ignore = "requires the activation runner with a real portal frontend"]
fn real_frontend_routes_public_requests() {
    assert_eq!(std::env::var("FAVNYR_TEST_FRONTEND").as_deref(), Ok("1"));
    let manual = std::env::var("FAVNYR_TEST_MANUAL").as_deref() == Ok("1");
    // The runner removes fixtures even if the test is interrupted or times out.
    let folder = std::path::PathBuf::from(
        std::env::var_os("FAVNYR_TEST_ROOT").expect("Use the isolated test runner"),
    )
    .join("files");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("file01.txt"), b"fixture").unwrap();
    let address = std::env::var("FAVNYR_TEST_BUS_ADDRESS").expect("Use a private test bus");
    let client = zbus::blocking::connection::Builder::address(address.as_str())
        .unwrap()
        .method_timeout(Duration::from_secs(15))
        .build()
        .unwrap();
    let bus = zbus::blocking::fdo::DBusProxy::new(&client).unwrap();
    bus.start_service_by_name("org.freedesktop.portal.Desktop".try_into().unwrap(), 0)
        .unwrap();
    let sender = client.unique_name().unwrap().as_str()[1..].replace('.', "_");
    for (index, method) in ["OpenFile", "SaveFile", "SaveFiles", "OpenFile"]
        .into_iter()
        .enumerate()
    {
        if index == 3 && !manual {
            break;
        }
        let token = format!("picker_{index}");
        let path = format!("/org/freedesktop/portal/desktop/request/{sender}/{token}");
        let request = zbus::blocking::Proxy::new(
            &client,
            "org.freedesktop.portal.Desktop",
            path.as_str(),
            "org.freedesktop.portal.Request",
        )
        .unwrap();
        // Subscribe before calling: an error response may arrive before the method reply.
        let mut responses = request.receive_signal("Response").unwrap();
        let mut options = Options::from([(
            "handle_token".into(),
            Value::from(token).try_to_owned().unwrap(),
        )]);
        let mut directory = folder.as_os_str().as_bytes().to_vec();
        directory.push(0);
        options.insert(
            "current_folder".into(),
            Value::from(directory).try_to_owned().unwrap(),
        );
        if method == "SaveFile" {
            options.insert(
                "current_name".into(),
                Value::from("file02.txt").try_to_owned().unwrap(),
            );
        }
        if method == "SaveFiles" {
            options.insert(
                "files".into(),
                Value::from(vec![b"file03.txt\0".to_vec()])
                    .try_to_owned()
                    .unwrap(),
            );
        }
        let handle: OwnedObjectPath = client
            .call_method(
                Some("org.freedesktop.portal.Desktop"),
                OBJECT_PATH,
                Some("org.freedesktop.portal.FileChooser"),
                method,
                &("", "Picker test", options),
            )
            .unwrap()
            .body()
            .deserialize()
            .unwrap();
        assert_eq!(handle.as_str(), path);
        if manual {
            eprintln!(
                "Step {} of 4: {}",
                index + 1,
                match index {
                    0 => "Select file01.txt and open it.",
                    1 => "Keep file02.txt and confirm saving in the current folder.",
                    2 => "Confirm the current folder for the batch destination.",
                    _ => "Cancel this last dialog.",
                }
            );
        }
        let response = responses.next().expect("Missing portal response");
        let (status, mut results): Reply = response.body().deserialize().unwrap();
        assert_eq!(
            status,
            if !manual {
                2
            } else if index == 3 {
                1
            } else {
                0
            }
        );
        if manual && index < 3 {
            let uris = Vec::<String>::try_from(results.remove("uris").unwrap()).unwrap();
            let expected = folder.join(format!("file{:02}.txt", index + 1));
            assert_eq!(
                uris,
                vec![crate::file_uri::encode_file_uri(
                    expected.as_os_str().as_bytes()
                )]
            );
        }
        // The frontend can add result fields even when the backend returned none.
        if let Some(uris) = results.remove("uris") {
            assert!(Vec::<String>::try_from(uris).unwrap().is_empty());
        }
        assert!(bus.name_has_owner(BUS_NAME.try_into().unwrap()).unwrap());
    }
    assert_eq!(
        std::fs::read(folder.join("file01.txt")).unwrap(),
        b"fixture"
    );
    assert!(!folder.join("file02.txt").exists());
    assert!(!folder.join("file03.txt").exists());
    // Public clients must still be rejected when bypassing the real frontend.
    assert!(
        call(
            &client,
            "/org/freedesktop/portal/desktop/request/1_1/denied",
            "OpenFile"
        )
        .is_err()
    );
}

#[test]
fn batch_options_require_bounded_nul_terminated_filename_components() {
    fn options(files: Vec<Vec<u8>>) -> Options {
        Options::from([("files".into(), Value::from(files).try_to_owned().unwrap())])
    }
    for files in [
        vec![],
        vec![b"\0".to_vec()],
        vec![b"../file01\0".to_vec()],
        vec![b"/file01\0".to_vec()],
        vec![b"file01".to_vec()],
        vec![b"a\0b\0".to_vec()],
        vec![b"a\0".to_vec(); 1025],
    ] {
        assert!(ChooserOptions::parse_many(String::new(), "", options(files)).is_err());
    }
    assert!(ChooserOptions::parse_many(String::new(), "", Options::new()).is_err());
    let parsed =
        ChooserOptions::parse_many(String::new(), "", options(vec![b"file\xff\0".to_vec()]))
            .unwrap();
    assert!(parsed.directory && !parsed.multiple);
    assert_eq!(
        parsed.save_names.unwrap()[0],
        OsString::from_vec(b"file\xff".to_vec())
    );
}

#[test]
fn save_options_preserve_native_names_and_reject_path_traversal() {
    use std::os::unix::ffi::OsStrExt;
    let options = Options::from([
        (
            "current_file".into(),
            zbus::zvariant::Value::from(b"/folder01/file\xff.txt\0".to_vec())
                .try_to_owned()
                .unwrap(),
        ),
        (
            "current_name".into(),
            zbus::zvariant::Value::from("ignored.txt")
                .try_to_owned()
                .unwrap(),
        ),
    ]);
    let parsed = ChooserOptions::parse_save(String::new(), "", options).unwrap();
    assert_eq!(
        parsed.folder.unwrap(),
        std::path::PathBuf::from("/folder01")
    );
    assert_eq!(parsed.save_name.unwrap().as_bytes(), b"file\xff.txt");
    for name in ["../file01", "folder01/file01", "file\0.txt"] {
        let options = Options::from([(
            "current_name".into(),
            zbus::zvariant::Value::from(name).try_to_owned().unwrap(),
        )]);
        assert!(ChooserOptions::parse_save(String::new(), "", options).is_err());
    }
}
