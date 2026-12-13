use std::{collections::HashMap, env, error::Error as Std_Error, io::Error, process::Command};

use procfs::process::Process;
use sysinfo::{Pid, ProcessStatus, System};

use niri_ipc::socket::Socket;
use niri_ipc::{Request, Response};

fn is_x11_session() -> bool {
    env::var("XDG_SESSION_TYPE").is_ok_and(|session_type| session_type == "x11")
}

fn is_niri_session() -> bool {
    env::var("NIRI_SOCKET").is_ok()
}

fn get_active_window_x11() -> Result<(String, String), Box<dyn Std_Error>> {
    // Get active window ID using xprop
    let active_output = Command::new("xprop")
        .args(["-root", "_NET_ACTIVE_WINDOW"])
        .output()?;

    if !active_output.status.success() {
        return Err("xprop failed to get active window".into());
    }

    let active_line = String::from_utf8_lossy(&active_output.stdout);
    let window_id = active_line
        .split_whitespace()
        .last()
        .ok_or("Could not parse window ID")?;

    // Get window list with PIDs using wmctrl
    let output = Command::new("wmctrl").args(["-l", "-p"]).output()?;

    if !output.status.success() {
        return Err("wmctrl failed".into());
    }

    let window_list = String::from_utf8_lossy(&output.stdout);

    // Find the active window in the list
    for line in window_list.lines() {
        if line.starts_with(window_id) {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 3
                && let Ok(pid) = parts[2].parse::<i32>()
                && let Ok(process) = Process::new(pid)
                && let Ok(exe) = process.exe()
            {
                let path = exe.to_string_lossy().into_owned();
                let name = exe
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "unknown".to_string());
                return Ok((path, name));
            }
        }
    }

    Err("Could not determine active window".into())
}

fn get_active_window_niri() -> Result<(String, String), Box<dyn Std_Error>> {
    let mut socket = Socket::connect()?;

    socket
        .send(Request::Windows)?
        .ok()
        .and_then(|resp| {
            if let Response::Windows(ws) = resp {
                Some(ws)
            } else {
                None
            }
        })
        .and_then(|windows| windows.into_iter().find(|w| w.is_focused))
        .and_then(|window| window.pid)
        .and_then(|pid| {
            let sys = System::new_all();
            let sys_pid = Pid::from(pid as usize);

            sys.process(sys_pid).map(|proc| {
                let exe = proc
                    .exe()
                    .map(|exe| exe.to_string_lossy().into_owned())
                    .unwrap_or_default();

                let cmd = proc
                    .cmd()
                    .iter()
                    .map(|os| os.to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(" ");

                (exe, cmd)
            })
        })
        .ok_or("Could not determine active window".into())
}

fn command_line(process: &sysinfo::Process) -> String {
    process
        .cmd()
        .iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn ux_are_processes_running<'a>(
    processes: &'a [String],
    process_aliases: Option<&HashMap<String, Vec<String>>>,
) -> Result<HashMap<&'a String, bool>, Error> {
    let mut map = HashMap::new();
    let mut sys = System::new_all();
    sys.refresh_all();

    for process in processes {
        map.insert(process, false);
    }

    for process in sys.processes().values() {
        if process.thread_kind().is_some() || process.status() == ProcessStatus::Zombie {
            continue;
        }

        let process_name = process.name().to_str().unwrap_or("");
        let cmd = command_line(process);
        let matches = |target: &str| target == process_name || cmd.contains(target);

        for target_process in processes {
            if matches(target_process)
                || process_aliases
                    .and_then(|aliases| aliases.get(target_process))
                    .is_some_and(|alias_list| alias_list.iter().any(|a| matches(a)))
            {
                map.insert(target_process, true);
            }
        }
    }

    Ok(map)
}

pub fn ux_running_processes() -> Vec<serde_json::Value> {
    let mut sys = System::new_all();
    sys.refresh_all();

    sys.processes()
        .iter()
        .filter(|(_, p)| p.thread_kind().is_none() && p.status() != ProcessStatus::Zombie)
        .map(|(pid, p)| {
            let name = p
                .cmd()
                .first()
                .and_then(|arg| arg.to_string_lossy().rsplit(['/', '\\']).next().map(str::to_owned))
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| p.name().to_string_lossy().into_owned());

            serde_json::json!({
                "pid": pid.as_u32(),
                "name": name,
                "path": p.exe().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default(),
            })
        })
        .collect()
}

pub fn ux_get_foreground_meta() -> (Option<String>, Option<String>) {
    if is_x11_session() {
        match get_active_window_x11() {
            Ok((path, name)) => (Some(path), Some(name)),
            Err(_) => (None, None),
        }
    } else if is_niri_session() {
        match get_active_window_niri() {
            Ok((path, name)) => (Some(path), Some(name)),
            Err(_) => (None, None),
        }
    } else {
        (None, None)
    }
}
