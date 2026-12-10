//! gitlexd — the git-lex query and sync service.
//!
//!   gitlexd          run in the foreground; exits if one is already up
//!   gitlexd start    stop every gitlexd on this machine, then run here
//!   gitlexd restart  the same as start
//!   gitlexd stop     stop every gitlexd on this machine and exit
//!   gitlexd status   say whether one is running and what it holds
//!
//! No flags, no config file. The souls come from `~/.lex/repos.json`, which
//! every git-lex run writes; the port is fixed (git_lex::gitlexd::PORT); the
//! log is `~/.lex/logs/gitlexd.log`. Process control follows pand: a
//! terminal starts the daemon and owns it, there is no launchd job
//! (goodlux removed pand's on 2026-09-04 after two ran at once), and start
//! and stop leave exactly one or zero running.
//!
//! `gitlexd worker <path>` is the daemon's own sync worker (one process per
//! sync, working directory set to the soul); it is not for typing by hand.

use git_lex::gitlexd;
use std::sync::Arc;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] => serve(false),
        ["start"] | ["restart"] => {
            stop_all();
            serve(true)
        }
        ["stop"] => {
            git_lex::exit_quietly_on_closed_pipe();
            stop_all();
            0
        }
        ["status"] => {
            git_lex::exit_quietly_on_closed_pipe();
            status()
        }
        ["worker", path] => worker(path, None),
        ["worker", path, store] => worker(path, Some(std::path::Path::new(store))),
        ["link-birthdays", path, at] => link_birthdays(path, at),
        _ => {
            eprintln!("usage: gitlexd | gitlexd start | gitlexd restart | gitlexd stop | gitlexd status");
            2
        }
    };
    std::process::exit(code);
}

/// The sync worker: run the engine in this process with the soul as the
/// working directory, into `store` when given (the daemon's copy of the
/// soul's store). Its output and exit status go back to the daemon.
fn worker(path: &str, store: Option<&std::path::Path>) -> i32 {
    if let Err(e) = std::env::set_current_dir(path) {
        eprintln!("cannot enter {path}: {e}");
        return 1;
    }
    match git_lex::sync::cmd_sync_into(store) {
        Ok(()) => 0,
        Err(failure) => {
            if !failure.message.is_empty() {
                eprintln!("{}", failure.message);
            }
            failure.code
        }
    }
}

/// Build the history graph of the repository at `path` up to the commit
/// `at`, and write its link birthdays beside the store, for the daemon to
/// serve.
fn link_birthdays(path: &str, at: &str) -> i32 {
    if let Err(e) = std::env::set_current_dir(path) {
        eprintln!("cannot enter {path}: {e}");
        return 1;
    }
    match git_lex::history_graph::write_link_birthdays(at) {
        Ok(_) => 0,
        Err(failure) => {
            if !failure.message.is_empty() {
                eprintln!("{}", failure.message);
            }
            failure.code
        }
    }
}

/// Every gitlexd process on this machine except this one and its workers.
fn other_daemons() -> Vec<u32> {
    let me = std::process::id();
    let out = std::process::Command::new("pgrep")
        .args(["-x", "gitlexd"])
        .output();
    let Ok(out) = out else { return Vec::new() };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .filter(|p| *p != me)
        .filter(|p| !is_worker(*p))
        .collect()
}

/// A worker's command line is `gitlexd worker <path>`.
fn is_worker(pid: u32) -> bool {
    std::process::Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains(" worker "))
        .unwrap_or(false)
}

/// Take the port. This is the one lock: the operating system lets exactly
/// one process listen on 127.0.0.1:7880, so whoever binds it is the
/// gitlexd, and any other copy — started by a terminal or by a
/// `git lex query` that found nothing running — exits here without ever
/// opening a store. After `stop` the port can take a moment to free, so a
/// start that just stopped the others retries for two seconds.
fn bind_port(after_stop: bool) -> Option<std::net::TcpListener> {
    let addr = format!("127.0.0.1:{}", gitlexd::PORT);
    let tries = if after_stop { 20 } else { 1 };
    let mut last = None;
    for _ in 0..tries {
        match std::net::TcpListener::bind(&addr) {
            Ok(l) => return Some(l),
            Err(e) => {
                last = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }
    let e = last.expect("at least one bind attempt");
    let pids = other_daemons();
    if pids.is_empty() {
        eprintln!("gitlexd: cannot listen on {addr}: {e}");
        eprintln!("  no gitlexd process exists, so something else holds the port (an old git-lex-serve?).");
        eprintln!("  lsof -nP -iTCP:{} -sTCP:LISTEN   shows what.", gitlexd::PORT);
        return None;
    }
    let who = pids.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(", ");
    eprintln!("gitlexd is already running (pid {who}).");
    match gitlexd::client::health() {
        Some(h) => eprintln!(
            "  it is answering on {}, version {}, up {}.",
            gitlexd::base_url(),
            h["version"].as_str().unwrap_or("?"),
            uptime(h["uptime_secs"].as_u64().unwrap_or(0))
        ),
        None => eprintln!("  it holds the port but is not answering on {}, so it may be starting or wedged.", gitlexd::base_url()),
    }
    eprintln!("  gitlexd restart   stop it and run this build here");
    eprintln!("  gitlexd stop      stop it and leave nothing running");
    eprintln!("  gitlexd status    what it holds right now");
    None
}

fn uptime(secs: u64) -> String {
    format!("{}h {:02}m {:02}s", secs / 3600, (secs % 3600) / 60, secs % 60)
}

fn serve(after_stop: bool) -> i32 {
    let Some(listener) = bind_port(after_stop) else { return 1 };
    let daemon = match gitlexd::daemon::Daemon::open() {
        Ok(d) => Arc::new(d),
        Err(e) => {
            eprintln!("gitlexd: {e}");
            return 1;
        }
    };
    if let Some(p) = daemon.log_path() {
        daemon.log(&format!("gitlexd {} starting; log: {}", env!("CARGO_PKG_VERSION"), p.display()));
    }
    for s in daemon.souls() {
        let st = s.status();
        daemon.log(&format!(
            "{} {} {}{}",
            s.short(),
            s.path.display(),
            match &st.synced_to {
                Some(sha) => format!("synced to {}", &sha[..8.min(sha.len())]),
                None => "no store yet".to_string(),
            },
            st.open_error.as_deref().map(|e| format!(" (open failed: {e})")).unwrap_or_default()
        ));
    }
    let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("gitlexd: cannot start the runtime: {e}");
            return 1;
        }
    };
    match rt.block_on(gitlexd::http::serve(daemon, listener)) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("gitlexd: {e}");
            1
        }
    }
}

fn status() -> i32 {
    let pids = other_daemons();
    match gitlexd::client::health() {
        Some(h) => {
            println!(
                "gitlexd is RUNNING — pid {}, up {}, version {}",
                h["pid"].as_u64().unwrap_or(0),
                uptime(h["uptime_secs"].as_u64().unwrap_or(0)),
                h["version"].as_str().unwrap_or("?")
            );
            println!("  serving {} for {} soul(s), {} syncing now", gitlexd::base_url(), h["stores"], h["syncing"]);
            if let Ok(list) = gitlexd::client::stores()
                && let Some(souls) = list["stores"].as_array() {
                    for s in souls {
                        let synced = s["synced_to"].as_str().map(|x| x[..8.min(x.len())].to_string());
                        let state = if s["syncing"].as_bool() == Some(true) {
                            "syncing".to_string()
                        } else if let Some(e) = s["open_error"].as_str() {
                            format!("store not open: {e}")
                        } else if let Some(e) = s["last_error"].as_str() {
                            format!("last sync FAILED: {e}")
                        } else {
                            match synced {
                                Some(x) => format!("synced to {x}"),
                                None => "no store yet".to_string(),
                            }
                        };
                        let named = match (s["squad"].as_str(), s["username"].as_str()) {
                            (Some(q), Some(u)) => format!("{q}/{u}"),
                            _ => "(no squad and username)".to_string(),
                        };
                        println!("  {}  {}  {}", named, s["folder"].as_str().unwrap_or("?"), state);
                    }
                }
            if let Some(p) = gitlexd::log_path() {
                println!("  log: {}", p.display());
            }
            if pids.len() > 1 {
                println!("  WARNING: {} gitlexd processes exist ({:?}); `gitlexd stop` stops them all", pids.len(), pids);
            }
            0
        }
        None if pids.is_empty() => {
            println!(
                "gitlexd is NOT running (nothing answers on {} and no gitlexd process exists). Start it with: gitlexd start",
                gitlexd::base_url()
            );
            1
        }
        None => {
            println!(
                "gitlexd is NOT answering on {} but a gitlexd process exists (pid {:?}).\n  `gitlexd stop` stops it; then `gitlexd start`",
                gitlexd::base_url(),
                pids
            );
            1
        }
    }
}

/// Stop every other gitlexd on this machine, in plain words.
fn stop_all() {
    use std::process::Command;
    let first = other_daemons();
    if first.is_empty() {
        eprintln!("gitlexd stop: no other gitlexd process was running");
        return;
    }
    for p in &first {
        let _ = Command::new("kill").args(["-TERM", &p.to_string()]).status();
    }
    eprintln!("gitlexd stop: sent SIGTERM to gitlexd process(es) {first:?}");
    for _ in 0..50 {
        if other_daemons().is_empty() {
            eprintln!("gitlexd stop: all gitlexd processes have exited");
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let left = other_daemons();
    for p in &left {
        let _ = Command::new("kill").args(["-KILL", &p.to_string()]).status();
    }
    eprintln!("gitlexd stop: {left:?} did not exit in 5 s; sent SIGKILL");
    std::thread::sleep(std::time::Duration::from_millis(200));
    let still = other_daemons();
    if still.is_empty() {
        eprintln!("gitlexd stop: all gitlexd processes have exited");
    } else {
        eprintln!("gitlexd stop: STILL RUNNING after SIGKILL: {still:?}");
    }
}
