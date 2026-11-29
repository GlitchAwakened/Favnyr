//! On-demand backend. Only the portal frontend may submit dialogs.

use std::collections::{HashMap, VecDeque};
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use zbus::{fdo, message::Header, object_server::ObjectServer, zvariant::OwnedObjectPath};

use super::protocol::{ChooserOptions, Completion, Options};

pub(super) const BUS_NAME: &str = "org.freedesktop.impl.portal.desktop.favnyr";
pub(super) const OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
const FRONTEND: &str = "org.freedesktop.portal.Desktop";

pub(super) struct Request {
    pub(super) options: ChooserOptions,
    pub(super) payload: Vec<u8>,
    pub(super) completion: Completion,
    sender: String,
}

impl Request {
    pub(super) fn local(options: ChooserOptions) -> Arc<Self> {
        Arc::new(Self {
            options,
            payload: Vec::new(),
            completion: Completion::default(),
            sender: String::new(),
        })
    }

    #[cfg(test)]
    pub(super) fn for_test(options: ChooserOptions) -> Arc<Self> {
        Self::local(options)
    }
}

struct State {
    live: HashMap<String, Arc<Request>>,
    queue: VecDeque<Arc<Request>>,
    last_activity: Instant,
    closing: bool,
}

/// The first queued request still waiting for an answer, dropping those a
/// Close or a shutdown has already answered.
fn take(state: &mut State) -> Option<Arc<Request>> {
    while let Some(request) = state.queue.pop_front() {
        if !request.completion.finished() {
            return Some(request);
        }
    }
    None
}

pub(super) struct Hub {
    state: Mutex<State>,
    /// Signalled whenever the queue or the closing flag changes, so the loop
    /// that shows dialogs answers at once instead of asking repeatedly.
    ready: Condvar,
}

impl Default for Hub {
    fn default() -> Self {
        Self {
            state: Mutex::new(State {
                live: HashMap::new(),
                queue: VecDeque::new(),
                last_activity: Instant::now(),
                closing: false,
            }),
            ready: Condvar::new(),
        }
    }
}

impl Hub {
    pub(super) fn for_dialog(request: Arc<Request>) -> Self {
        let hub = Self::default();
        hub.reserve("dialog", request.clone())
            .expect("A new dialog hub is empty");
        hub.publish("dialog", &request);
        hub
    }

    fn reserve(&self, handle: &str, request: Arc<Request>) -> fdo::Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.closing || state.live.len() >= 16 {
            return Err(fdo::Error::LimitsExceeded(
                "File chooser is unavailable or busy".into(),
            ));
        }
        if state.live.contains_key(handle) {
            return Err(fdo::Error::InvalidArgs(
                "Request handle is already in use".into(),
            ));
        }
        state.live.insert(handle.to_owned(), request);
        state.last_activity = Instant::now();
        Ok(())
    }

    fn remove(&self, handle: &str) {
        let mut state = self.state.lock().unwrap();
        state.live.remove(handle);
        state.queue.retain(|request| !request.completion.finished());
        state.last_activity = Instant::now();
    }

    pub(super) fn pop(&self) -> Option<Arc<Request>> {
        take(&mut self.state.lock().unwrap())
    }

    /// The next dialog to show, waiting up to `timeout` for one to arrive.
    ///
    /// The queue is read and the wait entered without ever letting the lock
    /// go, so a request published in between cannot be missed and wait out
    /// the whole timeout before anyone looks at it.
    pub(super) fn next(&self, timeout: Duration) -> Option<Arc<Request>> {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().unwrap();
        loop {
            if let Some(request) = take(&mut state) {
                return Some(request);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if state.closing || left.is_zero() {
                return None;
            }
            state = self.ready.wait_timeout(state, left).unwrap().0;
        }
    }

    /// Registration can yield while Close or shutdown completes the request.
    fn publish(&self, handle: &str, request: &Arc<Request>) {
        let mut state = self.state.lock().unwrap();
        if !state.closing
            && !request.completion.finished()
            && state
                .live
                .get(handle)
                .is_some_and(|live| Arc::ptr_eq(live, request))
        {
            state.queue.push_back(request.clone());
            self.ready.notify_all();
        }
    }

    /// Has nothing been asked of this process for long enough to consider
    /// leaving? Decided apart from the closing itself, so the bus name can be
    /// given up before anything is declared final.
    pub(super) fn idle_for(&self, timeout: Duration) -> bool {
        let state = self.state.lock().unwrap();
        state.live.is_empty() && state.last_activity.elapsed() >= timeout
    }

    /// Closes the hub unless a request arrived in the meantime. `true` when
    /// it is closed and the process may leave.
    pub(super) fn close_if_idle(&self) -> bool {
        let mut state = self.state.lock().unwrap();
        if state.live.is_empty() {
            state.closing = true;
            self.ready.notify_all();
        }
        state.closing
    }

    pub(super) fn shutdown(&self) {
        let mut state = self.state.lock().unwrap();
        state.closing = true;
        for request in state.live.values() {
            request.completion.cancel();
        }
        self.ready.notify_all();
    }

    fn requests(&self) -> Vec<Arc<Request>> {
        self.state.lock().unwrap().live.values().cloned().collect()
    }
}

struct RequestHandle(Arc<Request>);

#[zbus::interface(name = "org.freedesktop.impl.portal.Request")]
impl RequestHandle {
    fn close(&self, #[zbus(header)] header: Header<'_>) -> fdo::Result<()> {
        if header.sender().map(|sender| sender.as_str()) != Some(self.0.sender.as_str()) {
            return Err(fdo::Error::AccessDenied(
                "Only the requesting portal may close this dialog".into(),
            ));
        }
        self.0.completion.cancel();
        Ok(())
    }
}

struct Backend(Arc<Hub>);

// The wire signature and injected D-Bus context fix this method's arity.
#[allow(clippy::too_many_arguments)]
impl Backend {
    async fn submit(
        &self,
        method: super::wire::Method,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        title: String,
        options: Options,
        header: Header<'_>,
        connection: &zbus::Connection,
        server: &ObjectServer,
    ) -> fdo::Result<(u32, Options)> {
        let sender = header
            .sender()
            .ok_or_else(|| fdo::Error::AccessDenied("Missing sender".into()))?
            .to_string();
        let proxy = fdo::DBusProxy::new(connection).await?;
        let owner = proxy.get_name_owner(FRONTEND.try_into().unwrap()).await?;
        if owner.as_str() != sender {
            return Err(fdo::Error::AccessDenied(
                "Only the portal frontend may open a dialog".into(),
            ));
        }
        if app_id.len() > 1024
            || handle.as_str().len() > 1024
            || !handle
                .as_str()
                .starts_with("/org/freedesktop/portal/desktop/request/")
        {
            return Err(fdo::Error::InvalidArgs("Invalid request identity".into()));
        }
        let payload = super::wire::encode_request(method, &title, &parent_window, &options)
            .map_err(|error| fdo::Error::InvalidArgs(error.to_string()))?;
        let request = Arc::new(Request {
            options: method.parse(title, &parent_window, options)?,
            payload,
            completion: Completion::default(),
            sender,
        });
        self.0.reserve(handle.as_str(), request.clone())?;
        match server
            .at(handle.clone(), RequestHandle(request.clone()))
            .await
        {
            Ok(true) => {}
            result => {
                self.0.remove(handle.as_str());
                return Err(fdo::Error::Failed(format!(
                    "Cannot register request: {result:?}"
                )));
            }
        }
        self.0.publish(handle.as_str(), &request);
        let reply = request.completion.wait().await;
        let removed = server.remove::<RequestHandle, _>(handle.clone()).await;
        self.0.remove(handle.as_str());
        if let Err(error) = removed {
            eprintln!("FileChooser request cleanup failed: {error}");
        }
        Ok(reply)
    }
}

#[allow(clippy::too_many_arguments)]
#[zbus::interface(name = "org.freedesktop.impl.portal.FileChooser")]
impl Backend {
    #[zbus(out_args("response", "results"))]
    async fn open_file(
        &self,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        title: String,
        options: Options,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> fdo::Result<(u32, Options)> {
        self.submit(
            super::wire::Method::Open,
            handle,
            app_id,
            parent_window,
            title,
            options,
            header,
            connection,
            server,
        )
        .await
    }

    #[zbus(out_args("response", "results"))]
    async fn save_file(
        &self,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        title: String,
        options: Options,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> fdo::Result<(u32, Options)> {
        self.submit(
            super::wire::Method::Save,
            handle,
            app_id,
            parent_window,
            title,
            options,
            header,
            connection,
            server,
        )
        .await
    }

    #[zbus(out_args("response", "results"))]
    async fn save_files(
        &self,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        title: String,
        options: Options,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> fdo::Result<(u32, Options)> {
        self.submit(
            super::wire::Method::Many,
            handle,
            app_id,
            parent_window,
            title,
            options,
            header,
            connection,
            server,
        )
        .await
    }
}

pub(super) struct Service {
    connection: zbus::blocking::Connection,
    stopping: Arc<AtomicBool>,
    watcher: Option<std::thread::JoinHandle<()>>,
}

impl Service {
    pub(super) fn start(hub: Arc<Hub>, address: &str) -> anyhow::Result<Self> {
        let connection = zbus::blocking::connection::Builder::address(address)?
            .method_timeout(Duration::from_secs(2))
            .serve_at(OBJECT_PATH, Backend(hub.clone()))?
            .name(BUS_NAME)?
            .build()?;
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = stopping.clone();
        let bus = connection.clone();
        let watcher = std::thread::Builder::new()
            .name("portal-owner".into())
            .spawn(move || {
                let Ok(proxy) = zbus::blocking::fdo::DBusProxy::new(&bus) else {
                    hub.shutdown();
                    return;
                };
                while !stop.load(Ordering::Relaxed) {
                    // Snapshot before the query: its answer must not cancel a
                    // request authenticated against a newer frontend owner.
                    let requests = hub.requests();
                    let owner = proxy.get_name_owner(FRONTEND.try_into().unwrap()).ok();
                    for request in requests {
                        if owner.as_ref().map(|name| name.as_str()) != Some(request.sender.as_str())
                        {
                            request.completion.cancel();
                        }
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
            })?;
        Ok(Self {
            connection,
            stopping,
            watcher: Some(watcher),
        })
    }

    /// Gives the bus name up, so that no further call can reach this process.
    /// Whatever arrived before it went is still held by the hub and served
    /// here; D-Bus starts a new backend for anything that comes after.
    pub(super) fn release(&self) -> zbus::Result<bool> {
        self.connection.release_name(BUS_NAME)
    }

    /// Takes the name back, for a request that slipped in while it was being
    /// given up.
    pub(super) fn reacquire(&self) -> zbus::Result<()> {
        self.connection.request_name(BUS_NAME).map(|_| ())
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Relaxed);
        if let Some(watcher) = self.watcher.take() {
            let _ = watcher.join();
        }
        let _ = self.connection.release_name(BUS_NAME);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::object_server::Interface;

    #[test]
    fn cancellation_during_registration_and_before_display_never_reaches_the_ui() {
        let hub = Hub::default();
        let request =
            || Request::for_test(ChooserOptions::parse(String::new(), "", Options::new()).unwrap());
        let early = request();
        hub.reserve("first", early.clone()).unwrap();
        early.completion.cancel();
        hub.publish("first", &early);
        assert!(hub.state.lock().unwrap().queue.is_empty());
        hub.remove("first");

        let queued = request();
        hub.reserve("first", queued.clone()).unwrap();
        // A stale publication cannot attach itself to a reused request handle.
        hub.publish("first", &early);
        assert!(hub.state.lock().unwrap().queue.is_empty());
        hub.publish("first", &queued);
        queued.completion.cancel();
        assert!(hub.pop().is_none());
        hub.remove("first");

        let pending = request();
        hub.reserve("second", pending.clone()).unwrap();
        hub.shutdown();
        hub.publish("second", &pending);
        assert!(pending.completion.finished());
        assert!(hub.state.lock().unwrap().queue.is_empty());
        assert!(hub.reserve("third", request()).is_err());
    }

    #[test]
    fn introspection_preserves_the_portal_wire_contract() {
        let backend = Backend(Arc::new(Hub::default()));
        let mut xml = String::new();
        backend.introspect_to_writer(&mut xml, 0);
        for method in ["OpenFile", "SaveFile", "SaveFiles"] {
            let section = xml
                .split(&format!("<method name=\"{method}\">"))
                .nth(1)
                .unwrap()
                .split("</method>")
                .next()
                .unwrap();
            assert_eq!(section.matches("direction=\"in\"").count(), 5, "{xml}");
            assert_eq!(section.matches("direction=\"out\"").count(), 2, "{xml}");
            for (name, signature) in [
                ("handle", "o"),
                ("options", "a{sv}"),
                ("response", "u"),
                ("results", "a{sv}"),
            ] {
                assert!(
                    section
                        .lines()
                        .any(|line| line.contains(&format!("name=\"{name}\""))
                            && line.contains(&format!("type=\"{signature}\""))),
                    "{xml}"
                );
            }
        }
    }
}
