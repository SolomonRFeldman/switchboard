//! The restart in place itself (src/mux/upgrade.rs): the old server exec'ing
//! the new build in its own process with every descriptor it hands over left
//! open, or, on Windows, starting it with every handle inherited and ending;
//! and the new build taking them up.

use std::sync::atomic::Ordering;

use switchboard_sys::handles::{self, Numbered};
use switchboard_sys::net::UnixStream;

use super::*;
use crate::mux::pane::{Pane, PaneAdopt};
use crate::mux::pty;
use crate::mux::server::{Held, Hold, Loop, PaneSlot};
use crate::settings::{self, Key};

/// Reads the handover and closes every descriptor the build before left
/// open but didn't hand over, before this build opens any of its own: a
/// build from before `pty::close_on_exec_all_but` carried over whatever a
/// library opened without close-on-exec, which nothing here knows or
/// closes.
pub fn take_up(file: &Path) -> Result<Handover> {
    let handover = read_file(file)?;
    pty::close_all_but(&handover.fds());
    Ok(handover)
}

/// Replaces this process with `binary`, as `switchboard server --handover
/// <file>`; returns only if that fails, with why.
#[cfg(unix)]
fn exec(binary: &Path, file: &Path) -> io::Error {
    use std::ffi::CString;
    use switchboard_sys::ffi::OsStrExt;
    let cstr =
        |bytes: &[u8]| CString::new(bytes).map_err(|_| io::Error::other("a path with a NUL"));
    let path = match cstr(binary.as_os_str().as_bytes()) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let file = match cstr(file.as_os_str().as_bytes()) {
        Ok(f) => f,
        Err(e) => return e,
    };
    // Named `switchboard`, whatever the file is called, so it runs the
    // server rather than a command a link's name would choose.
    let args = [
        c"switchboard".to_owned(),
        c"server".to_owned(),
        c"--handover".to_owned(),
        file,
    ];
    let mut argv: Vec<*const libc::c_char> = args.iter().map(|a| a.as_ptr()).collect();
    argv.push(std::ptr::null());
    // SAFETY: signals blocked in this thread would stay blocked in the new
    // program, so none are; execv reads the NUL-terminated strings and the
    // NULL-terminated list, which outlive the call.
    unsafe {
        let mut none: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut none);
        libc::pthread_sigmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
        libc::execv(path.as_ptr(), argv.as_ptr());
    }
    io::Error::last_os_error()
}

/// How long the new build has to read the handover. As `CHECK_WAIT`, it only
/// stops one that hangs.
#[cfg(windows)]
const START_WAIT: Duration = Duration::from_secs(30);

/// Starts `binary` as `switchboard server --handover <file>`, holding every
/// handle that may be inherited, and ends this process once it has read the
/// file; returns only if it didn't, the build ended, with why. Nothing here
/// is let go of first: a pane dropped would hang its program up.
#[cfg(windows)]
fn exec(binary: &Path, file: &Path) -> io::Error {
    let mut command = Command::new(binary);
    command
        .args(["server", "--handover"])
        .arg(file)
        .stdin(Stdio::null());
    // Its output goes on to this server's log.
    let mut child = match switchboard_sys::process::detach(&mut command).spawn() {
        Ok(child) => child,
        Err(e) => return e,
    };
    let deadline = Instant::now() + START_WAIT;
    loop {
        let ended = child.try_wait();
        if let Ok(Some(status)) = ended {
            return io::Error::other(format!("it ended as it started, {status}"));
        }
        if !file.exists() {
            std::process::exit(0);
        }
        if ended.is_err() || Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return io::Error::other("it didn't take over");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Runs whatever has come in and draws, as the server's loop does.
fn drain(server: &mut Server, lp: &mut Loop<'_>) {
    while let Ok(event) = lp.pane_rx.try_recv() {
        server.pane_event(event);
    }
    while let Ok(event) = lp.rx.try_recv() {
        server.handle(event);
    }
    server.draw_dirty();
}

/// The server's loop, for up to `SETTLE`, until every pane is paused and
/// the commands under way answered: a pane started meanwhile is paused
/// too, and a terminal attached meanwhile stops reading (`paused` holds
/// those told).
async fn settle(
    server: &mut Server,
    lp: &mut Loop<'_>,
    paused: &mut std::collections::HashSet<ClientId>,
) -> bool {
    let deadline = Instant::now() + SETTLE;
    loop {
        drain(server, lp);
        for slot in server.panes.values() {
            slot.pane.pause();
        }
        for (id, c) in &server.clients {
            if paused.insert(*id) {
                let _ = c.hold.send(Hold::Pause);
            }
        }
        let parked = server.panes.values().all(|s| s.pane.parked());
        let answered = lp.busy.load(Ordering::SeqCst) == 0;
        if (parked && answered) || Instant::now() >= deadline {
            drain(server, lp);
            return parked;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// The connection that asked, handed back by its task to be answered by
/// the new build.
async fn take_asker(asker: oneshot::Sender<Answer>) -> Option<UnixStream> {
    let (tx, rx) = oneshot::channel();
    asker.send(Answer::Keep(tx)).ok()?;
    let stream = tokio::time::timeout(ASKER_WAIT, rx).await.ok()?.ok()?;
    stream.into_std().ok()
}

/// The handover, from the server's loop once an upgrade is due: everything
/// paused and answered, the handover file written, every descriptor it
/// names left open across the exec, and the new build exec'd in this
/// process's place. Returns only when that couldn't be done, with
/// everything going on as before.
pub(in crate::mux) async fn hand_over(server: &mut Server, lp: &mut Loop<'_>) {
    let upgrade = server.parts.try_get_mut::<Upgrade>();
    let Some(pending) = upgrade.and_then(|u| u.pending.take()) else {
        return;
    };
    let binary = pending.on.clone();
    let pending_note = pending.note.clone();
    server.part_mut::<Upgrade>().handing = true;
    let client = pending.client;
    let say_too = pending.say_too;
    let asker = match pending.asker {
        Some(asker) => take_asker(asker).await,
        None => None,
    };
    let Some(listener) = lp.acceptor.stop().await else {
        server.part_mut::<Upgrade>().handing = false;
        lp.acceptor.restart(None);
        fail(
            server,
            asker,
            client,
            say_too,
            "its socket couldn't be handed over".into(),
        )
        .await;
        return;
    };
    // The terminals' keys wait in their sockets from here on.
    let mut paused = std::collections::HashSet::new();
    let parked = settle(server, lp, &mut paused).await;
    let why_not = if server.quit {
        Some("the server is ending".to_string())
    } else if server.sessions.is_empty() {
        Some("no tabs are left to keep".to_string())
    } else if !parked {
        Some("a pane's terminal didn't stop in time".to_string())
    } else {
        None
    };
    if let Some(why) = why_not {
        resume(server, lp, listener, Vec::new());
        fail(server, asker, client, say_too, why).await;
        return;
    }
    crate::mux::persist::finish_writing(server);
    let held = take_clients(server).await;

    let file = paths::state_dir().join(FILE);
    let mut panes = Vec::new();
    for slot in server.panes.values_mut() {
        panes.push(slot.pane.hand_over());
    }
    let given_links = server.part_mut::<crate::views::Views>().given.records();
    let mut handover = Handover {
        history: Vec::new(),
        version: VERSION,
        from: crate::update::version_line(),
        from_commit: crate::mux::behind::built_from().unwrap_or_default(),
        note: pending_note,
        say_too,
        listener: listener.number(),
        lock: crate::mux::socket::lock_fd(),
        layout: crate::mux::persist::layout_now(server),
        panes,
        asker: asker.as_ref().map(Numbered::number),
        client: client.map(|c| c.0),
        cell: server.terminal.cell,
        agents: server.agents.records(),
        agent_dirs: server.agents.said_dirs(),
        next_pane: server.next_pane,
        next_tab: server.next_tab,
        images: Vec::new(),
        asked_cell: server.terminal.asked_cell,
        given: given_links
            .iter()
            .map(|(pane, kept)| {
                let urls = kept.iter().filter(|k| k.prompt).map(|k| k.url.clone());
                (*pane, urls.collect())
            })
            .collect(),
        given_links,
        awake_by_hand: false,
        slots: Default::default(),
        written_panes: crate::mux::persist::written_panes(server),
        coordinator: None,
        #[cfg(feature = "coordinator")]
        coordinator_state: Default::default(),
        #[cfg(feature = "phone")]
        phone_looks: Vec::new(),
        clients: held
            .iter()
            .filter_map(|(id, held)| {
                let c = server.clients.get(id)?;
                Some(HandedClient {
                    id: id.0,
                    fd: held.stream.number(),
                    session: c.session.clone(),
                    cols: c.cols,
                    rows: c.rows,
                    term: c.term.clone(),
                    idle_ms: c.activity.elapsed().as_millis() as u64,
                    // What its parser held came before the frame half read.
                    input: [server.held_keys(*id), held.input.clone()].concat(),
                    output: held.output.clone(),
                    mouse_at: c.mouse_at,
                })
            })
            .collect(),
    };
    server.parts_hand_over(&mut handover);
    let fds = handover.fds();
    let why = match write_file(&file, &handover) {
        Err(e) => format!(
            "the handover couldn't be written to {} ({e})",
            paths::tilde(&file)
        ),
        Ok(()) => {
            eprintln!(
                "switchboard server: restarting on {} in place, handing over {} panes and {} terminals",
                paths::tilde(&binary),
                handover.panes.len(),
                handover.clients.len()
            );
            // `caffeinate -w` would wait on this pid for the new build too.
            server.parts_before_exec();
            pty::close_on_exec_all_but(&fds);
            let opened = fds.iter().all(|fd| pty::set_cloexec(*fd, false).is_ok());
            let failed = if opened {
                exec(&binary, &file)
            } else {
                io::Error::other("its descriptors couldn't be kept open")
            };
            for fd in &fds {
                let _ = pty::set_cloexec(*fd, true);
            }
            let _ = std::fs::remove_file(&file);
            format!("{} couldn't be started ({failed})", paths::tilde(&binary))
        }
    };
    resume(server, lp, listener, held);
    fail(server, asker, client, say_too, why).await;
}

/// Every attached terminal's connection, given back by its task once what
/// is queued for it is written (for a moment at most). One leaving anyway
/// is let go; one that doesn't answer is closed with the old process.
async fn take_clients(server: &mut Server) -> Vec<(ClientId, Held)> {
    let mut asked = Vec::new();
    for (id, c) in &server.clients {
        let (tx, rx) = oneshot::channel();
        if c.hold.send(Hold::Give(tx)).is_ok() {
            asked.push((*id, rx));
        }
    }
    let mut held = Vec::new();
    for (id, rx) in asked {
        match tokio::time::timeout(ASKER_WAIT, rx).await {
            Ok(Ok(Some(h))) => held.push((id, h)),
            _ => {
                server.clients.remove(&id);
            }
        }
    }
    held
}

/// After a handover that didn't happen: the panes read and write again, the
/// terminals' connections are served again (`held`, given back, or those
/// only paused), and the socket takes connections again.
fn resume(
    server: &mut Server,
    lp: &mut Loop<'_>,
    listener: switchboard_sys::net::UnixListener,
    held: Vec<(ClientId, Held)>,
) {
    server.part_mut::<Upgrade>().handing = false;
    for slot in server.panes.values() {
        slot.pane.resume();
    }
    if held.is_empty() {
        for c in server.clients.values() {
            let _ = c.hold.send(Hold::Resume);
        }
    }
    for (id, held) in held {
        server.resume_client(id, held);
    }
    lp.acceptor.restart(Some(listener));
}

/// Says why a handover didn't happen, to whoever asked.
async fn fail(
    server: &mut Server,
    asker: Option<UnixStream>,
    client: Option<ClientId>,
    say_too: bool,
    why: String,
) {
    if matches!(server.part_mut::<Upgrade>().shown, Some(Shown::Building(_))) {
        server.part_mut::<Upgrade>().shown = None;
        server.build_changed();
    }
    let text = format!("Switchboard can't restart on the new build: {why}. It goes on as it was.");
    eprintln!("switchboard server: {text}");
    if asker.is_none() || say_too {
        server.say(client, &text);
    }
    if let Some(stream) = asker {
        answer(stream, Reply::fail(text)).await;
    }
}

/// Takes up what a server handed over, after the server is set up and
/// before its loop starts: each pane (`Pane::adopt`), then the sessions and
/// tabs around them, each pane's Claude's state, and the size of a cell;
/// then each program is told its size again, and whoever asked is told how
/// it went. A pane that can't be taken up is said in the log and to whoever
/// asked, and its terminal is left open, so its program isn't hung up.
pub fn adopt(server: &mut Server, mut handover: Handover) {
    let mut lost: Vec<String> = Vec::new();
    let opts: std::collections::HashMap<PaneId, _> = handover
        .layout
        .sessions
        .iter()
        .flat_map(|s| s.tabs.iter())
        .flat_map(|t| t.panes.iter())
        .map(|p| (p.id, p.opts.clone()))
        .collect();
    let extended_keys = settings::is_on(Key::EXTENDED_KEYS);
    server.terminal.cell = handover.cell;
    for handed in std::mem::take(&mut handover.panes) {
        let id = handed.id;
        let taken = adopt_pane(server, handed, extended_keys);
        match taken {
            Ok(mut pane) => {
                if let Some(cell) = server.terminal.cell {
                    pane.set_cell(cell);
                }
                pane.set_colors(server.terminal.colors);
                server.panes.insert(
                    id,
                    PaneSlot {
                        pane,
                        tab: crate::mux::TabId(0),
                        opts: opts.get(&id).cloned().unwrap_or_default(),
                        copy: None,
                        left_at: None,
                    },
                );
            }
            Err(e) => lost.push(format!("pane {id} ({e:#})")),
        }
    }
    server.next_pane = server.next_pane.max(handover.next_pane);
    server.next_tab = server.next_tab.max(handover.next_tab);
    server.terminal.asked_cell = handover.asked_cell;
    // Before the layout, which names each tab from its pane's directory.
    for (id, group, dir) in &handover.agent_dirs {
        if server.panes.contains_key(id) {
            server.agents.moved(*id, *group, dir);
        }
    }
    // The coordinator's pane is held out of the layout, which would give a
    // pane no tab holds a tab of its own, and put back as its (src/coordinator);
    // a build without the coordinator closes it.
    let coordinator = handover
        .coordinator
        .and_then(|p| Some((p, server.panes.remove(&p)?)));
    crate::mux::persist::adopt_layout(server, handover.layout.clone());
    #[cfg(feature = "coordinator")]
    if let Some((pane, mut slot)) = coordinator {
        slot.tab = crate::coordinator::TAB;
        server.panes.insert(pane, slot);
    }
    #[cfg(not(feature = "coordinator"))]
    drop(coordinator);
    server.parts_take_up(&handover);
    for (id, agent) in handover.agents {
        if server.panes.contains_key(&id) {
            server.agents.put(id, agent);
        }
    }
    if handover.given_links.is_empty() {
        for (id, links) in handover.given {
            if server.panes.contains_key(&id) {
                server
                    .part_mut::<crate::views::Views>()
                    .given
                    .put_untimed(id, links);
            }
        }
    }
    for (id, links) in handover.given_links {
        if server.panes.contains_key(&id) {
            server
                .part_mut::<crate::views::Views>()
                .given
                .put(id, links);
        }
    }
    crate::mux::persist::take_written_panes(server, handover.written_panes);
    // The one used longest ago first, so the one used last sizes its
    // session, as it did.
    let mut clients = handover.clients;
    clients.sort_by_key(|c| std::cmp::Reverse(c.idle_ms));
    for c in clients {
        if !pty::is_open(c.fd) {
            lost.push(format!("terminal {}", c.id));
            continue;
        }
        let _ = pty::set_cloexec(c.fd, true);
        // SAFETY: handed over open, and owned by nothing else here.
        let stream = unsafe { handles::stream(c.fd) };
        let taken = stream.map_err(Into::into).and_then(|stream| {
            server.adopt_client(
                ClientId(c.id),
                stream,
                &c.session,
                c.cols,
                c.rows,
                c.term,
                Duration::from_millis(c.idle_ms),
                c.input,
                c.output,
            )
        });
        if let Err(e) = taken {
            lost.push(format!("terminal {} ({e:#})", c.id));
        } else if let Some(client) = server.clients.get_mut(&ClientId(c.id)) {
            client.mouse_at = c.mouse_at;
        }
    }
    for slot in server.panes.values() {
        slot.pane.remind_size();
    }
    let tabs = server.tabs.len();
    let mut text = format!(
        "Switchboard restarted on {} in place of {}, keeping {} {} in {} {}.",
        crate::update::version_line(),
        if handover.from.is_empty() {
            "the build before".to_string()
        } else {
            handover.from
        },
        server.panes.len(),
        if server.panes.len() == 1 {
            "pane"
        } else {
            "panes"
        },
        tabs,
        if tabs == 1 { "tab" } else { "tabs" },
    );
    if !lost.is_empty() {
        text.push_str(&format!(" It couldn't take up {}.", lost.join(", ")));
    }
    if !handover.note.is_empty() {
        text.push_str(&format!(" {}", handover.note));
    }
    eprintln!("switchboard server: {text}");
    server.restarted();
    #[cfg(feature = "phone")]
    crate::phone::serve::Phone::after_upgrade(server);
    let asker = handover
        .asker
        .filter(|fd| pty::is_open(*fd))
        .and_then(|fd| {
            let _ = pty::set_cloexec(fd, true);
            // SAFETY: handed over open, and owned by nothing else here.
            unsafe { handles::stream(fd) }.ok()
        });
    let done = Done {
        client: handover.client.map(ClientId),
        asker,
        text,
        lost: !lost.is_empty(),
        say_too: handover.say_too,
    };
    // The commits between the two builds, read from the clone off the
    // server's task; none to read (a release build, a build before the
    // handover named its commit) and it is said as it is.
    let new = crate::mux::behind::built_from();
    let old = Some(handover.from_commit).filter(|c| !c.is_empty());
    match (old, new) {
        (Some(old), Some(new)) if old != new && tokio::runtime::Handle::try_current().is_ok() => {
            let tx = server.tx.clone();
            tokio::task::spawn_blocking(move || {
                let list = crate::mux::latest::checkout()
                    .map(|c| brought(&c.dir, &old, &new))
                    .unwrap_or_default();
                let _ = tx.send(Event::to::<Upgrade>(UpgradeEvent::Brought(
                    Box::new(done),
                    list,
                )));
            });
        }
        _ => server.restart_done(done, Vec::new()),
    }
}

/// One pane taken up. The program goes on whatever happens: the terminal is
/// taken up through a copy of its descriptor, and the one handed over is
/// closed only once the copy is in use, so a pane that can't be taken up
/// leaves its terminal open.
fn adopt_pane(server: &Server, handed: HandedPane, extended_keys: bool) -> Result<Pane> {
    let master = pty::handed(&handed)?;
    let pane = Pane::adopt(
        PaneAdopt {
            id: handed.id,
            master,
            pid: handed.pid,
            cols: handed.cols,
            rows: handed.rows,
            scrollback: crate::mux::server::HISTORY,
            extended_keys,
            input: handed.input.clone(),
            hung_up: handed.hung_up,
            screen: handed.screen.clone(),
            tail: handed.tail.clone(),
        },
        server.pane_tx.clone(),
    )?;
    pty::taken(&handed);
    Ok(pane)
}
