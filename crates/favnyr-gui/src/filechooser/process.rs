//! One private socket and one short-lived process per visible dialog.

use super::{
    protocol::Reply,
    service::{Hub, Request},
    wire,
};
use anyhow::{Result, bail, ensure};
use std::{
    io::Read,
    net::Shutdown,
    os::{fd::OwnedFd, unix::net::UnixStream},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

struct Dialog {
    child: Child,
    socket: UnixStream,
    io: Option<JoinHandle<()>>,
}

impl Drop for Dialog {
    fn drop(&mut self) {
        // EOF asks the dialog to cancel, including when the coordinator exits.
        let _ = self.socket.shutdown(Shutdown::Write);
        let deadline = Instant::now() + Duration::from_millis(500);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                _ if Instant::now() >= deadline => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break;
                }
                _ => thread::sleep(Duration::from_millis(10)),
            }
        }
        // Keep the read half alive during graceful exit so the final reply can
        // still be drained; then unblock the reader even after forced exit.
        let _ = self.socket.shutdown(Shutdown::Both);
        if let Some(io) = self.io.take() {
            let _ = io.join();
        }
    }
}

enum Event {
    Ready,
    Finished(Result<Reply>),
}

pub(super) fn exchange(
    request: &Arc<Request>,
    mut command: Command,
    on_ready: impl FnOnce(),
) -> Result<Option<Reply>> {
    if request.completion.finished() {
        return Ok(None);
    }
    let (socket, peer) = UnixStream::pair()?;
    let child = command
        .stdin(Stdio::from(OwnedFd::from(peer.try_clone()?)))
        .stdout(Stdio::from(OwnedFd::from(peer)))
        .stderr(Stdio::inherit())
        .spawn()?;
    // Command retains its stdio handles after spawn; only the child should own
    // this endpoint so its exit is observable as EOF on the private socket.
    drop(command);
    let mut dialog = Dialog {
        child,
        socket,
        io: None,
    };
    let mut stream = dialog.socket.try_clone()?;
    let payload = request.payload.clone();
    let (send, events) = mpsc::sync_channel(2);
    dialog.io = Some(
        thread::Builder::new()
            .name("picker-channel".into())
            .spawn(move || {
                let reply = (|| -> Result<Reply> {
                    wire::write_frame(&mut stream, &payload)?;
                    let first = wire::read_frame(&mut stream)?;
                    if first != [1] {
                        let reply = wire::decode_reply(&first)?;
                        ensure!(
                            reply.0 != 0,
                            "Dialog succeeded before startup acknowledgement"
                        );
                        return Ok(reply);
                    }
                    let _ = send.send(Event::Ready);
                    wire::decode_reply(&wire::read_frame(&mut stream)?)
                })();
                let _ = send.send(Event::Finished(reply));
            })?,
    );
    let started = Instant::now();
    let mut ready = false;
    let mut on_ready = Some(on_ready);
    let mut exited = None::<Instant>;
    loop {
        if request.completion.finished() {
            return Ok(None);
        }
        match events.recv_timeout(Duration::from_millis(30)) {
            Ok(Event::Ready) => {
                ready = true;
                if let Some(callback) = on_ready.take() {
                    callback();
                }
            }
            Ok(Event::Finished(reply)) => return reply.map(Some),
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("Dialog channel stopped"),
            Err(mpsc::RecvTimeoutError::Timeout) => (),
        }
        ensure!(
            ready || started.elapsed() < Duration::from_secs(10),
            "Dialog startup timed out"
        );
        if dialog.child.try_wait()?.is_some() {
            // Allow the reader to deliver bytes already buffered before exit.
            ensure!(
                exited.get_or_insert_with(Instant::now).elapsed() < Duration::from_secs(1),
                "Dialog exited without a reply"
            );
        }
    }
}

/// Shows one dialog and answers its request, whatever becomes of the process
/// that draws it.
fn serve(executable: &Path, request: &Arc<Request>) {
    let mut command = Command::new(executable);
    command.arg("--portal-filechooser-dialog");
    match exchange(request, command, || {}) {
        Ok(Some(reply)) => request.completion.finish(reply),
        Ok(None) => (),
        Err(error) => {
            eprintln!("FileChooser dialog process failed: {error}");
            request.completion.finish((2, Default::default()));
        }
    }
}

/// Shows the dialogs asked for, each on its own thread and in its own
/// process, so an application never waits on a dialog another one opened.
pub(super) fn run(hub: &Arc<Hub>, service: &super::service::Service) -> Result<()> {
    let executable = std::env::current_exe()?;
    let mut dialogs: Vec<JoinHandle<()>> = Vec::new();
    loop {
        while let Some(request) = hub.next(Duration::from_secs(1)) {
            let executable = executable.clone();
            dialogs.push(
                thread::Builder::new()
                    .name("picker-dialog".into())
                    .spawn(move || serve(&executable, &request))?,
            );
        }
        dialogs.retain(|dialog| !dialog.is_finished());
        if !dialogs.is_empty() || !hub.idle_for(Duration::from_secs(30)) {
            continue;
        }
        // The name goes before the decision: once it is given up nothing new
        // can arrive, so what the hub still holds is everything there is.
        let released = service.release();
        if hub.close_if_idle() {
            return Ok(());
        }
        if released.is_ok()
            && let Err(error) = service.reacquire()
        {
            // Another backend took the name over. This one answers what it
            // already holds and leaves at the next idle turn.
            eprintln!("FileChooser backend could not take its bus name back: {error}");
        }
    }
}

pub(super) fn run_dialog() -> Result<()> {
    let payload = wire::read_frame(std::io::stdin().lock())?;
    let request = Request::local(wire::decode_request(&payload)?);
    drop(payload);
    let hub = Arc::new(Hub::for_dialog(request.clone()));
    let cancelled = request.clone();
    // The coordinator keeps its socket open until completion or cancellation.
    thread::Builder::new()
        .name("picker-cancel".into())
        .spawn(move || {
            let _ = std::io::stdin().read_exact(&mut [0u8]);
            cancelled.completion.cancel();
            // This read-only helper must not outlive a lost coordinator even
            // if its GUI thread is stuck inside a native display call.
            thread::sleep(Duration::from_secs(2));
            std::process::exit(0);
        })?;
    if request.completion.finished() {
        return Ok(());
    }
    let result = super::ui::run(hub, request.clone());
    if let Err(error) = result {
        eprintln!("FileChooser dialog failed: {error}");
        request.completion.finish((2, Default::default()));
    }
    let reply = request
        .completion
        .take_reply()
        .unwrap_or((2, Default::default()));
    wire::write_frame(std::io::stdout().lock(), &wire::encode_reply(&reply)?)
}

#[cfg(test)]
mod tests {
    use super::super::protocol::{ChooserOptions, Options};
    use super::*;

    fn request() -> Arc<Request> {
        let mut request =
            Request::local(ChooserOptions::parse(String::new(), "", Options::new()).unwrap());
        Arc::get_mut(&mut request).unwrap().payload =
            wire::encode_request(wire::Method::Open, "", "", &Options::new()).unwrap();
        request
    }

    #[test]
    fn completed_reply_is_not_lost_when_the_child_exits_immediately() {
        let mut output = Vec::new();
        wire::write_frame(&mut output, &[1]).unwrap();
        wire::write_frame(
            &mut output,
            &wire::encode_reply(&(1, Options::new())).unwrap(),
        )
        .unwrap();
        let escaped = output
            .iter()
            .map(|byte| format!("\\{:03o}", byte))
            .collect::<String>();
        let request = request();
        let count = (4 + request.payload.len()).to_string();
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "dd bs=1 count=\"$2\" of=/dev/null 2>/dev/null && printf '%b' \"$1\"",
            "dialog-fixture",
            &escaped,
            &count,
        ]);
        let mut ready = false;
        let reply = exchange(&request, command, || ready = true)
            .unwrap()
            .unwrap();
        assert!(ready);
        assert_eq!(reply.0, 1);
        assert!(reply.1.is_empty());
    }

    #[test]
    fn process_failure_and_cancellation_are_bounded() {
        let mut exit = Command::new("sh");
        exit.args(["-c", "exit 1"]);
        assert!(exchange(&request(), exit, || {}).is_err());
        let pending = request();
        let cancel = pending.clone();
        let thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            cancel.completion.cancel();
        });
        let mut blocked = Command::new("sh");
        blocked.args(["-c", "exec sleep 60"]);
        let started = Instant::now();
        assert!(exchange(&pending, blocked, || {}).unwrap().is_none());
        thread.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(3));
        // Cancellation before startup must not even attempt this executable.
        assert!(
            exchange(&pending, Command::new("/nonexistent-dialog-test"), || {})
                .unwrap()
                .is_none()
        );
    }
}
